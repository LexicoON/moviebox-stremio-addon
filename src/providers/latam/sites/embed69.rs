//! Embed69 (embed69.org) scraper.
//! Ported from latinuvio-V2 `providers/embed69.js`.
//!
//! The site is keyed by IMDb id:
//!   GET https://embed69.org/f/<imdbId>            (movie)
//!   GET https://embed69.org/f/<imdbId>-<S>x<EE>   (tv episode)
//!
//! The page embeds `let dataLink = [...]` with per-language groups
//! (`LAT` / `ESP` / `SUB`) whose `sortedEmbeds[].link` values are either plain
//! URLs or AES-256-CBC tokens. Key derivation (2026-12):
//!   key = SHA-256(LINK_CHALLENGE || LINK_SALT)          (per page load)
//! Older pages: solve POW_CHALLENGE/POW_DIFFICULTY, then
//!   key = SHA-256(challenge || nonce || salt).
//! Token layout: base64( iv[16] || ciphertext ), PKCS#7 padded.
//! Each decrypted URL is then resolved by the shared embed resolvers.

use super::super::embeds::resolve_embed;
use super::super::http::{
    b64_decode, b64_decode_str, fetch as http_get, first_capture, quality_from_str,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use sha2::{Digest, Sha256};

const HOST: &str = "https://embed69.org";
const REFERER: &str = "https://sololatino.net/";

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

#[derive(Debug, Clone)]
struct Embed {
    url: String,
    label: String,
    hint: String,
}

fn sha256_32(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let out = hasher.finalize();
    let mut buf = [0u8; 32];
    buf.copy_from_slice(out.as_slice());
    buf
}

fn derive_key(html: &str) -> Option<[u8; 32]> {
    if let (Some(chal), Some(salt)) = (
        first_capture(r##"LINK_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html),
        first_capture(r##"LINK_SALT\s*=\s*['"]([^'"]+)['"]"##, html),
    ) {
        return Some(sha256_32(format!("{chal}{salt}").as_bytes()));
    }
    let chal = first_capture(r##"POW_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html)?;
    let salt = first_capture(r##"POW_SALT\s*=\s*['"]([^'"]+)['"]"##, html)?;
    let diff: usize = first_capture(r##"POW_DIFFICULTY\s*=\s*(\d+)"##, html)?.parse().ok()?;
    let prefix = "0".repeat(diff);
    for nonce in 0..500_000u32 {
        let guessed = format!("{chal}{nonce}");
        let hash = sha256_32(guessed.as_bytes());
        if hex::encode(hash).starts_with(&prefix) {
            return Some(sha256_32(format!("{chal}{nonce}{salt}").as_bytes()));
        }
    }
    None
}

fn decrypt_token(token: &str, key: Option<&[u8; 32]>) -> Option<String> {
    if token.contains("http") {
        return Some(token.to_string());
    }
    if let (Some(raw), Some(key)) = (b64_decode(token), key) {
        if raw.len() > 16 {
            let iv = &raw[..16];
            let mut buf = raw[16..].to_vec();
            if let Ok(decryptor) = Aes256CbcDec::new_from_slices(&key[..], iv) {
                if let Ok(plain) = decryptor.decrypt_padded_mut::<Pkcs7>(&mut buf) {
                    if let Ok(text) = String::from_utf8(plain.to_vec()) {
                        if text.to_ascii_lowercase().starts_with("http") {
                            return Some(text);
                        }
                    }
                }
            }
        }
    }
    // Fallback: token shaped like a JWT whose payload carries {"link": ...}.
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() == 3 {
        if let Some(payload) = b64_decode_str(parts[1]) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&payload) {
                if let Some(link) = v.get("link").and_then(|x| x.as_str()) {
                    if link.to_ascii_lowercase().starts_with("http") {
                        return Some(link.to_string());
                    }
                }
            }
        }
    }
    None
}

fn lang_label(video_language: &str) -> Option<&'static str> {
    match video_language.to_ascii_uppercase().as_str() {
        "LAT" => Some("Latino"),
        "ESP" => Some("Spanish"),
        "SUB" => Some("Spanish sub"),
        _ => None,
    }
}

fn is_download(servername: &str, etype: &str, link: &str) -> bool {
    let name = servername.to_lowercase();
    let kind = etype.to_lowercase();
    let url = link.to_lowercase();
    name.contains("download")
        || name.contains("direct")
        || name.contains("descarga")
        || kind.contains("download")
        || kind.contains("direct")
        || url.contains("/d/")
        || url.contains("/download/")
        || url.contains("/get/")
        || url.contains("mediafire.com")
        || url.contains("mega.nz")
        || url.contains("embed69.org/d/")
        || url.contains("gdrive")
}

fn parse_page(html: &str) -> Vec<Embed> {
    let payload = match first_capture(
        r##"let\s+dataLink\s*=\s*(\[[\s\S]*?\]|\{[\s\S]*?\})\s*;"##,
        html,
    ) {
        Some(p) => p,
        None => return Vec::new(),
    };
    let cleaned = payload.replace("\\/", "/");
    let value: serde_json::Value = match serde_json::from_str(&cleaned) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let key = derive_key(html);
    let items: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        serde_json::Value::Object(map) => map.values().collect(),
        _ => Vec::new(),
    };
    let mut out: Vec<Embed> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let label = match item
            .get("video_language")
            .and_then(|v| v.as_str())
            .and_then(lang_label)
        {
            Some(l) => l.to_string(),
            None => continue,
        };
        let Some(embeds) = item.get("sortedEmbeds").and_then(|v| v.as_array()) else {
            continue;
        };
        for embed in embeds {
            let Some(link) = embed.get("link").and_then(|v| v.as_str()) else {
                continue;
            };
            let servername = embed
                .get("servername")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let etype = embed
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if is_download(&servername, &etype, link) {
                continue;
            }
            let decoded = match decrypt_token(link, key.as_ref()) {
                Some(u) => u,
                None => continue,
            };
            if !decoded.to_ascii_lowercase().starts_with("http") {
                continue;
            }
            if is_download(&servername, &etype, &decoded) {
                continue;
            }
            if seen.insert(decoded.clone()) {
                out.push(Embed { url: decoded, label: label.clone(), hint: servername });
            }
        }
    }
    out
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let imdb = meta.imdb_id.trim();
    if !imdb.starts_with("tt") {
        return Vec::new();
    }
    let suffix = match (meta.is_series(), season, episode) {
        (true, Some(s), Some(e)) => format!("{imdb}-{s}x{:02}", e),
        _ => imdb.to_string(),
    };
    let url = format!("{HOST}/f/{suffix}");
    let Some(res) = http_get(&client, &url, Some(REFERER), 6000).await else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    let embeds = parse_page(&res.text);
    let mut out = Vec::new();
    for e in embeds.into_iter().take(10) {
        if let Some(direct) = resolve_embed(&client, &e.url, Some(&format!("{HOST}/"))).await {
            let q = quality_from_str(&e.url).or_else(|| quality_from_str(&e.hint));
            out.push(resolved_from_direct("Embed69", direct, &e.label, q, 78));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_links_and_labels() {
        let html = r##"<script>
            let dataLink = [
              {"file_id":1,"video_language":"LAT","sortedEmbeds":[
                 {"servername":"voe","link":"https://voe.sx/e/abc","type":"video"},
                 {"servername":"download","link":"https://example.com/d/x","type":"download"}
              ]},
              {"file_id":2,"video_language":"SUB","sortedEmbeds":[
                 {"servername":"streamwish","link":"https://streamwish.to/e/zzz","type":"video"}
              ]}
            ];
        </script>"##;
        let embeds = parse_page(html);
        assert_eq!(embeds.len(), 2);
        assert_eq!(embeds[0].label, "Latino");
        assert_eq!(embeds[0].url, "https://voe.sx/e/abc");
        assert_eq!(embeds[1].label, "Spanish sub");
    }

    #[test]
    fn decrypts_aes_token() {
        // Captured from a live embed69.org page (LINK_CHALLENGE/SALT + LAT token).
        let html = r##"<script>
            const LINK_CHALLENGE = 'f39b8cb541596adafd09e1d5e676010a';
            const LINK_SALT = '6d07665b9850a0db';
        </script>"##;
        let token = "5o2iTtUzh4fh00M2o0YhWy9bta9/n1AvZztiAqVEYUJGPgBtqwSrDjYyBHSMYcBRApbYE5l4TXeSkMQAHwVyvw==";
        let key = derive_key(html).unwrap();
        let decoded = decrypt_token(token, Some(&key)).unwrap();
        assert_eq!(decoded, "https://vidhigh-player.com/t55HhOaX4nU");
        assert_eq!(lang_label("esp"), Some("Spanish"));
        assert_eq!(lang_label("xyz"), None);
    }
}
