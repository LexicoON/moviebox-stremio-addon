//! SoloLatino (sololatino.net) scraper.
//! Ported from Digitalito/Nuvio-lat-plugin `providers/sololatino.js` (live-checked 2026-12-28).
//!
//! content  GET /pelicula/<tmdbId> or /serie/<tmdbId> -> csrf-token meta + button.server-btn[data-player-token]
//! player   POST /api/player-url {"t": token} -> {url, type}
//!            - type=mp4 -> direct
//!            - embed69.org  -> decrypt dataLink (LINK_CHALLENGE+LINK_SALT sha256 / PoW) -> embeds
//!            - xupalace.org/video -> go_to_player(Vast) links or embed69 dataLink
//!            - otherwise fetch page -> iframe src
//! NOTE: the site currently serves an "Abre SoloLatino en tu navegador" gate (403) to non-browser
//! clients from this PC; the scraper fails closed (returns empty) when the gate is hit.

use super::super::embeds::{resolve_embed, DirectLink};
use super::super::http::{b64_decode, fetch as http_get, first_capture, quality_from_str, unescape_html, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

const BASE: &str = "https://sololatino.net";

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
        let digest = h.finalize();
        if hex::encode(digest).starts_with(&prefix) {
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

fn fix_host(url: &str) -> String {
    for (old, new) in [
        ("https://hglink.to", "https://streamwish.to"),
        ("https://swdyu.com", "https://streamwish.to"),
        ("https://cybervynx.com", "https://streamwish.to"),
        ("https://dumbalag.com", "https://streamwish.to"),
        ("https://mivalyo.com", "https://vidhidepro.com"),
        ("https://dinisglows.com", "https://vidhidepro.com"),
        ("https://dhtpre.com", "https://vidhidepro.com"),
        ("https://filemoon.link", "https://filemoon.sx"),
    ] {
        if let Some(rest) = url.strip_prefix(old) {
            return format!("{new}{rest}");
        }
    }
    url.to_string()
}

fn lang_label(raw: &str) -> &'static str {
    let l = raw.to_ascii_lowercase();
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

/// Parses an embed69-style player page (or xupalace's current embed69 template) and decrypts its dataLink.
fn embed69_entries(html: &str) -> Vec<(String, String)> {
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
                            out.push((lang.clone(), fix_host(&url)));
                        }
                    }
                }
            }
        }
    }
    out
}

