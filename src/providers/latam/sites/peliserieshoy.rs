//! PelisSeriesHoy player (player.pelisserieshoy.com) scraper.
//! Ported from KennethJYS/Nuvio-Providers-Latino `providers/peliserieshoy.js` (live-checked 2026-12-28;
//! currently gated by Cloudflare / "App o navegador no compatible" for non-browser clients -> fails closed).
//!
//! flow: slug = imdbId (movie) or imdbId-SxEE (series)
//!   GET  /f/<slug>          -> const _t, var _qk + function _q9() -> rt, var _qc
//!   tk = fnv1a(rt + "|clk|" + qc)
//!   POST /s.php (a=click)   -> sets session (ignored)
//!   POST /s.php (a=1)       -> { langs_s: { LAT: [[name,hash],...], ESP, SUB } }
//!   POST /s.php (a=2, v=hash) -> { u, sig, quality|q, type|src }
//!   sig present -> /p.php?url=<enc u>&sig=<enc sig> ; else direct .mp4/.m3u8

use super::super::embeds::DirectLink;
use super::super::http::{first_capture, Fetched, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://player.pelisserieshoy.com";

fn fnv1a(s: &str) -> String {
    let mut h: u32 = 2166136261;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    format!("{h:x}")
}

fn extract_rt(html: &str) -> Option<String> {
    let qk = first_capture(r##"var _qk\s*=\s*(\[[^\]]+\])"##, html)?;
    let arr: Vec<String> = serde_json::from_str(&qk).ok()?;
    let body = first_capture(r##"function _q9\(\)\{return ([^}]+);\}"##, html)?;
    let re = Regex::new(r##"\[(\d+)\]"##).ok()?;
    let mut out = String::new();
    for c in re.captures_iter(&body) {
        let idx: usize = c[1].parse().ok()?;
        out.push_str(arr.get(idx)?);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &[(String, String)],
    referer: &str,
    origin: &str,
) -> Option<Fetched> {
    let body: String = form
        .iter()
        .map(|(k, v)| {
            let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            format!("{}={}", enc(k), enc(v))
        })
        .collect::<Vec<_>>()
        .join("&");
    let resp = client
        .post(url)
        .timeout(Duration::from_millis(6000))
        .header("User-Agent", BROWSER_UA)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json, text/plain, */*")
        .header("Referer", referer)
        .header("Origin", origin)
        .body(body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some(Fetched { status, text, url: url.to_string() })
}

fn lang_label(lang: &str) -> &'static str {
    match lang {
        "LAT" => "Latino",
        "ESP" => "Spanish",
        "SUB" => "Spanish sub",
        _ => "Latino",
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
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
    let slug = if meta.is_series() {
        format!(
            "{}-{}x{:02}",
            imdb,
            season.unwrap_or(1),
            episode.unwrap_or(1)
        )
    } else {
        imdb.to_string()
    };
    let html_url = format!("{BASE}/f/{slug}");
    let Some(page) = post_get(client, &html_url).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let Some(tok) = first_capture(r##"const _t\s*=\s*'([^']+)'"##, &page.text) else {
        return Vec::new();
    };
    let Some(rt) = extract_rt(&page.text) else { return Vec::new() };
    let qc = first_capture(r##"var _qc\s*=\s*"([^"]*)""##, &page.text).unwrap_or_else(|| slug.clone());
    let tk = fnv1a(&format!("{rt}|clk|{qc}"));
    let base_form = || {
        vec![
            ("tok".to_string(), tok.clone()),
            ("rt".to_string(), rt.clone()),
            ("tk".to_string(), tk.clone()),
        ]
    };

    let mut click = base_form();
    click.push(("a".to_string(), "click".to_string()));
    let _ = post_form(client, &format!("{BASE}/s.php"), &click, &html_url, BASE).await;

    let mut scan_form = base_form();
    scan_form.push(("a".to_string(), "1".to_string()));
    let Some(scan) = post_form(client, &format!("{BASE}/s.php"), &scan_form, &html_url, BASE).await else {
        return Vec::new();
    };
    if scan.status != 200 {
        return Vec::new();
    }
    let Ok(scan_json) = serde_json::from_str::<Value>(&scan.text) else { return Vec::new() };
    let Some(langs) = scan_json.get("langs_s").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for lang in ["LAT", "ESP", "SUB"] {
        let Some(servers) = langs.get(lang).and_then(|v| v.as_array()) else { continue };
        let mut lang_streams = Vec::new();
        for server in servers.iter().take(3) {
            let Some(arr) = server.as_array() else { continue };
            let label = arr.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let hash = arr.get(1).and_then(|v| v.as_str()).unwrap_or("");
            if hash.is_empty() {
                continue;
            }
            let mut form = base_form();
            form.push(("a".to_string(), "2".to_string()));
            form.push(("v".to_string(), hash.to_string()));
            let Some(resp) = post_form(client, &format!("{BASE}/s.php"), &form, &html_url, BASE).await else {
                continue;
            };
            if resp.status != 200 {
                continue;
            }
            let Ok(d) = serde_json::from_str::<Value>(&resp.text) else { continue };
            if d.get("type").and_then(|v| v.as_str()) == Some("error") {
                continue;
            }
            let Some(u) = d.get("u").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
                continue;
            };
            if u.contains("p.php?v=") || u.is_empty() {
                continue;
            }
            let target = if u.starts_with('/') { format!("{BASE}{u}") } else { u.clone() };
            let quality = d
                .get("quality")
                .or_else(|| d.get("q"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let direct = if let Some(sig) = d.get("sig").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                Some(DirectLink {
                    url: format!("{BASE}/p.php?url={}&sig={}", enc(&target), enc(sig)),
                    is_hls: target.contains(".m3u8"),
                    referer: Some(BASE.to_string()),
                    user_agent: None,
                    cookie: None, extra_headers: vec![], })
            } else if d.get("type").and_then(|v| v.as_str()) == Some("mp4")
                || target.contains(".mp4")
                || target.contains(".m3u8")
            {
                Some(DirectLink {
                    is_hls: target.contains(".m3u8"),
                    url: target,
                    referer: Some(BASE.to_string()),
                    user_agent: None,
                    cookie: None, extra_headers: vec![], })
            } else {
                None
            };
            let _ = label;
            if let Some(direct) = direct {
                lang_streams.push(resolved_from_direct(
                    "PelisSeriesHoy",
                    direct,
                    lang_label(lang),
                    quality.as_deref().and_then(super::super::http::quality_from_str),
                    74,
                ));
            }
        }
        if !lang_streams.is_empty() {
            out.extend(lang_streams);
            break;
        }
    }
    out
}

async fn post_get(client: &reqwest::Client, url: &str) -> Option<Fetched> {
    let resp = client
        .get(url)
        .timeout(Duration::from_millis(6000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .header("Referer", "https://sololatino.net/")
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some(Fetched { status, text, url: url.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rt_and_tk() {
        let html = r##"<script>
        const _t = 'abcTOKEN';
        var _qk = ["foo","bar","baz"];
        function _q9(){return _qk[2]+_qk[0]+_qk[1];}
        var _qc = "qcid";
        </script>"##;
        assert_eq!(first_capture(r##"const _t\s*=\s*'([^']+)'"##, html).unwrap(), "abcTOKEN");
        let rt = extract_rt(html).unwrap();
        assert_eq!(rt, "bazfoobar");
        assert_eq!(fnv1a("abc|clk|xyz"), "d80aa178");
        assert_eq!(fnv1a(&format!("{rt}|clk|{}", "qcid")), fnv1a("bazfoobar|clk|qcid"));
        assert_eq!(lang_label("LAT"), "Latino");
        assert_eq!(lang_label("SUB"), "Spanish sub");
    }
}
