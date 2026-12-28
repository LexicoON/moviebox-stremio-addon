//! EliFilms / AllCalidad (allcalidad.cc) scraper.
//! Ported from latinuvio-V2 `providers/elifilms.js` (live-checked 2026-12-28: catalog API + player URLs work).
//!
//! catalog  GET /api/rest/v1/search?q=<q>&page=1      -> items {kind,slug,title,tmdb_id,year,catalog_item_id}
//! content  GET /api/rest/v1/content/<kind>/<slug>    -> item.player_url (https://videoapp.mov/e/...)
//! episodes GET /api/rest/v1/episodes?item_id=&season= -> [{season,episode,player_url}]
//! player   GET <player_url> -> iframe / vimeos embed
//! vimeos   window.VIDAPI_CF_STREAM_RESPONSE data.stream_urls[] or eval-packed m3u8

use super::super::embeds::DirectLink;
use super::super::http::{
    fetch as http_get, fetch_json, first_capture, quality_from_str, unescape_html, unpack_packer,
    BROWSER_UA,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;

const HOST: &str = "https://allcalidad.cc";
const API: &str = "https://allcalidad.cc/api/rest/v1";

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn norm_title_js(s: &str) -> String {
    // NFD-ish lowercase, strip () [] groups, non-alnum -> spaces
    let paren = Regex::new(r"\([^)]*\)|\[[^\]]*\]").ok();
    let s2 = paren.map(|re| re.replace_all(s, " ").to_string()).unwrap_or_else(|| s.to_string());
    super::super::http::norm_title(&s2)
}

fn score_catalog_item(
    item: &Value,
    tmdb_id: Option<u64>,
    titles_norm: &[String],
    year: Option<u16>,
    kind: &str,
) -> i32 {
    if item.get("kind").and_then(|v| v.as_str()) != Some(kind) {
        return -1;
    }
    let mut score: i32 = 0;
    let item_tmdb = match item.get("tmdb_id") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse::<u64>().ok(),
        _ => None,
    };
    let tmdb_hit = matches!((item_tmdb, tmdb_id), (Some(a), Some(b)) if a == b);
    if tmdb_hit {
        score += 1000;
    } else {
        let title = norm_title_js(item.get("title").and_then(|v| v.as_str()).unwrap_or(""));
        if title.is_empty() {
            return -1;
        }
        let exact = titles_norm.iter().any(|t| t == &title);
        let loose = titles_norm
            .iter()
            .any(|t| t.len() >= 3 && (title.contains(t.as_str()) || t.contains(title.as_str())));
        if exact {
            score += 100;
        } else if loose {
            score += 40;
        } else {
            return -1;
        }
    }
    let item_year = item.get("year").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let tmdb_year = year.unwrap_or(0) as i32;
    if item_year > 0 && tmdb_year > 0 {
        let delta = (item_year - tmdb_year).abs();
        if delta == 0 {
            score += 30;
        } else if delta <= 1 {
            score += 15;
        } else if delta > 2 {
            score -= 20;
        }
    }
    score
}

