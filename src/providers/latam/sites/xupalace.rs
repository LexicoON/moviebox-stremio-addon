//! XuPalace (xupalace.org) scraper.
//! Ported from KennethJYS/Nuvio-Providers-Latino `providers/xupalace.js`.
//! Live-checked 2026-12-28: /video/<imdbId>/ now renders the EMBED69 player template with
//! LINK_CHALLENGE + LINK_SALT and an encrypted dataLink (legacy go_to_playerVast(data-lang) still parsed).
//!
//! path     /video/<imdbId>/ or /video/<imdbId>-<S>x<EE>/
//! legacy   go_to_playerVast('<embed>', ...) ... data-lang="0|1|2"   (0 Latino, 1 Español, 2 Sub)
//! embed69  dataLink sortedEmbeds[].link AES-256-CBC (key=SHA256(challenge+salt) or PoW)

use super::super::embeds::resolve_embed;
use super::super::http::{b64_decode, fetch as http_get, first_capture, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

const HOST: &str = "https://xupalace.org";

fn sha256_key(parts: &[&str]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
    }
    let out = h.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&out);
    key
}

fn solve_pow(challenge: &str, difficulty: u32, salt: &str) -> Option<[u8; 32]> {
    let prefix = "0".repeat(difficulty as usize);
    let mut nonce: u64 = 0;
    while nonce < 2_000_000 {
        let nonce_str = nonce.to_string();
        let mut h = Sha256::new();
        h.update(challenge.as_bytes());
        h.update(nonce_str.as_bytes());
        if hex::encode(h.finalize()).starts_with(&prefix) {
            return Some(sha256_key(&[challenge, &nonce_str, salt]));
        }
        nonce += 1;
    }
    None
}

fn aes_decrypt_b64(enc: &str, key: &[u8; 32]) -> Option<String> {
    use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    let raw = b64_decode(enc)?;
    if raw.len() < 32 || (raw.len() - 16) % 16 != 0 {
        return None;
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&raw[..16]);
    let mut buf = raw[16..].to_vec();
    let dec = cbc::Decryptor::<aes::Aes256>::new_from_slices(key, &iv).ok()?;
    let pt = dec.decrypt_padded_mut::<Pkcs7>(&mut buf).ok()?;
    String::from_utf8(pt.to_vec()).ok()
}

/// Legacy page: go_to_playerVast('url', ...) ... data-lang="N"
fn legacy_embeds(html: &str) -> Vec<(u32, String)> {
    let re = Regex::new(
        r##"go_to_player(?:Vast)?\s*\(\s*['"](https?://[^'"]+)['"][^)]*\)[^<]*?data-lang=["'](\d+)["']"##,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for c in re.captures_iter(html) {
        let url = unescape_html(&c[1]);
        let lang = c[2].parse::<u32>().unwrap_or(0);
        if seen.insert(url.clone()) {
            out.push((lang, url));
        }
    }
    out
}

