//! Embed host resolvers: embed URL -> direct playable link.
//!
//! Reference implementations (already cloned locally, port from them):
//! - `/tmp/latam/latinokodi_latinuvio-V2/providers/cdn_resolvers.js` (JS, all hosts + Anubis PoW)
//! - `/tmp/latam/latinokodi_latinuvio-V2/providers/resolvers/embeds.js` (JS, voe/vidhide/streamwish/filemoon/generic)
//! - `/tmp/latam/genrry/extractors/hosts.py` (Python: vidhide, mixdrop, mp4upload, streamwish, voe, hexload,
//!   mega, streamtape, vidoza, yourupload, doodstream, goodstream, veev, vimeos)
//! - `/tmp/latam/genrry/utils/embed69_solver.py` (Python: Embed69 PoW SHA-256 + AES-CBC)
//! - `/tmp/latam/APOLO_HOSTS.json` (2026 viability notes)
//!
//! Every resolver is pure reqwest + regex/serde_json (no browser). Returns `None` on failure.
//!
//! Notes from live probing (2026-12):
//! - streamwish.to (and several mirrors) now answer a 452-byte JS challenge shell (`/main.js`) instead of
//!   the player. `hanerix.com` with the bare `/<id>` path still serves the packed player, so the
//!   resolver tries both `/e/<id>` and `/<id>` on the original host and on mirrors.
//! - vidara (2026) requires `POST /api/stream` with a JSON body `{filecode, device, codecs}` and returns
//!   `streaming_url`; the legacy GET/`?filecode=` answers "Method not allowed".
//! - streamtape exposes the direct link through `document.getElementById('botlink'|'robotlink').innerHTML`
//!   as `'PREFIX' + ('SUFFIX').substring(n)...`.

use super::http::{self, BROWSER_UA};
use aes::Aes256;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

type Aes256CbcDec = cbc::Decryptor<Aes256>;

/// A direct playable link extracted from an embed host.
#[derive(Debug, Clone)]
pub struct DirectLink {
    pub url: String,
    pub is_hls: bool,
    /// Headers the CDN requires when the addon proxies the media (Referer/UA/Cookie).
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
    /// Extra playback headers the CDN requires beyond Referer/User-Agent/Cookie
    /// (e.g. vimeos `X-XVS-Playback` grant, streamwish/fastream `Origin` / `Accept-Language`).
    /// Consumers that only understand `referer`/`user_agent`/`cookie` can ignore this field.
    pub extra_headers: Vec<(String, String)>,
}

/// Hosts whose embed URL can be resolved. Used by `resolve_embed` to dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedHost {
    VidHide,
    StreamWish,
    Voe,
    FileMoon,
    OkRu,
    StreamTape,
    Mp4Upload,
    MixDrop,
    DoodStream,
    Uqload,
    Fastream,
    Goodstream,
    Bysezoxexe,
    Vimeos,
    Embed69,
    Vidara,
    Hexload,
    Vidoza,
    YourUpload,
    Veev,
    Unknown,
}

pub fn classify_host(url: &str) -> EmbedHost {
    let l = url.to_ascii_lowercase();
    let has = |needle: &str| l.contains(needle);
    if has("vidhide") || has("streamhide") || has("gupload")
        || has("earnvids") || has("earnl.") || has("vidnova") || has("streamfort")
        || has("dintezuvio") || has("minochinos") || has("morencius") || has("luluvdo") || has("vidhigh")
    {
        EmbedHost::VidHide
    } else if has("streamwish") || has("hlswish") || has("hglink") || has("strwish")
        || has("wishfast") || has("sfastwish") || has("embedwish") || has("awish") || has("hanerix")
        || has("flaswish") || has("filelions") || has("wishembed") || has("dhcplay")
    {
        EmbedHost::StreamWish
    } else if has("voe") {
        EmbedHost::Voe
    } else if has("filemoon") || has("filemoon.sx") {
        EmbedHost::FileMoon
    } else if has("ok.ru") || has("okru") {
        EmbedHost::OkRu
    } else if has("streamtape") || has("strtape") || has("tapepops") {
        EmbedHost::StreamTape
    } else if has("mp4upload") {
        EmbedHost::Mp4Upload
    } else if has("mixdrop") || has("mxdrop") {
        EmbedHost::MixDrop
    } else if has("dood") || has("d0o") || has("ds2play") || has("ds2video") {
        EmbedHost::DoodStream
    } else if has("uqload") || has("oneupload") {
        EmbedHost::Uqload
    } else if has("fastream") {
        EmbedHost::Fastream
    } else if has("goodstream") {
        EmbedHost::Goodstream
    } else if has("bysezoxexe") {
        EmbedHost::Bysezoxexe
    } else if has("vimeos") || has("lamovie.link") {
        EmbedHost::Vimeos
    } else if has("embed69") {
        EmbedHost::Embed69
    } else if has("vidara") {
        EmbedHost::Vidara
    } else if has("hexload") {
        EmbedHost::Hexload
    } else if has("vidoza") {
        EmbedHost::Vidoza
    } else if has("yourupload") || has("yucache") {
        EmbedHost::YourUpload
    } else if has("veev") {
        EmbedHost::Veev
    } else {
        EmbedHost::Unknown
    }
}

/// Resolves any supported embed URL into a direct link.
/// `referer` is the page where the embed was found (some hosts need it).
pub async fn resolve_embed(
    client: &reqwest::Client,
    embed_url: &str,
    referer: Option<&str>,
) -> Option<DirectLink> {
    resolve_with_depth(client, embed_url, referer, 0).await
}

async fn resolve_with_depth(
    client: &reqwest::Client,
    embed_url: &str,
    referer: Option<&str>,
    depth: u8,
) -> Option<DirectLink> {
    if depth > 2 {
        return None;
    }
    let url = embed_url.trim();
    if !url.starts_with("http") {
        return None;
    }
    // A direct media URL can be handed in as if it were an embed.
    let lower = url.to_ascii_lowercase();
    if (lower.contains(".m3u8") || lower.contains(".mp4")) && !is_known_fake_url(url) {
        return link(url.to_string(), lower.contains(".m3u8"), Some(url));
    }
    // embedshortener.co / fkplayer.xyz JWT links wrap the real embed in the payload.
    if let Some(inner) = decode_embed_shortener(url) {
        if let Some(d) = Box::pin(resolve_with_depth(client, &inner, referer, depth + 1)).await {
            return Some(d);
        }
    }
    let host = classify_host(url);
    let out = match host {
        EmbedHost::Voe => resolve_voe(client, url).await,
        EmbedHost::StreamWish => resolve_streamwish(client, url, referer).await,
        EmbedHost::VidHide => resolve_vidhide(client, url, referer).await,
        EmbedHost::FileMoon => resolve_filemoon(client, url).await,
        EmbedHost::OkRu => resolve_okru(client, url).await,
        EmbedHost::StreamTape => resolve_streamtape(client, url).await,
        EmbedHost::Mp4Upload => resolve_mp4upload(client, url).await,
        EmbedHost::MixDrop => resolve_mixdrop(client, url).await,
        EmbedHost::DoodStream => resolve_doodstream(client, url).await,
        EmbedHost::Uqload => resolve_uqload(client, url).await,
        EmbedHost::Fastream => resolve_fastream(client, url).await,
        EmbedHost::Goodstream => resolve_goodstream(client, url).await,
        EmbedHost::Bysezoxexe => resolve_bysezoxexe(client, url).await,
        EmbedHost::Vimeos => resolve_vimeos(client, url, referer).await,
        EmbedHost::Embed69 => resolve_embed69(client, url, depth).await,
        EmbedHost::Vidara => resolve_vidara(client, url).await,
        EmbedHost::Hexload => resolve_hexload(client, url).await,
        EmbedHost::Vidoza => resolve_vidoza(client, url).await,
        EmbedHost::YourUpload => resolve_yourupload(client, url).await,
        EmbedHost::Veev => resolve_veeva(client, url).await,
        EmbedHost::Unknown => resolve_generic(client, url).await,
    };
    out.filter(|d| !is_known_fake_url(&d.url) && d.url != url)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn link(url: String, is_hls: bool, referer: Option<&str>) -> Option<DirectLink> {
    let url = url.trim().to_string();
    if !url.starts_with("http") || is_known_fake_url(&url) {
        return None;
    }
    let l = url.to_ascii_lowercase();
    Some(DirectLink {
        is_hls: is_hls || l.contains(".m3u8"),
        url,
        referer: referer.map(|r| r.to_string()).filter(|r| !r.is_empty()),
        user_agent: Some(BROWSER_UA.to_string()),
        cookie: None,
        extra_headers: Vec::new(),
    })
}

fn with_extra(mut d: DirectLink, extra: &[(&str, &str)]) -> DirectLink {
    for (k, v) in extra {
        if !k.is_empty() && !v.is_empty() {
            d.extra_headers.push((k.to_string(), v.to_string()));
        }
    }
    d
}

fn origin_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => {
            let o = u.origin();
            if o.is_tuple() {
                o.ascii_serialization()
            } else {
                String::new()
            }
        }
        Err(_) => String::new(),
    }
}

fn origin_or(url: &str, fallback: &str) -> String {
    let o = origin_of(url);
    if o.is_empty() {
        fallback.to_string()
    } else {
        o
    }
}