fn read_balanced_object(source: &str, start: usize) -> Option<&str> {
    let bytes = source.as_bytes();
    if *bytes.get(start)? != b'{' {
        return None;
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&source[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_stream_urls(html: &str) -> Vec<String> {
    let Some(marker) = html.find("VIDAPI_CF_STREAM_RESPONSE") else { return Vec::new() };
    let Some(rel) = html[marker..].find('{') else { return Vec::new() };
    let start = marker + rel;
    let Some(obj) = read_balanced_object(html, start) else { return Vec::new() };
    let Ok(v) = serde_json::from_str::<Value>(obj) else { return Vec::new() };
    v.pointer("/data/stream_urls")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|u| u.as_str())
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                .map(|u| u.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn first_m3u8(text: &str) -> Option<String> {
    let esc_re = Regex::new(r##"(?i)https?:\\?/\\?/[^\s"'<]+\.m3u8[^\s"'<]*"##).ok()?;
    if let Some(m) = esc_re.find(text) {
        return Some(m.as_str().replace("\\/", "/"));
    }
    let plain = Regex::new(r##"(?i)https?://[^\s"'<]+\.m3u8[^\s"'<]*"##).ok()?;
    plain.find(text).map(|m| m.as_str().to_string())
}

fn origin_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")))
        .unwrap_or_else(|| HOST.to_string())
}

async fn resolve_vimeos_embed(
    client: &reqwest::Client,
    embed_url: &str,
    referer: &str,
) -> Option<DirectLink> {
    let f = http_get(&client, embed_url, Some(referer), 5000).await?;
    if f.status != 200 {
        return None;
    }
    let html = f.text;
    if let Some(candidate) = extract_stream_urls(&html).into_iter().next() {
        return Some(DirectLink {
            is_hls: candidate.contains(".m3u8"),
            url: candidate,
            referer: None,
            user_agent: None,
            cookie: None, extra_headers: vec![], });
    }
    if let Some(unpacked) = unpack_packer(&html) {
        if let Some(candidate) = first_m3u8(&unpacked) {
            let rf = format!("{}/", origin_of(&candidate));
            return Some(DirectLink {
                is_hls: true,
                url: candidate,
                referer: Some(rf),
                user_agent: None,
                cookie: None, extra_headers: vec![], });
        }
    }
    if let Some(candidate) = first_m3u8(&html) {
        let rf = format!("{}/", origin_of(&candidate));
        return Some(DirectLink {
            is_hls: true,
            url: candidate,
            referer: Some(rf),
            user_agent: None,
            cookie: None, extra_headers: vec![], });
    }
    let _ = BROWSER_UA;
    None
}

async fn resolve_player_url(client: &reqwest::Client, player_url: &str) -> Option<DirectLink> {
    if player_url.contains("vimeos.") {
        return resolve_vimeos_embed(client, player_url, &format!("{HOST}/")).await;
    }
    let page = http_get(&client, player_url, Some(&format!("{HOST}/")), 5000).await?;
    if page.status != 200 {
        return None;
    }
    let mut frame: Option<String> = first_capture(r##"(?i)<iframe[^>]+src=["']([^"']+)["']"##, &page.text);
    if frame.is_none() {
        frame = first_capture(
            r##"(?i)https?://[^"'\s<>]*vimeos\.[a-z]+/[^"'\s<>]+"##,
            &page.text,
        );
    }
    let mut frame = unescape_html(&frame?);
    frame = frame.replace("\\/", "/");
    if let Some(rest) = frame.strip_prefix("//") {
        frame = format!("https://{rest}");
    }
    let origin = origin_of(player_url);
    resolve_vimeos_embed(client, &frame, &format!("{origin}/")).await
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let titles_norm: Vec<String> = titles.iter().map(|t| norm_title_js(t)).filter(|t| !t.is_empty()).collect();
    if titles_norm.is_empty() {
        return Vec::new();
    }
    let kind = if meta.is_series() { "serie" } else { "movie" };

    // 1) queries
    let mut queries: Vec<String> = Vec::new();
    let mut qseen = std::collections::HashSet::new();
    for t in &titles {
        let full = t.trim().to_string();
        if full.len() >= 3 && qseen.insert(full.clone()) {
            queries.push(full);
        }
        let short = t
            .trim()
            .split_whitespace()
            .filter(|w| w.chars().count() > 1)
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        if short.len() >= 3 && qseen.insert(short.clone()) {
            queries.push(short);
        }
    }
    queries.truncate(5);

    let referer = format!("{HOST}/");
    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(Value, i32)> = Vec::new();
    for q in &queries {
        let url = format!("{API}/search?q={}&page=1", enc(q));
        let Some(json) = fetch_json(
            client,
            &url,
            &[
                ("Accept", "application/json, text/plain, */*"),
                ("Referer", referer.as_str()),
                ("Origin", HOST),
            ],
            5000,
        )
        .await
        else {
            continue;
        };
        let Some(items) = json.get("items").and_then(|v| v.as_array()) else { continue };
        for item in items {
            let key = item
                .get("catalog_item_id")
                .map(|v| v.to_string())
                .or_else(|| item.get("slug").and_then(|v| v.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            let sc = score_catalog_item(item, meta.tmdb_id, &titles_norm, meta.year, kind);
            if sc > 0 {
                scored.push((item.clone(), sc));
            }
        }
        if scored.iter().any(|(_, s)| *s >= 1000) {
            break;
        }
    }
    if scored.is_empty() {
        return Vec::new();
    }
    scored.sort_by(|a, b| b.1.cmp(&a.1));

    let mut out = Vec::new();
    for (item, _) in scored.into_iter().take(3) {
        if out.len() >= 2 {
            break;
        }
        let slug = item.get("slug").and_then(|v| v.as_str()).unwrap_or("");
        let item_tmdb = match item.get("tmdb_id") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.parse::<u64>().ok(),
            _ => meta.tmdb_id,
        };
        let catalog_id = item.get("catalog_item_id").map(|v| v.to_string()).unwrap_or_default();
        let mut candidates: Vec<String> = Vec::new();
        if kind == "movie" {
            if let Some(id) = item_tmdb {
                candidates.push(format!("https://videoapp.mov/e/movie/{id}"));
            }
        } else {
            let s = season.unwrap_or(1);
            let e = episode.unwrap_or(1);
            if !catalog_id.is_empty() {
                let url = format!("{API}/episodes?item_id={}", enc(&catalog_id));
                if let Some(eps) = fetch_json(
                    client,
                    &url,
                    &[("Accept", "application/json"), ("Referer", referer.as_str())],
                    5000,
                )
                .await
                .and_then(|j| j.get("episodes").and_then(|v| v.as_array()).cloned())
                {
                    for ep in eps {
                        let es = ep.get("season").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
                        let ee = ep.get("episode").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
                        if es == s && ee == e {
                            if let Some(pu) = ep.get("player_url").and_then(|v| v.as_str()) {
                                candidates.push(pu.to_string());
                            }
                            break;
                        }
                    }
                }
            }
            if let Some(id) = item_tmdb {
                candidates.push(format!("https://videoapp.mov/e/tv/{id}/{s}/{e}"));
            }
        }
        // movie fallback: content endpoint player_url
        if kind == "movie" && !slug.is_empty() {
            let url = format!("{API}/content/movie/{}", enc(slug));
            if let Some(content) = fetch_json(
                client,
                &url,
                &[("Accept", "application/json"), ("Referer", referer.as_str())],
                5000,
            )
            .await
            {
                if let Some(pu) = content.pointer("/item/player_url").and_then(|v| v.as_str()) {
                    if !candidates.iter().any(|c| c == pu) {
                        candidates.push(pu.to_string());
                    }
                }
            }
        }
        for player_url in candidates {
            if player_url.is_empty() {
                continue;
            }
            if let Some(direct) = resolve_player_url(client, &player_url).await {
                let q = quality_from_str(&direct.url);
                out.push(resolved_from_direct("EliFilms", direct, "Latino", q, 74));
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_vimeos_stream_urls() {
        let html = r##"<html><script>window.VIDAPI_CF_STREAM_RESPONSE = {"data":{"stream_urls":["https://cdn.example.com/master.m3u8","not-a-url"]},"ok":true};</script></html>"##;
        let urls = extract_stream_urls(html);
        assert_eq!(urls, vec!["https://cdn.example.com/master.m3u8".to_string()]);
        assert_eq!(
            first_m3u8(r##"var src = "https:\/\/cdn.example.com\/hls\/master.m3u8";"##).unwrap(),
            "https://cdn.example.com/hls/master.m3u8"
        );
    }

    #[test]
    fn scores_catalog_items() {
        let item: Value = serde_json::from_str(
            r##"{"kind":"movie","title":"Matrix recargado","tmdb_id":604,"year":2003,"slug":"matrix-recargado-2003"}"##,
        )
        .unwrap();
        assert_eq!(score_catalog_item(&item, Some(604), &["matrix".to_string()], Some(2003), "movie"), 1030);
        assert_eq!(score_catalog_item(&item, Some(999), &["otra".to_string()], Some(2003), "movie"), -1);
        assert_eq!(score_catalog_item(&item, Some(604), &["matrix".to_string()], Some(2003), "serie"), -1);
    }
}