/// embed69-style page: dataLink AES-CBC decrypted embed list -> (lang code, url)
fn embed69_embeds(html: &str) -> Vec<(String, String)> {
    let mut key: Option<[u8; 32]> = None;
    if let (Some(ch), Some(salt)) = (
        first_capture(r##"LINK_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html),
        first_capture(r##"LINK_SALT\s*=\s*['"]([^'"]+)['"]"##, html),
    ) {
        key = Some(sha256_key(&[&ch, &salt]));
    } else if let (Some(ch), Some(diff), Some(salt)) = (
        first_capture(r##"POW_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html),
        first_capture(r##"POW_DIFFICULTY\s*=\s*(\d+)"##, html),
        first_capture(r##"POW_SALT\s*=\s*['"]([^'"]+)['"]"##, html),
    ) {
        if let Ok(d) = diff.parse::<u32>() {
            key = solve_pow(&ch, d, &salt);
        }
    }
    let Some(key) = key else { return Vec::new() };
    let Some(dl) = first_capture(r##"(?s)(?:const|let)\s+dataLink\s*=\s*(\[[\s\S]*?\]);"##, html) else {
        return Vec::new();
    };
    let Ok(blocks) = serde_json::from_str::<Value>(&dl) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(arr) = blocks.as_array() {
        for block in arr {
            let lang = block
                .get("video_language")
                .and_then(|v| v.as_str())
                .unwrap_or("LAT")
                .to_string();
            if let Some(embeds) = block.get("sortedEmbeds").and_then(|v| v.as_array()) {
                for e in embeds {
                    if e.get("type").and_then(|v| v.as_str()) == Some("download") {
                        continue;
                    }
                    let Some(link) = e.get("link").and_then(|v| v.as_str()) else { continue };
                    if let Some(url) = aes_decrypt_b64(link, &key) {
                        if url.starts_with("http") {
                            out.push((lang.clone(), url));
                        }
                    }
                }
            }
        }
    }
    out
}

fn lang_label_num(lang: u32) -> &'static str {
    match lang {
        0 => "Latino",
        1 => "Spanish",
        2 => "Spanish sub",
        _ => "Latino",
    }
}

fn lang_label_code(code: &str) -> &'static str {
    let l = code.to_ascii_lowercase();
    if l.contains("lat") {
        "Latino"
    } else if l.contains("sub") || l.contains("vose") {
        "Spanish sub"
    } else if l.contains("esp") || l.contains("cast") {
        "Spanish"
    } else {
        "Latino"
    }
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let imdb = meta.imdb_id.trim();
    if imdb.is_empty() {
        return Vec::new();
    }
    let path = if meta.is_series() {
        format!(
            "/video/{}-{}x{:02}/",
            imdb,
            season.unwrap_or(1),
            episode.unwrap_or(1)
        )
    } else {
        format!("/video/{imdb}/")
    };
    let page_url = format!("{HOST}{path}");
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let html = page.text;

    // Group embeds by priority: (priority, label, url)
    let mut grouped: Vec<(u32, Vec<(&'static str, String)>)> = Vec::new();
    let legacy = legacy_embeds(&html);
    if !legacy.is_empty() {
        for (lang, urls) in [
            (0u32, legacy.iter().filter(|(l, _)| *l == 0).map(|(_, u)| u.clone()).collect::<Vec<_>>()),
            (1u32, legacy.iter().filter(|(l, _)| *l == 1).map(|(_, u)| u.clone()).collect::<Vec<_>>()),
            (2u32, legacy.iter().filter(|(l, _)| *l == 2).map(|(_, u)| u.clone()).collect::<Vec<_>>()),
        ] {
            if !urls.is_empty() {
                grouped.push((lang, urls.into_iter().map(|u| (lang_label_num(lang), u)).collect()));
            }
        }
    } else {
        let entries = embed69_embeds(&html);
        for code in ["LAT", "ESP", "SUB"] {
            let urls: Vec<(String, String)> = entries
                .iter()
                .filter(|(l, _)| l.to_ascii_uppercase().starts_with(code))
                .cloned()
                .collect();
            if !urls.is_empty() {
                let prio = match code {
                    "LAT" => 0,
                    "ESP" => 1,
                    _ => 2,
                };
                grouped.push((
                    prio,
                    urls.into_iter()
                        .map(|(l, u)| (lang_label_code(&l), u))
                        .collect(),
                ));
            }
        }
        if grouped.is_empty() && !entries.is_empty() {
            let list: Vec<(&'static str, String)> = entries
                .into_iter()
                .map(|(l, u)| (lang_label_code(&l), u))
                .collect();
            grouped.push((9, list));
        }
    }
    grouped.sort_by_key(|(p, _)| *p);

    let mut out = Vec::new();
    for (_, items) in grouped {
        let mut lang_streams = Vec::new();
        for (label, url) in items.into_iter().take(4) {
            if lang_streams.len() >= 4 {
                break;
            }
            if let Some(direct) = resolve_embed(&client, &url, Some(&page_url)).await {
                lang_streams.push(resolved_from_direct("XuPalace", direct, label, None, 73));
            }
        }
        if !lang_streams.is_empty() {
            out.extend(lang_streams);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_and_embed69() {
        let legacy = r##"<div><a onclick="go_to_playerVast('https://hlswish.com/e/abc', 'x')" data-lang="0">LAT</a>
        <a onclick="go_to_playerVast('https://voe.sx/e/def')" data-lang="2">SUB</a></div>"##;
        let e = legacy_embeds(legacy);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0], (0, "https://hlswish.com/e/abc".to_string()));
        assert_eq!(e[1].0, 2);
        assert_eq!(lang_label_num(0), "Latino");
        assert_eq!(lang_label_num(2), "Spanish sub");

        let embed69 = r##"<script>
        LINK_CHALLENGE = 'testchallenge';
        LINK_SALT = 'testsalt';
        const dataLink = [{"video_language":"LAT","sortedEmbeds":[{"servername":"streamwish","type":"video","link":"AAECAwQFBgcICQoLDA0OD8x5Vk+PAWMfnKnKz/IxCM1/0z/SAMvyYLC77gfOQ6TO"}]}];
        </script>"##;
        let e69 = embed69_embeds(embed69);
        assert_eq!(e69.len(), 1);
        assert_eq!(e69[0].0, "LAT");
        assert_eq!(e69[0].1, "https://streamwish.to/e/abc123");
        assert_eq!(lang_label_code("LAT"), "Latino");
        assert_eq!(lang_label_code("ESP"), "Spanish");
    }
}
