//! EntrePeliculasYSeries (entrepeliculasyseries.nz) scraper.
//! Ported from latinuvio-V2 `providers/entrepeliculasyseries.js` (live-checked 2026-12-28:
//! /vidurl/tt0133093/ returns LINK_CHALLENGE + LINK_SALT + encrypted dataLink).
//!
//! fast path  GET /vidurl/<imdbId>/  (movie) or /vidurl/<imdbId>-<S>x<EE>/  (series)
//!            script: LINK_CHALLENGE + LINK_SALT -> AES key = SHA256(challenge + salt)
//!            legacy fallback: POW_CHALLENGE / POW_DIFFICULTY / POW_SALT -> SHA-256 nonce PoW
//!            dataLink[] = [{video_language, sortedEmbeds:[{servername, link (AES-CBC b64), type}]}]
//!            decrypt link -> embed URL -> resolve_embed.

use super::super::embeds::resolve_embed;
use super::super::http::{b64_decode, fetch as http_get, first_capture, unescape_html, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

const HOST: &str = "https://entrepeliculasyseries.nz";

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
    while nonce < 5_000_000 {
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

fn vidurl_key(html: &str) -> Option<[u8; 32]> {
    if let (Some(ch), Some(salt)) = (
        first_capture(r##"LINK_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html),
        first_capture(r##"LINK_SALT\s*=\s*['"]([^'"]+)['"]"##, html),
    ) {
        return Some(sha256_key(&[&ch, &salt]));
    }
    let ch = first_capture(r##"POW_CHALLENGE\s*=\s*['"]([^'"]+)['"]"##, html)?;
    let diff = first_capture(r##"POW_DIFFICULTY\s*=\s*(\d+)"##, html)?.parse::<u32>().ok()?;
    let salt = first_capture(r##"POW_SALT\s*=\s*['"]([^'"]+)['"]"##, html)?;
    solve_pow(&ch, diff, &salt)
}

fn parse_data_link(html: &str) -> Option<Value> {
    let raw = first_capture(r##"(?s)(?:const|let)\s+dataLink\s*=\s*(\[[\s\S]*?\]);"##, html)?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn lang_label(raw: &str) -> &'static str {
    match raw.to_ascii_uppercase().as_str() {
        "ESP" | "CAST" => "Spanish",
        "SUB" | "VOSE" => "Spanish sub",
        "LAT" => "Latino",
        _ => "Latino",
    }
}

fn build_vidurl_path(imdb: &str, is_series: bool, season: Option<u32>, episode: Option<u32>) -> String {
    if is_series {
        format!(
            "/vidurl/{}-{}x{:02}/",
            imdb,
            season.unwrap_or(1),
            episode.unwrap_or(1)
        )
    } else {
        format!("/vidurl/{imdb}/")
    }
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn find_vidurl_via_search(client: &reqwest::Client, title: &str) -> Option<String> {
    let url = format!("{HOST}/search?s={}", urlencode(title.split(':').next().unwrap_or(title).trim()));
    let res = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await?;
    if res.status != 200 {
        return None;
    }
    let art_re = Regex::new(r##"(?is)<article[^>]*>([\s\S]*?)</article>"##).ok()?;
    let href_re = Regex::new(r##"href="([^"]+/(?:pelicula|serie)/[^"]+)""##).ok()?;
    let item = art_re
        .captures_iter(&res.text)
        .find_map(|c| href_re.captures(&c[1]).map(|h| h[1].to_string()))?;
    let item_url = if item.starts_with("http") { item } else { format!("{HOST}{item}") };
    let page = http_get(&client, &item_url, Some(&format!("{HOST}/")), 5000).await?;
    if page.status != 200 {
        return None;
    }
    let ifr = first_capture(r##"(?is)iframe[^>]+src="([^"]+/vidurl/[^"]+)""##, &page.text)?;
    let path = if ifr.starts_with("http") {
        url::Url::parse(&ifr).ok().map(|u| u.path().to_string()).unwrap_or(ifr)
    } else {
        ifr
    };
    Some(path)
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let imdb = meta.imdb_id.trim().to_string();
    let mut path: Option<String> = if !imdb.is_empty() {
        Some(build_vidurl_path(&imdb, meta.is_series(), season, episode))
    } else {
        None
    };

    let mut html: Option<String> = None;
    let mut page_url = String::new();
    if let Some(p) = path.clone() {
        let url = format!("{HOST}{p}");
        if let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await {
            if res.status == 200 && parse_data_link(&res.text).is_some() {
                html = Some(res.text);
                page_url = url;
            }
        }
    }
    if html.is_none() {
        // fallback: search site -> content page -> /vidurl/ iframe
        path = find_vidurl_via_search(client, &meta.title).await;
        if let Some(p) = path {
            let url = format!("{HOST}{p}");
            if let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await {
                if res.status == 200 {
                    html = Some(res.text);
                    page_url = url;
                }
            }
        }
    }
    let Some(html) = html else { return Vec::new() };
    let Some(key) = vidurl_key(&html) else { return Vec::new() };
    let Some(data_link) = parse_data_link(&html) else { return Vec::new() };
    let Some(blocks) = data_link.as_array() else { return Vec::new() };

    let mut out: Vec<ResolvedStream> = Vec::new();
    for block in blocks {
        if out.len() >= 6 {
            break;
        }
        let raw_lang = block
            .get("video_language")
            .and_then(|v| v.as_str())
            .unwrap_or("LAT")
            .to_string();
        let label = lang_label(&raw_lang);
        let Some(embeds) = block.get("sortedEmbeds").and_then(|v| v.as_array()) else {
            continue;
        };
        for e in embeds {
            if out.len() >= 6 {
                break;
            }
            if e.get("type").and_then(|v| v.as_str()) != Some("video") {
                continue;
            }
            let sname = e
                .get("servername")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if sname.contains("filemoon") || sname.contains("1fichier") || sname.contains("fireload") {
                continue;
            }
            let Some(link) = e.get("link").and_then(|v| v.as_str()) else { continue };
            let Some(url) = aes_decrypt_b64(link, &key) else { continue };
            if !url.starts_with("http") {
                continue;
            }
            if let Some(direct) = resolve_embed(&client, &url, Some(&page_url)).await {
                out.push(resolved_from_direct("EntrePeliculasySeries", direct, label, None, 75));
            }
        }
    }
    let _ = (unescape_html, BROWSER_UA);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_vidurl_fixture() {
        let html = r##"<script>
        LINK_CHALLENGE = 'testchallenge';
        LINK_SALT = 'testsalt';
        const dataLink = [{"video_language":"LAT","sortedEmbeds":[{"servername":"streamwish","type":"video","link":"AAECAwQFBgcICQoLDA0OD8x5Vk+PAWMfnKnKz/IxCM1/0z/SAMvyYLC77gfOQ6TO"}]}];
        </script>"##;
        let key = vidurl_key(html).unwrap();
        assert_eq!(key, sha256_key(&["testchallenge", "testsalt"]));
        let dl = parse_data_link(html).unwrap();
        let first = &dl[0]["sortedEmbeds"][0];
        let url = aes_decrypt_b64(first["link"].as_str().unwrap(), &key).unwrap();
        assert_eq!(url, "https://streamwish.to/e/abc123");
        assert_eq!(lang_label("LAT"), "Latino");
        assert_eq!(lang_label("ESP"), "Spanish");
        assert_eq!(lang_label("VOSE"), "Spanish sub");
    }

    #[test]
    fn builds_vidurl_path() {
        assert_eq!(build_vidurl_path("tt0133093", false, None, None), "/vidurl/tt0133093/");
        assert_eq!(
            build_vidurl_path("tt13443470", true, Some(1), Some(2)),
            "/vidurl/tt13443470-1x02/"
        );
    }
}