fn abs_url(base: &str, candidate: &str) -> String {
    let c = candidate.trim();
    if c.starts_with("http://") || c.starts_with("https://") {
        return c.to_string();
    }
    if let Some(rest) = c.strip_prefix("//") {
        return format!("https://{rest}");
    }
    if let Ok(b) = url::Url::parse(base) {
        if let Ok(j) = b.join(c) {
            return j.to_string();
        }
    }
    let origin = origin_of(base);
    if !origin.is_empty() {
        return format!("{origin}{}", if c.starts_with('/') { c.to_string() } else { format!("/{c}") });
    }
    c.to_string()
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Undo common JS string escapes found in embedded JSON/URLs.
fn clean_js_url(s: &str) -> String {
    s.replace("\\u0026", "&")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\/", "/")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

/// Sample/test/analytics URLs that must never surface as a stream.
fn is_known_fake_url(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    [
        "test-videos.co.uk",
        "big_buck_bunny",
        "bigbuckbunny",
        "sample-videos.com",
        "example.com",
        "localhost",
        "google-analytics",
        "doubleclick",
        "/troll/master.m3u8",
        ".cryptojobss",
    ]
    .iter()
    .any(|b| l.contains(b))
}

fn looks_like_media(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.contains(".m3u8")
        || l.contains(".mp4")
        || l.contains(".mkv")
        || l.contains("/hls")
        || l.contains("/hls2/")
        || l.contains("get_video")
        || l.contains("/master.txt")
}

/// Find the first m3u8 (preferred) or mp4 URL in free text.
fn find_media_url(text: &str, base: &str) -> Option<(String, bool)> {
    let t = clean_js_url(text);
    let pats: [(&str, bool); 2] = [
        (r#"(?i)(?:https?:)?//[^\s"'<>\\]+?\.m3u8[^\s"'<>\\]*"#, true),
        (r#"(?i)(?:https?:)?//[^\s"'<>\\]+?\.mp4[^\s"'<>\\]*"#, false),
    ];
    for (pat, is_hls) in pats {
        let Ok(re) = Regex::new(pat) else { continue };
        for m in re.find_iter(&t) {
            let candidate = abs_url(base, m.as_str());
            if candidate.starts_with("http") && !is_known_fake_url(&candidate) {
                return Some((candidate, is_hls));
            }
        }
    }
    None
}

/// Look for explicit player fields: `sources: [{file|src: "..."}]`, `file: "..."`, `"hls": "..."`.
fn media_from_fields(text: &str, base: &str) -> Option<(String, bool)> {
    let cleaned = clean_js_url(text);
    let pats = [
        r#"(?i)sources?\s*:\s*\[\s*\{[^}]*?(?:file|src)\s*:\s*["']([^"']+)["']"#,
        r#"(?i)(?:file|src|source)\s*[:=]\s*["']([^"']+)["']"#,
        r#"(?i)["']hls["']\s*:\s*["']([^"']+)["']"#,
    ];
    for pat in pats {
        let Ok(re) = Regex::new(pat) else { continue };
        for c in re.captures_iter(&cleaned) {
            let raw = c.get(1).map(|m| m.as_str()).unwrap_or("");
            if raw.is_empty() || raw.starts_with("data:") {
                continue;
            }
            let u = abs_url(base, &clean_js_url(raw));
            if u.starts_with("http") && !is_known_fake_url(&u) && looks_like_media(&u) {
                let hls = u.to_ascii_lowercase().contains(".m3u8");
                return Some((u, hls));
            }
        }
    }
    None
}

/// Unpack every Dean Edwards `p,a,c,k,e,d` packer script in the page (radix is read dynamically).
fn unpack_all(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(needle) = Regex::new(r#"function\s*\(\s*p\s*,\s*a\s*,\s*c\s*,\s*k\s*,\s*e\s*,\s*[A-Za-z]\s*\)"#) else {
        return out;
    };
    let offsets: Vec<usize> = needle.find_iter(html).map(|m| m.start()).collect();
    for start in offsets {
        let mut end = html.len().min(start.saturating_add(400_000));
        while end > start && !html.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(up) = http::unpack_packer(&html[start..end]) {
            out.push(up);
        }
    }
    out
}

/// Original html plus every unpacked packer buffer, so regexes can run over both.
fn unpacked_text(html: &str) -> String {
    let mut s = html.to_string();
    for up in unpack_all(html) {
        s.push('\n');
        s.push_str(&up);
    }
    s
}

/// Read a balanced `{...}` / `[...]` literal starting at `start` (string aware).
fn read_balanced(text: &str, start: usize, open: char, close: char) -> Option<String> {
    let bytes = text.as_bytes();
    if start >= bytes.len() || bytes[start] != open as u8 {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        let ch = b as char;
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == '"' {
            in_str = true;
            continue;
        }
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(text[start..=i].to_string());
            }
        }
    }
    None
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

// ---------------------------------------------------------------------------
// VOE (F7 payload: rot13 -> strip noise -> b64 -> char-3 -> reverse -> b64 -> JSON)
// ---------------------------------------------------------------------------

async fn resolve_voe(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let mut current = url.to_string();
    for hop in 0..2 {
        let f = http::fetch(client, &current, Some(url), 8000).await?;
        if f.status >= 400 {
            return None;
        }
        let html = f.text;
        if html.len() < 3000 && hop == 0 {
            let redirect = http::first_capture(
                r#"(?i)window\.location(?:\.href)?\s*(?:=|\.replace\s*\()\s*["']([^"']+)["']"#,
                &html,
            );
            if let Some(next) = redirect {
                if next.starts_with("http") && next != current {
                    current = next;
                    continue;
                }
            }
        }
        let (found_url, is_hls) = parse_voe_html(&html, &f.url)?;
        return link(found_url, is_hls, Some(&f.url));
    }
    None
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => a.iter().find_map(|x| x.as_str().map(|s| s.to_string())),
        Value::Object(o) => o
            .get("source")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| o.get("data").and_then(value_to_string)),
        _ => None,
    }
}

fn decode_voe_f7(enc: &str) -> Option<String> {
    let mut d: String = enc
        .chars()
        .map(|c| match c {
            'a'..='z' => (((c as u8 - b'a' + 13) % 26) + b'a') as char,
            'A'..='Z' => (((c as u8 - b'A' + 13) % 26) + b'A') as char,
            other => other,
        })
        .collect();
    for noise in ["@$", "^^", "~@", "%?", "*~", "!!", "#&"] {
        if d.contains(noise) {
            d = d.replace(noise, "");
        }
    }
    let s1 = http::b64_decode(&d)?;
    let mut shifted: Vec<u8> = s1.iter().map(|b| b.wrapping_sub(3)).collect();
    shifted.reverse();
    let second = String::from_utf8(shifted).ok()?;
    let raw = http::b64_decode(&second)?;
    String::from_utf8(raw).ok()
}

fn parse_voe_html(html: &str, page_url: &str) -> Option<(String, bool)> {
    // 1) `<script type="application/json">"<F7 blob>"</script>`
    if let Ok(re) = Regex::new(r#"(?is)<script[^>]*type=["']application/json["'][^>]*>([\s\S]*?)</script>"#) {
        for c in re.captures_iter(html) {
            let raw = c.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            if raw.is_empty() {
                continue;
            }
            let encoded = match serde_json::from_str::<Value>(raw) {
                Ok(v) => value_to_string(&v),
                Err(_) => Some(raw.trim_matches('"').to_string()),
            };
            let Some(enc) = encoded else { continue };
            let Some(decoded) = decode_voe_f7(&enc) else { continue };
            if let Ok(v) = serde_json::from_str::<Value>(&decoded) {
                for key in ["source", "direct_access_url"] {
                    if let Some(u) = v.get(key).and_then(|x| x.as_str()) {
                        let u = clean_js_url(u);
                        if u.starts_with("http") && !is_known_fake_url(&u) {
                            return Some((u, true));
                        }
                    }
                }
            }
        }
    }
    if let Some((u, hls)) = media_from_fields(html, page_url).or_else(|| find_media_url(html, page_url)) {
        return Some((u, hls));
    }
    None
}

// ---------------------------------------------------------------------------
// StreamWish family (streamwish/hglink/strwish/wishfast/sfastwish/embedwish/awish/hanerix)
// ---------------------------------------------------------------------------

fn streamwish_id(url: &str) -> Option<String> {
    let clean = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let segs: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 {
        let last = segs[segs.len() - 1].trim_end_matches(".html");
        if matches!(segs[segs.len() - 2], "e" | "f" | "v" | "embed" | "d") && !last.is_empty() {
            return Some(last.to_string());
        }
        if last.len() >= 6 && !last.contains('.') {
            return Some(last.to_string());
        }
    }
    None
}

async fn resolve_streamwish(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
) -> Option<DirectLink> {
    let id = streamwish_id(url)?;
    let origin = origin_of(url);
    let mut bases: Vec<String> = Vec::new();
    for b in [
        origin.as_str(),
        "https://hanerix.com",
        "https://streamwish.to",
        "https://hglink.to",
        "https://strwish.com",
        "https://wishfast.top",
        "https://sfastwish.com",
        "https://embedwish.com",
    ] {
        if !b.is_empty() && !bases.iter().any(|x| x == b) {
            bases.push(b.to_string());
        }
    }
    let _ = referer;
    let mut attempts = 0usize;
    'bases: for base in bases.iter() {
        // 2026 players (cloudstream/hanerix) accept the bare `/<id>` path; classic mirrors use `/e/<id>`.
        for mirror in [format!("{base}/{id}"), format!("{base}/e/{id}")] {
            if attempts >= 6 {
                break 'bases;
            }
            attempts += 1;
            let Some(f) = http::fetch(client, &mirror, Some(&mirror), 4500).await else {
                continue;
            };
            if f.status != 200 {
                continue;
            }
            let html = f.text;
            if html.len() < 400 {
                continue;
            }
            if html.len() < 1500 && html.contains("/main.js") {
                // 2026 JS challenge shell: every path on this host answers the same shell.
                continue 'bases;
            }
            if let Some(d) = streamwish_from_html(client, &html, &mirror, &id).await {
                return Some(d);
            }
            if html.contains("eval(function(p,a,c,k") || html.contains("\"hls4\"") || html.contains("\"hls2\"") || html.contains("sources:") {
                // Real player page that did not yield a link: other paths on this host won't differ.
                continue 'bases;
            }
        }
    }
    None
}