fn parse_server_tokens(html: &str) -> Vec<String> {
    let tag_re = Regex::new(r##"(?is)<button[^>]*server-btn[^>]*>"##).unwrap();
    let tok_re = Regex::new(r##"data-player-token=["']([^"']+)["']"##).unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in tag_re.find_iter(html) {
        if let Some(c) = tok_re.captures(m.as_str()) {
            let t = c[1].to_string();
            if !t.is_empty() && seen.insert(t.clone()) {
                out.push(t);
            }
        }
    }
    out
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
) -> Option<Value> {
    let mut req = client
        .post(url)
        .timeout(Duration::from_millis(6000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .json(body);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

fn origin_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")))
        .unwrap_or_else(|| BASE.to_string())
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    _season: Option<u32>,
    _episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let Some(tmdb) = meta.tmdb_id else { return Vec::new() };
    let kind = if meta.is_series() { "serie" } else { "pelicula" };
    let page_url = format!("{BASE}/{kind}/{tmdb}");
    let Some(page) = http_get(&client, &page_url, Some(&format!("{BASE}/")), 6000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let Some(csrf) = first_capture(
        r##"(?is)<meta[^>]*name=["']csrf-token["'][^>]*content=["']([^"']+)["']"##,
        &page.text,
    ) else {
        return Vec::new();
    };
    let tokens = parse_server_tokens(&page.text);
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<ResolvedStream> = Vec::new();
    for token in tokens.into_iter().take(4) {
        if out.len() >= 6 {
            break;
        }
        let Some(data) = post_json(
            client,
            &format!("{BASE}/api/player-url"),
            &serde_json::json!({"t": token}),
            &[("X-CSRF-TOKEN", csrf.as_str()), ("Referer", page_url.as_str())],
        )
        .await
        else {
            continue;
        };
        let Some(url) = data.get("url").and_then(|v| v.as_str()).map(|s| unescape_html(s)) else {
            continue;
        };
        let ptype = data.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ptype == "mp4" {
            let direct = DirectLink {
                is_hls: url.contains(".m3u8"),
                url,
                referer: Some(page_url.clone()),
                user_agent: None,
                cookie: None, extra_headers: vec![], };
            out.push(resolved_from_direct("SoloLatino", direct, "Latino", quality_from_str(&page_url), 76));
            continue;
        }
        if url.contains("embed69.org") {
            if let Some(ep) = http_get(&client, &url, Some(&page_url), 5000).await {
                if ep.status == 200 {
                    for (lang, link) in embed69_entries(&ep.text).into_iter().take(4) {
                        if out.len() >= 6 {
                            break;
                        }
                        if let Some(direct) = resolve_embed(&client, &link, Some(&page_url)).await {
                            let label = lang_label(&lang);
                            out.push(resolved_from_direct("SoloLatino", direct, label, None, 76));
                        }
                    }
                }
            }
            continue;
        }
        if url.contains("xupalace.org/video") {
            if let Some(xp) = http_get(&client, &url, Some(&page_url), 5000).await {
                if xp.status == 200 {
                    let mut links: Vec<String> = Vec::new();
                    if let Ok(re) = Regex::new(r##"go_to_player(?:Vast)?\s*\(\s*['"](https?://[^'"]+)['"]"##) {
                        for c in re.captures_iter(&xp.text) {
                            links.push(unescape_html(&c[1]));
                        }
                    }
                    let entries: Vec<(String, String)> = if links.is_empty() {
                        embed69_entries(&xp.text)
                    } else {
                        links.into_iter().map(|u| ("LAT".to_string(), u)).collect()
                    };
                    for (lang, link) in entries.into_iter().take(4) {
                        if out.len() >= 6 {
                            break;
                        }
                        if let Some(direct) = resolve_embed(&client, &link, Some(&page_url)).await {
                            let label = lang_label(&lang);
                            out.push(resolved_from_direct("SoloLatino", direct, label, None, 76));
                        }
                    }
                }
            }
            continue;
        }
        // generic: page with iframe
        if let Some(p) = http_get(&client, &url, Some(&page_url), 5000).await {
            if p.status == 200 {
                if let Some(src) = first_capture(r##"(?is)<iframe[^>]*src=["']([^"']+)["']"##, &p.text) {
                    let src = unescape_html(&src);
                    let fixed = fix_host(&src);
                    if let Some(direct) = resolve_embed(&client, &fixed, Some(&page_url)).await {
                        out.push(resolved_from_direct("SoloLatino", direct, "Latino", None, 76));
                    }
                }
            }
        }
        let _ = origin_of(&url);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_embed69_fixture() {
        // key = sha256("testchallenge" + "testsalt"), iv = 0..16, plaintext = given URL
        let html = r##"<script>
        LINK_CHALLENGE = 'testchallenge';
        LINK_SALT = 'testsalt';
        const dataLink = [{"video_language":"LAT","sortedEmbeds":[{"servername":"streamwish","type":"video","link":"AAECAwQFBgcICQoLDA0OD8x5Vk+PAWMfnKnKz/IxCM1/0z/SAMvyYLC77gfOQ6TO"}]}];
        </script>"##;
        let entries = embed69_entries(html);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "LAT");
        assert_eq!(entries[0].1, "https://streamwish.to/e/abc123");
        assert_eq!(lang_label("LAT"), "Latino");
        assert_eq!(lang_label("ESP"), "Spanish");
        assert_eq!(lang_label("SUB"), "Spanish sub");
    }

    #[test]
    fn parses_server_tokens() {
        let html = r##"<button class="btn server-btn" data-player-token="tok1">A</button>
        <button data-player-token="tok2" class="server-btn x">B</button>"##;
        let t = parse_server_tokens(html);
        assert_eq!(t, vec!["tok1".to_string(), "tok2".to_string()]);
    }
}