async fn streamwish_from_html(
    client: &reqwest::Client,
    html: &str,
    mirror: &str,
    id: &str,
) -> Option<DirectLink> {
    let origin = origin_of(mirror);
    // 1) local parse first (fast): packed player or plain sources/hls fields.
    let text = unpacked_text(html);
    if let Some((u, hls)) = media_from_fields(&text, mirror).or_else(|| find_media_url(&text, mirror)) {
        if let Some(d) = link(u, hls, Some(mirror)) {
            return Some(with_extra(d, &[("Origin", origin.as_str())]));
        }
    }
    // 2) 32-hex md5 beacon → `/dl?op=view&...&hls4=1` serves the playlist.
    if let Some(hash) = http::first_capture(r#"(?i)\b([0-9a-f]{32})\b"#, html) {
        let dl = format!(
            "{origin}/dl?op=view&file_code={id}&hash={hash}&embed=1&referer=&adb=1&hls4=1"
        );
        if let Some(tf) = http::fetch(client, &dl, Some(mirror), 5000).await {
            if tf.status == 200 {
                if let Some(raw) = http::first_capture(r#"(?i)((?:https?:)?//[^"'\s<>]+?\.m3u8[^"'\s<>]*)"#, &tf.text) {
                    let u = abs_url(mirror, &raw);
                    if let Some(d) = link(u, true, Some(mirror)) {
                        return Some(with_extra(d, &[("Origin", origin.as_str())]));
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// VidHide family
// ---------------------------------------------------------------------------

async fn resolve_vidhide(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some(referer.unwrap_or(url)), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_vidhide_html(&f.text, &f.url)
}

fn parse_vidhide_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let origin = origin_of(page_url);
    let page_ref = if origin.is_empty() { page_url.to_string() } else { format!("{origin}/") };
    let text = unpacked_text(html);
    for pat in [r#"(?i)"hls4"\s*:\s*"([^"]+)""#, r#"(?i)"hls2"\s*:\s*"([^"]+)""#] {
        if let Some(raw) = http::first_capture(pat, &text) {
            let raw = clean_js_url(&raw);
            if raw.is_empty() {
                continue;
            }
            let u = abs_url(page_url, &raw);
            if let Some(d) = link(u, true, Some(&page_ref)) {
                return Some(d);
            }
        }
    }
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        return link(u, hls, Some(&page_ref));
    }
    None
}

// ---------------------------------------------------------------------------
// FileMoon
// ---------------------------------------------------------------------------

async fn resolve_filemoon(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some(url), 8000).await?;
    if f.status != 200 {
        return None;
    }
    let mut html = f.text;
    let mut page = f.url.clone();
    if !html.contains("function(p,a,c,k,e") {
        if let Some(src) = http::first_capture(r#"(?i)<iframe[^>]+src=["']([^"']+)["']"#, &html) {
            let src = abs_url(&page, &clean_js_url(&src));
            if src.starts_with("http") && src != url {
                if let Some(f2) = http::fetch(client, &src, Some(&page), 7000).await {
                    if f2.status == 200 {
                        html = f2.text;
                        page = f2.url;
                    }
                }
            }
        }
    }
    parse_filemoon_html(&html, &page)
}

fn parse_filemoon_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let text = unpacked_text(html);
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        return link(u, hls, Some(page_url));
    }
    // Older filemoon variants publish the master playlist as `master.txt`.
    if let Ok(re) = Regex::new(r#"(?i)(?:https?:)?//[^\s"'<>\\]+master\.txt[^\s"'<>\\]*"#) {
        let cleaned = clean_js_url(&text);
        if let Some(m) = re.find(&cleaned) {
            let u = abs_url(page_url, m.as_str());
            return link(u, false, Some(page_url));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// OK.ru
// ---------------------------------------------------------------------------

fn okru_id(url: &str) -> Option<String> {
    http::first_capture(r#"(?i)(?:videoembed|video|live)/(\d+)"#, url)
        .or_else(|| http::first_capture(r#"(?i)[?&](?:mid|id)=(\d+)"#, url))
}

fn clean_okru_url(u: &str) -> String {
    let s = u
        .replace("\\u0026", "&")
        .replace("\\/", "/")
        .replace("&amp;", "&");
    let s = s.trim();
    if s.starts_with("//") {
        format!("https:{s}")
    } else {
        s.to_string()
    }
}

fn decode_okru_escapes(s: &str) -> String {
    s.replace("\\\"", "\"")
        .replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("\\\\", "\\")
}

fn decode_okru_options(raw: &str) -> Option<Value> {
    let un = http::unescape_html(raw)
        .replace("&quot;", "\"")
        .replace("&#038;", "&")
        .replace("&#38;", "&");
    if let Ok(v) = serde_json::from_str::<Value>(&un) {
        return Some(v);
    }
    serde_json::from_str::<Value>(&decode_okru_escapes(&un)).ok()
}

fn parse_okru_html(html: &str) -> Option<DirectLink> {
    if html.contains("data-movie-id=\"null\"") {
        return None;
    }
    let mut hls: Option<String> = None;
    let mut fallback_video: Option<String> = None;
    if let Ok(re) = Regex::new(r#"(?is)data-options="([\s\S]*?)""#) {
        if let Some(c) = re.captures(html) {
            let raw = c.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some(v) = decode_okru_options(raw) {
                if let Some(meta) = v.pointer("/flashvars/metadata") {
                    let meta_val: Option<Value> = match meta {
                        Value::String(s) => serde_json::from_str::<Value>(&decode_okru_escapes(s)).ok(),
                        Value::Object(_) => Some(meta.clone()),
                        _ => None,
                    };
                    if let Some(mv) = meta_val {
                        for key in ["hlsManifestUrl", "hlsMasterPlaylistUrl"] {
                            if let Some(u) = mv.get(key).and_then(|x| x.as_str()) {
                                hls = Some(u.to_string());
                                break;
                            }
                        }
                        if hls.is_none() {
                            if let Some(arr) = mv.get("videos").and_then(|x| x.as_array()) {
                                const ORDER: [&str; 5] = ["full", "hd", "sd", "low", "lowest"];
                                let rank = |v: &Value| -> usize {
                                    let name = v
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("")
                                        .to_ascii_lowercase();
                                    ORDER.iter().position(|o| name.contains(o)).unwrap_or(99)
                                };
                                let mut vids: Vec<&Value> = arr.iter().collect();
                                vids.sort_by_key(|v| rank(*v));
                                if let Some(u) = vids
                                    .into_iter()
                                    .find_map(|v| v.get("url").and_then(|u| u.as_str()))
                                {
                                    fallback_video = Some(u.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if hls.is_none() {
        if let Some(u) = http::first_capture(r#"(?i)"hlsManifestUrl"\s*:\s*"([^"]+)""#, html) {
            hls = Some(u);
        }
    }
    let chosen = hls.or(fallback_video)?;
    let u = clean_okru_url(&chosen);
    let d = link(u, true, Some("https://ok.ru/"))?;
    Some(with_extra(d, &[("Origin", "https://ok.ru")]))
}

async fn resolve_okru(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let id = okru_id(url)?;
    let page = format!("https://ok.ru/videoembed/{id}");
    let f = http::fetch(client, &page, Some("https://ok.ru/"), 9000).await?;
    if f.status >= 400 {
        return None;
    }
    parse_okru_html(&f.text)
}

// ---------------------------------------------------------------------------
// StreamTape (`get_video` token via botlink/robotlink innerHTML)
// ---------------------------------------------------------------------------

fn normalize_streamtape_url(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim_matches('\'').to_string();
    if s.starts_with("//") {
        s = format!("https:{s}");
    } else if s.starts_with("/get_video") || s.starts_with("get_video") {
        s = format!("https://streamtape.com/{}", s.trim_start_matches('/'));
    }
    if s.contains("get_video") && !s.contains("stream=1") {
        s.push_str(if s.contains('?') { "&stream=1" } else { "?stream=1" });
    }
    s
}

fn parse_streamtape_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let unescaped = http::unescape_html(html)
        .replace("\\u0026", "&")
        .replace("\\/", "/");
    // 1) `getElementById('botlink'|'robotlink').innerHTML = 'PREFIX' + ('SUFFIX').substring(n)...`
    if let Ok(re) = Regex::new(
        r#"(?is)getElementById\(\s*['"](?:robotlink|botlink)['"]\s*\)\s*\.innerHTML\s*=\s*['"]([^'"]*)['"]\s*\+\s*(?:['"]{2}\s*\+\s*)?\(\s*['"]([^'"]*)['"]\s*\)((?:\s*\.substring\(\s*\d+\s*\))*)"#,
    ) {
        if let Some(c) = re.captures(&unescaped) {
            let prefix = c.get(1).map(|m| m.as_str()).unwrap_or("");
            let mut suffix = c.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            let subs = c.get(3).map(|m| m.as_str()).unwrap_or("");
            if let Ok(sre) = Regex::new(r#"substring\(\s*(\d+)\s*\)"#) {
                for sc in sre.captures_iter(subs) {
                    if let Ok(off) = sc[1].parse::<usize>() {
                        if off <= suffix.len() {
                            suffix = suffix[off..].to_string();
                        }
                    }
                }
            }
            let joined = format!("{prefix}{suffix}");
            if joined.contains("get_video") {
                let u = normalize_streamtape_url(&joined);
                if let Some(d) = link(u, false, Some(page_url)) {
                    return Some(d);
                }
            }
        }
    }
    // 2) Plain get_video URL anywhere in the page.
    if let Ok(re) = Regex::new(r#"(?i)(?:https?:)?//[^"'\s<>\\]+get_video\?[^"'\s<>\\]*"#) {
        if let Some(m) = re.find(&unescaped) {
            let u = normalize_streamtape_url(m.as_str());
            if let Some(d) = link(u, false, Some(page_url)) {
                return Some(d);
            }
        }
    }
    None
}

async fn resolve_streamtape(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://streamtape.com/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    let d = parse_streamtape_html(&f.text, &f.url)?;
    // The get_video endpoint 302s to the CDN; resolve it with a cheap Range probe (body never read).
    if let Some(real) = probe_redirect_target(client, &d.url, &f.url).await {
        if let Some(l) = link(real, false, Some(&f.url)) {
            return Some(l);
        }
    }
    Some(d)
}

async fn probe_redirect_target(client: &reqwest::Client, url: &str, referer: &str) -> Option<String> {
    let resp = client
        .get(url)
        .timeout(std::time::Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Referer", referer)
        .header("Range", "bytes=0-0")
        .send()
        .await
        .ok()?;
    let final_url = resp.url().to_string();
    if final_url.starts_with("http") && final_url != url {
        Some(final_url)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// MP4Upload
// ---------------------------------------------------------------------------

async fn resolve_mp4upload(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://mp4upload.com/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_mp4upload_html(&f.text, &f.url)
}

fn parse_mp4upload_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let text = unpacked_text(html);
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        let l = u.to_ascii_lowercase();
        if !l.contains("videojs") && !l.contains("skins") {
            return link(u, hls, Some(page_url));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// MixDrop (+ HexLoad, Veev: same packed `MDCore.wurl` / media shape)
// ---------------------------------------------------------------------------

async fn resolve_mixdrop(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let origin = origin_or(url, "https://mixdrop.co");
    let f = http::fetch(client, url, Some(&format!("{origin}/")), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_mixdrop_html(&f.text, &f.url)
}

fn parse_mixdrop_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let origin = origin_or(page_url, page_url);
    let page_ref = format!("{origin}/");
    let text = unpacked_text(html);
    for pat in [
        r#"(?i)MDCore\.wurl\s*=\s*["']([^"']+)["']"#,
        r#"(?i)\bwurl\s*[:=]\s*["']([^"']+)["']"#,
    ] {
        if let Some(raw) = http::first_capture(pat, &text) {
            let u = abs_url(page_url, &clean_js_url(&raw));
            let hls = u.to_ascii_lowercase().contains(".m3u8");
            if let Some(d) = link(u, hls, Some(&page_ref)) {
                return Some(d);
            }
        }
    }
    if let Some((u, hls)) = find_media_url(&text, page_url) {
        return link(u, hls, Some(&page_ref));
    }
    None
}

async fn resolve_packer_media(client: &reqwest::Client, url: &str, referer: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some(referer), 8000).await?;
    if f.status != 200 {
        return None;
    }
    let text = unpacked_text(&f.text);
    if let Some(raw) = http::first_capture(r#"(?i)MDCore\.wurl\s*=\s*["']([^"']+)["']"#, &text) {
        let u = abs_url(&f.url, &clean_js_url(&raw));
        if let Some(d) = link(u, false, Some(referer)) {
            return Some(d);
        }
    }
    if let Some((u, hls)) = media_from_fields(&text, &f.url).or_else(|| find_media_url(&text, &f.url)) {
        return link(u, hls, Some(referer));
    }
    None
}

async fn resolve_hexload(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let origin = origin_or(url, "https://hexload.com");
    resolve_packer_media(client, url, &format!("{origin}/")).await
}

async fn resolve_veeva(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let origin = origin_or(url, "https://veev.to");
    resolve_packer_media(client, url, &format!("{origin}/")).await
}

// ---------------------------------------------------------------------------
// DoodStream (`/pass_md5` token)
// ---------------------------------------------------------------------------

fn parse_dood_page(html: &str) -> Option<String> {
    http::first_capture(r#"(?i)(/pass_md5/[^"'\s)]+)"#, html)
}

fn random_alnum(n: usize) -> String {
    // Small xorshift64* seeded from time+pid: enough entropy for the DoodStream `?token=` suffix
    // without pulling extra RNG features into this module.
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let mut state = nanos ^ (std::process::id() as u64).rotate_left(17) ^ 0x2545_F491_4F6C_DD1D;
    let mut out = String::with_capacity(n);
    for _ in 0..n {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        out.push(ALPHABET[(v % ALPHABET.len() as u64) as usize] as char);
    }
    out
}

async fn resolve_doodstream(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, None, 8000).await?;
    if f.status != 200 {
        return None;
    }
    let origin = origin_or(&f.url, &origin_or(url, "https://dood.to"));
    if let Some(path) = parse_dood_page(&f.text) {
        let path = path.trim_matches(|c: char| c == '\'' || c == '"');
        let token_url = format!("{origin}{path}");
        if let Some(tf) = http::fetch(client, &token_url, Some(&f.url), 8000).await {
            let token = tf.text.trim().to_string();
            if tf.status == 200 && token.starts_with("http") {
                let token_param = path.rsplit('/').next().unwrap_or(path);
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let final_url = format!(
                    "{token}{}?token={token_param}&expiry={now}",
                    random_alnum(10)
                );
                return link(final_url, false, Some(&format!("{origin}/")));
            }
        }
    }
    parse_generic_html(&f.text, &f.url)
}

// ---------------------------------------------------------------------------
// Uqload
// ---------------------------------------------------------------------------

async fn resolve_uqload(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://uqload.com/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_uqload_html(&f.text, &f.url)
}

fn parse_uqload_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let text = unpacked_text(html);
    if let Ok(re) = Regex::new(r#"(?is)sources\s*:\s*\[([^\]]+)\]"#) {
        for c in re.captures_iter(&text) {
            let inner = c.get(1).map(|m| m.as_str()).unwrap_or("");
            let raw = http::first_capture(r#"(?i)["']?(?:src|file)["']?\s*:\s*["']([^"']+)["']"#, inner)
                .or_else(|| http::first_capture(r#"(?i)((?:https?:)?//[^\s"',<>]+)"#, inner));
            if let Some(raw) = raw {
                let u = abs_url(page_url, &clean_js_url(&raw));
                let hls = u.to_ascii_lowercase().contains(".m3u8");
                if let Some(d) = link(u, hls, Some("https://uqload.com/")) {
                    return Some(d);
                }
            }
        }
    }
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        return link(u, hls, Some("https://uqload.com/"));
    }
    None
}

// ---------------------------------------------------------------------------
// Fastream / Goodstream
// ---------------------------------------------------------------------------

async fn resolve_fastream(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    if url.to_ascii_lowercase().contains(".m3u8") {
        let d = link(url.to_string(), true, Some("https://fastream.to/"))?;
        return Some(with_extra(d, &[("Accept-Language", "es-MX,es;q=0.9,en;q=0.8")]));
    }
    let f = http::fetch(client, url, Some("https://fastream.to/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    let text = unpacked_text(&f.text);
    let found = http::first_capture(r#"(?i)file\s*:\s*["']([^"']+)["']"#, &text)
        .and_then(|raw| {
            let u = abs_url(&f.url, &clean_js_url(&raw));
            if looks_like_media(&u) {
                let hls = u.to_ascii_lowercase().contains(".m3u8");
                Some((u, hls))
            } else {
                None
            }
        })
        .or_else(|| media_from_fields(&text, &f.url))
        .or_else(|| find_media_url(&text, &f.url))?;
    let d = link(found.0, found.1, Some("https://fastream.to/"))?;
    Some(with_extra(d, &[("Accept-Language", "es-MX,es;q=0.9,en;q=0.8")]))
}

async fn resolve_goodstream(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://goodstream.one/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_goodstream_html(&f.text, &f.url)
}

fn parse_goodstream_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let text = unpacked_text(html);
    if let Some(raw) = http::first_capture(r#"(?i)file\s*:\s*["']((?:https?:)?//[^"']+\.m3u8[^"']*)["']"#, &text) {
        let u = abs_url(page_url, &clean_js_url(&raw));
        if let Some(d) = link(u, true, Some("https://goodstream.one/")) {
            return Some(d);
        }
    }
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        return link(u, hls, Some("https://goodstream.one/"));
    }
    None
}

// ---------------------------------------------------------------------------
// Bysezoxexe (JSON API probing)
// ---------------------------------------------------------------------------

fn extract_bysezoxexe_token(html: &str, url: &str) -> Option<String> {
    http::first_capture(r#"(?i)["']token["']\s*:\s*["']([^"']+)["']"#, html)
        .or_else(|| {
            http::first_capture(
                r#"(?i)["'](?:fileId|videoId|file_code|hash)["']\s*:\s*["']([^"']+)["']"#,
                html,
            )
        })
        .or_else(|| {
            let clean = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
            http::first_capture(r#"(?i)/([a-z0-9]{8,})$"#, clean)
        })
}

fn parse_bysezoxexe_payload(text: &str, origin: &str) -> Option<DirectLink> {
    let referer = format!("{origin}/");
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        for key in ["url", "file", "stream_url", "streaming_url", "source"] {
            if let Some(u) = v.get(key).and_then(|x| x.as_str()) {
                if let Some(d) = link(clean_js_url(u), u.to_ascii_lowercase().contains(".m3u8"), Some(&referer)) {
                    return Some(d);
                }
            }
        }
        if let Some(d) = ["url", "file", "streaming_url", "stream_url", "source"]
            .iter()
            .find_map(|k| v.get("data").and_then(|x| x.get(*k)).and_then(|x| x.as_str()))
            .and_then(|u| link(clean_js_url(u), u.to_ascii_lowercase().contains(".m3u8"), Some(&referer)))
        {
            return Some(d);
        }
    }
    if let Some((u, hls)) = find_media_url(text, origin) {
        return link(u, hls, Some(&referer));
    }
    None
}

async fn resolve_bysezoxexe(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let origin = if url.to_ascii_lowercase().contains("bysezoxexe") {
        origin_or(url, "https://bysezoxexe.com")
    } else {
        "https://bysezoxexe.com".to_string()
    };
    let f = http::fetch(client, url, Some(&format!("{origin}/")), 8000).await?;
    if f.status >= 400 {
        return None;
    }
    if let Some(token) = extract_bysezoxexe_token(&f.text, &f.url) {
        for seg in ["video", "play", "stream", "get"] {
            let api = format!("{origin}/api/{seg}/{token}");
            if let Some(af) = http::fetch(client, &api, Some(&format!("{origin}/")), 5000).await {
                if af.status != 200 {
                    continue;
                }
                if let Some(d) = parse_bysezoxexe_payload(&af.text, &origin) {
                    return Some(d);
                }
            }
        }
    }
    parse_generic_html(&f.text, &f.url)
}

// ---------------------------------------------------------------------------
// Vimeos (pg_challenge gate POST + playback grant)
// ---------------------------------------------------------------------------

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &[(String, String)],
    referer: &str,
    origin: &str,
) -> Option<(u16, String, String)> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();
    let resp = client
        .post(url)
        .timeout(std::time::Duration::from_millis(9000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "es-MX,es;q=0.9,en;q=0.8")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Origin", origin)
        .header("Referer", referer)
        .body(body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let text = resp.text().await.unwrap_or_default();
    Some((status, text, final_url))
}

fn vimeos_hidden_inputs(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(tag_re) = Regex::new(r#"(?is)<input[^>]*type=(?:["']hidden["']|hidden)[^>]*>"#) else {
        return out;
    };
    let Ok(name_re) = Regex::new(r#"(?i)name=["']([^"']+)["']"#) else { return out };
    let Ok(val_re) = Regex::new(r#"(?i)value=["']([^"']*)["']"#) else { return out };
    for m in tag_re.find_iter(html) {
        let tag = m.as_str();
        let name = name_re
            .captures(tag)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        let val = val_re
            .captures(tag)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if let Some(n) = name {
            if !n.is_empty() {
                out.push((n, val));
            }
        }
    }
    out
}

fn vimeos_find_grant(html: &str) -> Option<(String, String)> {
    let try_obj = |raw: &str| -> Option<(String, String)> {
        let v: Value = serde_json::from_str(raw).ok()?;
        let cred = v.get("credential").and_then(|c| c.as_str())?.to_string();
        let url = v.get("url").and_then(|c| c.as_str())?.replace("\\/", "/");
        if cred.is_empty() || url.is_empty() {
            None
        } else {
            Some((url, cred))
        }
    };
    for marker in ["XVSPlaybackGuard.create(", "pgRuntimeGrant"] {
        if let Some(mi) = html.find(marker) {
            if let Some(bs) = html[mi..].find('{').map(|i| mi + i) {
                if let Some(obj) = read_balanced(html, bs, '{', '}') {
                    if let Some(found) = try_obj(&obj) {
                        return Some(found);
                    }
                }
            }
        }
    }
    let cred = http::first_capture(r#"(?i)"credential"\s*:\s*"([0-9a-f]{64})""#, html)?;
    let u = http::first_capture(r#"(?i)"url"\s*:\s*"([^"]+\.m3u8[^"]*)""#, html)?;
    Some((u.replace("\\/", "/"), cred))
}

async fn resolve_vimeos(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
) -> Option<DirectLink> {
    // A Referer of vimeos.net on the gate GET makes the POST answer an empty page.
    let gate_ref = referer.filter(|r| !r.to_ascii_lowercase().contains("vimeos."));
    let mut f = http::fetch(client, url, gate_ref, 9000).await?;
    if f.status >= 400 {
        return None;
    }
    let mut html = f.text;
    for _ in 0..3 {
        if !(html.contains("pg_challenge") || html.contains("pg_credential")) {
            break;
        }
        let inputs = vimeos_hidden_inputs(&html);
        if !inputs.iter().any(|(k, _)| k == "pg_challenge" || k == "pg_credential") {
            break;
        }
        let action = http::first_capture(r#"(?is)<form[^>]*action=["']([^"']+)["']"#, &html)
            .unwrap_or_else(|| url.to_string());
        let post_url = abs_url(url, &action);
        let origin = origin_or(url, "https://vimeos.net");
        let Some((status, next, final_url)) = post_form(client, &post_url, &inputs, url, &origin).await else {
            break;
        };
        if status >= 400 || next.is_empty() || next == html {
            break;
        }
        html = next;
        f.url = final_url;
    }
    let mut found_url: Option<String> = None;
    let mut credential: Option<String> = None;
    if let Some((u, c)) = vimeos_find_grant(&html) {
        found_url = Some(u);
        credential = Some(c);
    }
    if found_url.is_none() {
        if let Some(vi) = html.find("VIDAPI_CF_STREAM_RESPONSE") {
            if let Some(bs) = html[vi..].find('{').map(|i| vi + i) {
                if let Some(obj) = read_balanced(&html, bs, '{', '}') {
                    if let Ok(v) = serde_json::from_str::<Value>(&obj) {
                        if let Some(list) = v.pointer("/data/stream_urls").and_then(|x| x.as_array()) {
                            if let Some(u) = list.iter().find_map(|x| x.as_str()) {
                                found_url = Some(u.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    if found_url.is_none() {
        let text = unpacked_text(&html);
        found_url = find_media_url(&text, &f.url).map(|(u, _)| u);
    }
    let raw = found_url?;
    let u = abs_url(&f.url, &clean_js_url(&raw));
    let d = link(u, true, Some("https://vimeos.net/"))?;
    let mut d = with_extra(d, &[("Origin", "https://vimeos.net")]);
    if let Some(c) = credential {
        if !c.is_empty() {
            // The master playlist and every variant/segment 403 unless this grant header is sent.
            d.extra_headers.push(("X-XVS-Playback".to_string(), c));
        }
    }
    Some(d)
}

// ---------------------------------------------------------------------------
// Embed69 (optional Anubis gate + PoW SHA-256 + AES-256-CBC, links point to the real host)
// ---------------------------------------------------------------------------

fn parse_anubis_challenge(html: &str) -> Option<(String, String, usize)> {
    let raw = http::first_capture(
        r#"(?is)<script[^>]*id=["']anubis_challenge["'][^>]*>([\s\S]*?)</script>"#,
        html,
    )?;
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let data = v.pointer("/challenge/randomData").and_then(|x| x.as_str())?.to_string();
    let id = v.pointer("/challenge/id").and_then(|x| x.as_str())?.to_string();
    let diff = v.pointer("/rules/difficulty").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    if diff == 0 || diff > 6 {
        return None;
    }
    Some((data, id, diff))
}

fn solve_anubis(data: &str, difficulty: usize) -> Option<(String, u64)> {
    let target = "0".repeat(difficulty);
    for nonce in 0..2_000_000u64 {
        let h = sha256_hex(format!("{data}{nonce}").as_bytes());
        if h.starts_with(&target) {
            return Some((h, nonce));
        }
    }
    None
}

/// Anubis anti-bot gate: solve the small SHA-256 PoW, keep the cookie and retry once.
async fn fetch_page_anubis(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
) -> Option<http::Fetched> {
    let f = http::fetch(client, url, referer, 9000).await?;
    if !f.text.contains("anubis_challenge") {
        return Some(f);
    }
    let ch = parse_anubis_challenge(&f.text)?;
    let (hash, nonce) = solve_anubis(&ch.0, ch.2)?;
    let origin = origin_of(&f.url);
    if origin.is_empty() {
        return Some(f);
    }
    let pass = format!(
        "{origin}/.within.website/x/cmd/anubis/api/pass-challenge?id={}&response={hash}&nonce={nonce}&redir={}&elapsedTime=1200",
        urlencode(&ch.1),
        urlencode(url)
    );
    let resp = client
        .get(&pass)
        .timeout(std::time::Duration::from_millis(9000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Referer", url)
        .send()
        .await
        .ok()?;
    let mut cookie_parts: Vec<String> = Vec::new();
    for v in resp.headers().get_all("set-cookie").iter() {
        if let Ok(s) = v.to_str() {
            if let Some(first) = s.split(';').next() {
                let first = first.trim();
                if !first.is_empty() {
                    cookie_parts.push(first.to_string());
                }
            }
        }
    }
    let _ = resp.text().await;
    if cookie_parts.is_empty() {
        return None;
    }
    let cookie = cookie_parts.join("; ");
    http::fetch_with_headers(
        client,
        url,
        &[
            ("Cookie", cookie.as_str()),
            ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
            ("Accept-Language", "es-MX,es;q=0.9,en;q=0.8"),
        ],
        9000,
    )
    .await
}

fn parse_embed69_pow(html: &str) -> Option<(String, usize, String)> {
    let challenge = http::first_capture(
        r#"(?i)(?:const|let|var)\s+POW_CHALLENGE\s*=\s*["']([^"']+)["']"#,
        html,
    )
    .or_else(|| http::first_capture(r#"(?i)["']POW_CHALLENGE["']\s*:\s*["']([^"']+)["']"#, html))?;
    let difficulty = http::first_capture(
        r#"(?i)(?:const|let|var)\s+POW_DIFFICULTY\s*=\s*["']?(\d+)["']?"#,
        html,
    )
    .or_else(|| http::first_capture(r#"(?i)["']POW_DIFFICULTY["']\s*:\s*["']?(\d+)"#, html))?
        .parse::<usize>()
        .ok()?;
    if difficulty == 0 || difficulty > 6 {
        return None;
    }
    let salt = http::first_capture(
        r#"(?i)(?:const|let|var)\s+POW_SALT\s*=\s*["']([^"']*)["']"#,
        html,
    )
    .or_else(|| http::first_capture(r#"(?i)["']POW_SALT["']\s*:\s*["']([^"']*)["']"#, html))?;
    Some((challenge, difficulty, salt))
}

/// Find i such that sha256(challenge + i) hex starts with `difficulty` zeros; the AES-256 key is
/// sha256(challenge + i + salt).
fn solve_embed69_pow(challenge: &str, difficulty: usize, salt: &str) -> Option<(u64, [u8; 32])> {
    let target = "0".repeat(difficulty);
    for i in 0..5_000_000u64 {
        let h = sha256_hex(format!("{challenge}{i}").as_bytes());
        if h.starts_with(&target) {
            let digest = Sha256::digest(format!("{challenge}{i}{salt}").as_bytes());
            let mut key = [0u8; 32];
            key.copy_from_slice(&digest);
            return Some((i, key));
        }
    }
    None
}

fn decrypt_embed69(encrypted_b64: &str, key: &[u8; 32]) -> Option<String> {
    let raw = http::b64_decode(encrypted_b64)?;
    if raw.len() <= 16 {
        return None;
    }
    let (iv, ct) = raw.split_at(16);
    if ct.is_empty() || ct.len() % 16 != 0 {
        return None;
    }
    let dec = Aes256CbcDec::new_from_slices(key, iv).ok()?;
    let mut buf = ct.to_vec();
    let pt = dec.decrypt_padded_mut::<Pkcs7>(&mut buf).ok()?;
    String::from_utf8(pt.to_vec()).ok()
}

fn parse_embed69_data_link(html: &str) -> Vec<Value> {
    let Some(pos) = html.find("dataLink") else {
        return Vec::new();
    };
    let rest = &html[pos..];
    let Some(bs) = rest.find('[') else {
        return Vec::new();
    };
    let Some(arr) = read_balanced(html, pos + bs, '[', ']') else {
        return Vec::new();
    };
    serde_json::from_str::<Value>(&arr)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn decode_embed69_dot_link(link: &str) -> Option<String> {
    let parts: Vec<&str> = link.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let decoded = http::b64_decode_str(parts[1])?;
    if let Ok(v) = serde_json::from_str::<Value>(&decoded) {
        if let Some(u) = v.get("link").and_then(|x| x.as_str()) {
            return Some(u.replace("\\/", "/"));
        }
    }
    http::first_capture(r#"(?i)"link"\s*:\s*"([^"]+)""#, &decoded).map(|u| u.replace("\\/", "/"))
}

fn decode_embed69_link(link: &str, key: Option<&[u8; 32]>) -> Option<String> {
    if link.matches('.').count() == 2 {
        if let Some(u) = decode_embed69_dot_link(link) {
            return Some(u);
        }
    }
    if let Some(k) = key {
        if let Some(pt) = decrypt_embed69(link, k) {
            if let Ok(v) = serde_json::from_str::<Value>(pt.trim()) {
                for key_name in ["url", "link", "file", "source"] {
                    if let Some(u) = v.get(key_name).and_then(|x| x.as_str()) {
                        if u.starts_with("http") {
                            return Some(u.replace("\\/", "/"));
                        }
                    }
                }
            }
            let pt = pt.trim();
            if pt.starts_with("http") {
                return Some(pt.to_string());
            }
        }
    }
    if link.starts_with("http") {
        return Some(link.to_string());
    }
    None
}

async fn resolve_embed69(client: &reqwest::Client, url: &str, depth: u8) -> Option<DirectLink> {
    let f = fetch_page_anubis(client, url, None).await?;
    if f.status >= 400 && f.text.trim().is_empty() {
        return None;
    }
    let html = &f.text;
    let key: Option<[u8; 32]> = parse_embed69_pow(html)
        .and_then(|(challenge, difficulty, salt)| solve_embed69_pow(&challenge, difficulty, &salt))
        .map(|(_, key)| key);
    let mut links: Vec<String> = Vec::new();
    for item in parse_embed69_data_link(html) {
        let embeds = item
            .get("sortedEmbeds")
            .and_then(|x| x.as_array())
            .or_else(|| item.get("embeds").and_then(|x| x.as_array()));
        let Some(embeds) = embeds else { continue };
        for e in embeds {
            let server = e
                .get("servername")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if server == "download" {
                continue;
            }
            let Some(link) = e.get("link").and_then(|s| s.as_str()) else { continue };
            if link.is_empty() {
                continue;
            }
            if let Some(u) = decode_embed69_link(link, key.as_ref()) {
                if u.starts_with("http") && !links.contains(&u) {
                    links.push(u);
                }
            }
        }
    }
    if links.is_empty() {
        if let Some((u, _)) = find_media_url(html, &f.url) {
            links.push(u);
        }
    }
    for inner in links.into_iter().take(4) {
        let lower = inner.to_ascii_lowercase();
        if lower.contains(".m3u8") || lower.contains(".mp4") {
            if let Some(d) = link(inner.clone(), lower.contains(".m3u8"), Some(url)) {
                return Some(d);
            }
        }
        if let Some(d) = Box::pin(resolve_with_depth(client, &inner, Some(url), depth + 1)).await {
            return Some(d);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Embed-shortener JWT unwrap (embedshortener.co / fkplayer.xyz)
// ---------------------------------------------------------------------------

fn decode_embed_shortener(url: &str) -> Option<String> {
    let l = url.to_ascii_lowercase();
    if !(l.contains("embedshortener.") || l.contains("fkplayer.")) {
        return None;
    }
    let tok = url.split("/e/").nth(1)?.split(['?', '#']).next()?.to_string();
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let payload = http::b64_decode_str(parts[1])?;
    let v: Value = serde_json::from_str(&payload).ok()?;
    if let Some(embed) = v.get("embed").and_then(|x| x.as_str()) {
        if embed.starts_with("http") {
            return Some(embed.to_string());
        }
    }
    if let Some(link) = v.get("link").and_then(|x| x.as_str()) {
        let decoded = http::b64_decode_str(link)?;
        if decoded.starts_with("http") {
            return Some(decoded);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Vidara (POST /api/stream JSON; legacy GET fallback)
// ---------------------------------------------------------------------------

fn vidara_id(url: &str) -> Option<String> {
    http::first_capture(r#"(?i)/(?:e|player|embed|v)/([^/?#]+)"#, url).or_else(|| {
        let clean = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
        clean
            .rsplit('/')
            .next()
            .filter(|s| s.len() >= 6 && !s.contains('.'))
            .map(|s| s.to_string())
    })
}

fn vidara_stream_url(v: &Value) -> Option<String> {
    for k in ["streaming_url", "url", "file", "source"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
            if s.starts_with("http") {
                return Some(s.to_string());
            }
        }
    }
    v.get("data").and_then(vidara_stream_url)
}

async fn resolve_vidara(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let origin = origin_of(url);
    let id = vidara_id(url)?;
    if origin.is_empty() {
        return None;
    }
    let api = format!("{origin}/api/stream");
    let payload = serde_json::json!({ "filecode": &id, "device": "web", "codecs": Vec::<String>::new() });
    if let Ok(resp) = client
        .post(&api)
        .timeout(std::time::Duration::from_millis(8000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Origin", origin.as_str())
        .header("Referer", url)
        .json(&payload)
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(u) = vidara_stream_url(&v) {
                    if let Some(d) = link(u, true, Some(url)) {
                        return Some(with_extra(d, &[("Origin", origin.as_str())]));
                    }
                }
            }
        }
    }
    // Legacy GET endpoint (pre-2026 deployments).
    let legacy = format!("{api}?filecode={}", urlencode(&id));
    if let Some(v) = http::fetch_json(client, &legacy, &[("Referer", url), ("Accept", "application/json")], 7000).await {
        if let Some(u) = vidara_stream_url(&v) {
            if let Some(d) = link(u, true, Some(url)) {
                return Some(with_extra(d, &[("Origin", origin.as_str())]));
            }
        }
    }
    // Last resort: the embed page itself.
    if let Some(f) = http::fetch(client, url, Some(url), 8000).await {
        if f.status == 200 {
            return parse_generic_html(&f.text, &f.url);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Vidoza / YourUpload (simple HTML extractors)
// ---------------------------------------------------------------------------

async fn resolve_vidoza(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://vidoza.net/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    parse_vidoza_html(&f.text, &f.url)
}

fn parse_vidoza_html(html: &str, page_url: &str) -> Option<DirectLink> {
    if let Some(raw) = http::first_capture(r#"(?is)<source[^>]+src=["']([^"']+)["']"#, html) {
        let u = abs_url(page_url, &clean_js_url(&raw));
        if let Some(d) = link(u, false, Some(page_url)) {
            return Some(d);
        }
    }
    if let Some((u, hls)) = media_from_fields(html, page_url).or_else(|| find_media_url(html, page_url)) {
        return link(u, hls, Some(page_url));
    }
    None
}

async fn resolve_yourupload(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some("https://yourupload.com/"), 8000).await?;
    if f.status != 200 {
        return None;
    }
    if let Some(raw) = http::first_capture(r#"(?i)(?:file|src)\s*:\s*["']([^"']+\.(?:m3u8|mp4)[^"']*)["']"#, &f.text) {
        let u = abs_url(&f.url, &clean_js_url(&raw));
        let hls = u.to_ascii_lowercase().contains(".m3u8");
        if let Some(d) = link(u, hls, Some("https://yourupload.com/")) {
            return Some(d);
        }
    }
    parse_generic_html(&f.text, &f.url)
}

// ---------------------------------------------------------------------------
// Generic (unknown hosts, wrapper players, last resort)
// ---------------------------------------------------------------------------

async fn resolve_generic(client: &reqwest::Client, url: &str) -> Option<DirectLink> {
    let f = http::fetch(client, url, Some(url), 8000).await?;
    if f.status >= 400 && f.text.trim().is_empty() {
        return None;
    }
    parse_generic_html(&f.text, &f.url)
}

fn parse_generic_html(html: &str, page_url: &str) -> Option<DirectLink> {
    let origin = origin_of(page_url);
    let referer = if origin.is_empty() { page_url.to_string() } else { format!("{origin}/") };
    let text = unpacked_text(html);
    if let Some((u, hls)) = media_from_fields(&text, page_url).or_else(|| find_media_url(&text, page_url)) {
        return link(u, hls, Some(&referer));
    }
    None
}

// ---------------------------------------------------------------------------
// Unit tests (pure parsers, static fixtures, no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn unh(h: &str) -> String {
        String::from_utf8(hex::decode(h).unwrap()).unwrap()
    }

    // F7-encoded JSON {"source":"https://cdn.voe.test/hls/master.m3u8?t=1",...} (rot13 + noise)
    const VOE_ENC_HEX: &str = "4451416b40244755666d4532706c6e79715e5e617347416a47332a7e6b4d467a71394649637972494f594d4b5638457a71394a486361725374314d4748346f54496848474943724b57394d6163494632716c474a6b466f55636a4d77443841544d394a4749706f4878314a6d41454a7931386f3063716f5563664755666d4532706c6e7971617347416a47336b4d467a71394649637972494f594d4b5638457a71394a486361725374314d4748346f54496848474943724b57394d6163494632716c474a6b466f5374314b556b4d417a4939474b6b62";
    // AES-256-CBC(iv||ct) of {"url":"https://vidhide.test/e/abc123xyz",...}, key = PoW(c0ffee1234,2,s4lt99)
    const E69_ENC_HEX: &str = "41414543417751464267634943516f4c4441304f4435534335366a6176326e4b2b397943664f3743635638764f4e676b684155697a416d533436427758366858615831695259654e6f5a6e657454517656444865706179574538363447626f4f44325573724934504c33773d";
    // "a." + b64({"link":"https://voe.test/e/xyz789"}) + ".c"
    const E69_DOT_HEX: &str = "612e65794a7361573572496a6f67496d68306448427a4f693876646d396c4c6e526c633351765a53393465586f334f446b6966513d3d2e63";

    #[test]
    fn classify_hosts() {
        assert_eq!(classify_host("https://streamwish.to/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://hanerix.com/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://hglink.to/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://wishfast.top/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://sfastwish.com/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://embedwish.com/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://awish.pro/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://strwish.com/e/abc"), EmbedHost::StreamWish);
        assert_eq!(classify_host("https://vidhidepro.com/v/abc"), EmbedHost::VidHide);
        assert_eq!(classify_host("https://voe.sx/e/abc"), EmbedHost::Voe);
        assert_eq!(classify_host("https://mixdrop.co/e/abc"), EmbedHost::MixDrop);
        assert_eq!(classify_host("https://vidara.so/e/abc"), EmbedHost::Vidara);
        assert_eq!(classify_host("https://embed69.org/f/abc"), EmbedHost::Embed69);
        assert_eq!(classify_host("https://vimeos.net/e/abc"), EmbedHost::Vimeos);
        assert_eq!(classify_host("https://streamtape.com/e/abc"), EmbedHost::StreamTape);
        assert_eq!(classify_host("https://unknown.site/e/abc"), EmbedHost::Unknown);
    }

    #[test]
    fn voe_f7_decode() {
        let enc = unh(VOE_ENC_HEX);
        let decoded = decode_voe_f7(&enc).unwrap();
        assert!(decoded.contains("https://cdn.voe.test/hls/master.m3u8?t=1"));
        let html = format!(r#"<html><script type="application/json">"{enc}"</script></html>"#);
        let (u, hls) = parse_voe_html(&html, "https://voe.sx/e/abc").unwrap();
        assert_eq!(u, "https://cdn.voe.test/hls/master.m3u8?t=1");
        assert!(hls);
    }

    #[test]
    fn mixdrop_packer_radix10() {
        // Radix 10 (mxdrop.click since Dec 2026): indices are decimal tokens.
        let html = r#"<html><script>eval(function(p,a,c,k,e,d){return p}('0.1="2"',10,3,'MDCore|wurl|https://cdn.mx.test/v.mp4?t=1'.split('|'),0,{}))</script></html>"#;
        let d = parse_mixdrop_html(html, "https://mixdrop.co/e/abc123").unwrap();
        assert_eq!(d.url, "https://cdn.mx.test/v.mp4?t=1");
        assert_eq!(d.referer.as_deref(), Some("https://mixdrop.co/"));
        assert!(!d.is_hls);
    }

    #[test]
    fn streamwish_and_vidhide_packers() {
        // radix 62 packed `sources:[{file:"...m3u8",type:"hls"}]`
        let sw = r#"<script>eval(function(p,a,c,k,e,d){return p}('0:[{1:"4",2:"3"}]',62,5,'sources|file|type|hls|https://cdn.sw.test/hls/master.m3u8?t=abc'.split('|'),0,{}))</script>"#;
        let d = parse_generic_html(sw, "https://hanerix.com/abc123").unwrap();
        assert_eq!(d.url, "https://cdn.sw.test/hls/master.m3u8?t=abc");
        assert!(d.is_hls);
        // vidhide packed `links={"hls4":"/hls/abc/master.m3u8"}` → relative to embed origin
        let vh = r#"<script>eval(function(p,a,c,k,e,d){return p}('0={"1":"2"}',36,3,'links|hls4|/hls/abc/master.m3u8'.split('|'),0,{}))</script>"#;
        let d = parse_vidhide_html(vh, "https://vidhidepro.com/v/x1").unwrap();
        assert_eq!(d.url, "https://vidhidepro.com/hls/abc/master.m3u8");
        assert_eq!(d.referer.as_deref(), Some("https://vidhidepro.com/"));
    }

    #[test]
    fn streamwish_id_extraction() {
        assert_eq!(streamwish_id("https://streamwish.to/e/jb9ullsnig7l").as_deref(), Some("jb9ullsnig7l"));
        assert_eq!(streamwish_id("https://hanerix.com/e/abc123").as_deref(), Some("abc123"));
        assert_eq!(streamwish_id("https://hanerix.com/s7jqsbnmg45l").as_deref(), Some("s7jqsbnmg45l"));
        assert_eq!(streamwish_id("https://videos.example.org/watch"), None);
    }

    #[test]
    fn mp4upload_and_uqload() {
        let mp = r#"<script>eval(function(p,a,c,k,e,d){return p}('0:[{1:"2"}]',62,3,'sources|file|https://cdn.mp4up.test/v.mp4'.split('|'),0,{}))</script>"#;
        let d = parse_mp4upload_html(mp, "https://mp4upload.com/embed-abc.html").unwrap();
        assert_eq!(d.url, "https://cdn.mp4up.test/v.mp4");
        let uq = r#"<script>player.setup({sources: [ { type: 'video/mp4', src: 'https://cdn.uq.test/v.mp4' } ]});</script>"#;
        let d = parse_uqload_html(uq, "https://uqload.com/embed-abc.html").unwrap();
        assert_eq!(d.url, "https://cdn.uq.test/v.mp4");
        assert_eq!(d.referer.as_deref(), Some("https://uqload.com/"));
    }

    #[test]
    fn streamtape_botlink_concat() {
        let html = r#"<script>
        document.getElementById('botlink').innerHTML = '//streamtape.com/get_video?id=AbC123' + ('&expires=1700&ip=1.2.3.4&token=ToK9&stream=1').substring(0);
        </script>"#;
        let d = parse_streamtape_html(html, "https://streamtape.com/e/AbC123").unwrap();
        assert_eq!(
            d.url,
            "https://streamtape.com/get_video?id=AbC123&expires=1700&ip=1.2.3.4&token=ToK9&stream=1"
        );
        assert_eq!(d.referer.as_deref(), Some("https://streamtape.com/e/AbC123"));
        // robotlink variant with a substring offset and no &stream=1
        let html2 = r#"<script>document.getElementById("robotlink").innerHTML = '//streamtape.com/get_video?id=Zz9' + ('xxx&token=T77').substring(3);</script>"#;
        let d2 = parse_streamtape_html(html2, "https://streamtape.com/e/Zz9").unwrap();
        assert_eq!(d2.url, "https://streamtape.com/get_video?id=Zz9&token=T77&stream=1");
    }

    #[test]
    fn okru_data_options_and_videos() {
        // metadata as an object inside data-options (HTML entities)
        let html = r#"<div data-options="{&quot;flashvars&quot;:{&quot;metadata&quot;:{&quot;hlsManifestUrl&quot;:&quot;https://ok.test/hls/master.m3u8?x=1&quot;}}}"></div>"#;
        let d = parse_okru_html(html).unwrap();
        assert_eq!(d.url, "https://ok.test/hls/master.m3u8?x=1");
        assert_eq!(d.referer.as_deref(), Some("https://ok.ru/"));
        // metadata as an escaped JSON string
        let html2 = r#"<div data-options="{&quot;flashvars&quot;:{&quot;metadata&quot;:&quot;{\&quot;hlsManifestUrl\&quot;:\&quot;https://ok.test/hls/master.m3u8?x=1\&quot;}&quot;}}"></div>"#;
        let d2 = parse_okru_html(html2).unwrap();
        assert_eq!(d2.url, "https://ok.test/hls/master.m3u8?x=1");
        // videos[] fallback picks the first by quality order
        let html3 = r#"<div data-options="{&quot;flashvars&quot;:{&quot;metadata&quot;:{&quot;videos&quot;:[{&quot;name&quot;:&quot;low&quot;,&quot;url&quot;:&quot;https://ok.test/low.mp4&quot;},{&quot;name&quot;:&quot;hd&quot;,&quot;url&quot;:&quot;https://ok.test/hd.mp4&quot;}]}}}"></div>"#;
        let d3 = parse_okru_html(html3).unwrap();
        assert_eq!(d3.url, "https://ok.test/hd.mp4");
        assert_eq!(okru_id("https://ok.ru/videoembed/123456789").as_deref(), Some("123456789"));
        assert_eq!(okru_id("https://ok.ru/video/123?mid=42").as_deref(), Some("123"));
    }

    #[test]
    fn dood_pass_md5_and_random() {
        let html = r#"<script>$.get('/pass_md5/abc123/hash987', function(data){ $('#v').attr('src', data); });</script>"#;
        assert_eq!(parse_dood_page(html).as_deref(), Some("/pass_md5/abc123/hash987"));
        let r = random_alnum(10);
        assert_eq!(r.len(), 10);
        assert!(r.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn goodstream_and_fastream_and_vidoza() {
        let gs = r#"<script>jwplayer("v").setup({file: "https://cdn.gs.test/hls/master.m3u8"});</script>"#;
        let d = parse_goodstream_html(gs, "https://goodstream.one/e/abc").unwrap();
        assert_eq!(d.url, "https://cdn.gs.test/hls/master.m3u8");
        assert_eq!(d.referer.as_deref(), Some("https://goodstream.one/"));

        let fs = r#"<script>eval(function(p,a,c,k,e,d){return p}('0:"1"',62,2,'file|https://cdn.fs.test/hls/master.m3u8'.split('|'),0,{}))</script>"#;
        let d = parse_generic_html(fs, "https://fastream.to/embed-x.html").unwrap();
        assert_eq!(d.url, "https://cdn.fs.test/hls/master.m3u8");

        let vz = r#"<video><source src="https://cdn.vz.test/v.mp4" type="video/mp4"></video>"#;
        let d = parse_vidoza_html(vz, "https://vidoza.net/embed-abc.html").unwrap();
        assert_eq!(d.url, "https://cdn.vz.test/v.mp4");
    }

    #[test]
    fn generic_media_extraction() {
        let html = r#"<script>var player = jwplayer("v").setup({sources:[{file:"https:\/\/cdn.gen.test\/hls\/master.m3u8?t=1\u0026y=2"}]});</script>"#;
        let d = parse_generic_html(html, "https://site.test/embed/1").unwrap();
        assert_eq!(d.url, "https://cdn.gen.test/hls/master.m3u8?t=1&y=2");
        assert!(d.is_hls);
        assert_eq!(d.referer.as_deref(), Some("https://site.test/"));
        // packed fallback
        let packed = r#"<script>eval(function(p,a,c,k,e,d){return p}('0="1"',62,2,'file|https://cdn.gen.test/v.mp4'.split('|'),0,{}))</script>"#;
        let d = parse_generic_html(packed, "https://site.test/embed/2").unwrap();
        assert_eq!(d.url, "https://cdn.gen.test/v.mp4");
        assert!(!d.is_hls);
        // no media → None
        assert!(parse_generic_html("<html><body>nothing</body></html>", "https://site.test/").is_none());
    }

    #[test]
    fn embed69_dot_link_and_aes() {
        let dot = unh(E69_DOT_HEX);
        assert_eq!(decode_embed69_dot_link(&dot).as_deref(), Some("https://voe.test/e/xyz789"));
        let (nonce, key) = solve_embed69_pow("c0ffee1234", 2, "s4lt99").unwrap();
        assert_eq!(nonce, 178);
        assert_eq!(
            hex::encode(key),
            "1fed1c979b4a32b1b91a7a02a0a057a1c175f087de77a239a5c3d41a365e7aa6"
        );
        let enc = unh(E69_ENC_HEX);
        let pt = decrypt_embed69(&enc, &key).unwrap();
        assert!(pt.contains("https://vidhide.test/e/abc123xyz"));
        assert_eq!(
            decode_embed69_link(&enc, Some(&key)).as_deref(),
            Some("https://vidhide.test/e/abc123xyz")
        );
    }

    #[test]
    fn embed69_page_parse() {
        let enc = unh(E69_ENC_HEX);
        let dot = unh(E69_DOT_HEX);
        let html = format!(
            "<script>const POW_CHALLENGE = 'c0ffee1234'; const POW_DIFFICULTY = 2; const POW_SALT = 's4lt99'; var dataLink = [{{\"video_language\":\"LAT\",\"sortedEmbeds\":[{{\"servername\":\"Download\",\"link\":\"{dot}\"}},{{\"servername\":\"VidHide\",\"link\":\"{enc}\"}}]}}];</script>"
        );
        let (challenge, difficulty, salt) = parse_embed69_pow(&html).unwrap();
        assert_eq!(challenge, "c0ffee1234");
        assert_eq!(difficulty, 2);
        assert_eq!(salt, "s4lt99");
        let dl = parse_embed69_data_link(&html);
        assert_eq!(dl.len(), 1);
        let emb = dl[0].get("sortedEmbeds").unwrap().as_array().unwrap();
        assert_eq!(emb.len(), 2);
        assert_eq!(emb[0].get("servername").unwrap().as_str(), Some("Download"));
        assert_eq!(emb[1].get("link").unwrap().as_str(), Some(enc.as_str()));
    }

    #[test]
    fn vimeos_grant_form_and_vidara() {
        let html = r#"<script>
          window.xvsPlayback = XVSPlaybackGuard.create({"url":"https:\/\/cdn.vimeos.test\/master.m3u8?t=1","credential":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"});
        </script>"#;
        let (u, c) = vimeos_find_grant(html).unwrap();
        assert_eq!(u, "https://cdn.vimeos.test/master.m3u8?t=1");
        assert_eq!(c, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let page = r#"<form id="F" action="/play" method="post">
          <input type="hidden" name="pg_challenge" value="abc">
          <input type="hidden" name="op" value="playback">
        </form>"#;
        let inputs = vimeos_hidden_inputs(page);
        assert!(inputs.contains(&("pg_challenge".to_string(), "abc".to_string())));
        assert!(inputs.contains(&("op".to_string(), "playback".to_string())));

        assert_eq!(vidara_id("https://vidara.so/e/6avf1Pm4KcxXu").as_deref(), Some("6avf1Pm4KcxXu"));
        assert_eq!(vidara_id("https://vidara.to/player/abc_DEF-123").as_deref(), Some("abc_DEF-123"));
        let v: Value = serde_json::from_str(
            r#"{"streaming_url":"https://cdn.vid.test/hls/master.m3u8?token=1","view_token":"x"}"#,
        )
        .unwrap();
        assert_eq!(
            vidara_stream_url(&v).as_deref(),
            Some("https://cdn.vid.test/hls/master.m3u8?token=1")
        );
    }

    #[test]
    fn bysezoxexe_and_anubis_parse() {
        assert_eq!(
            extract_bysezoxexe_token(
                r#"<script>window.__DATA__={"token":"tok_abcdef12"}</script>"#,
                "https://bysezoxexe.com/e/x"
            )
            .as_deref(),
            Some("tok_abcdef12")
        );
        let d = parse_bysezoxexe_payload(
            r#"{"streaming_url":"https://cdn.bz.test/hls/master.m3u8"}"#,
            "https://bysezoxexe.com",
        )
        .unwrap();
        assert_eq!(d.url, "https://cdn.bz.test/hls/master.m3u8");
        assert_eq!(d.referer.as_deref(), Some("https://bysezoxexe.com/"));

        let html = r#"<html><script id="anubis_challenge" type="application/json">{"challenge":{"id":"abc","randomData":"deadbeef"},"rules":{"difficulty":2}}</script></html>"#;
        let (data, id, diff) = parse_anubis_challenge(html).unwrap();
        assert_eq!((data.as_str(), id.as_str(), diff), ("deadbeef", "abc", 2));
        let (hash, nonce) = solve_anubis("deadbeef", 1).unwrap();
        assert!(hash.starts_with('0'));
        assert!(hash == sha256_hex(format!("deadbeef{nonce}").as_bytes()));
    }

    #[test]
    fn fake_urls_and_embed_shortener() {
        assert!(is_known_fake_url("https://test-videos.co.uk/vids/big_buck_bunny/mp4/x.mp4"));
        assert!(!is_known_fake_url("https://cdn.real.test/master.m3u8"));
        // `embed` payload wraps the real embed
        let tok = http::b64_decode_str(&unh("65794a6c62574a6c5a434936496d68306448427a4f693876646d396c4c6e526c633351765a533968596d4d696651")).unwrap();
        assert!(tok.contains("https://voe.test/e/abc"));
        assert_eq!(decode_embed_shortener("https://other.test/e/x.y"), None);
    }
}
