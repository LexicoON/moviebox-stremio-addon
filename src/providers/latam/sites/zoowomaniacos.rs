//! Zoowomaniacos (zoowomaniacos.org) scraper.
//! Ported from KennethJYS/Nuvio-Providers-Latino `providers/zoowomaniacos.js`.
//! Live-checked 2026-12-28: old base `proyectox.yoyatengoabuela.com` 301-redirects to
//! `zoowomaniacos.org`; listing/search method is `ObtenerListaTotalAlternativo` (limit must be > 0);
//! `testplayer.php?id=<a1>` returns ok.ru / archive.org iframes.
//!
//! search   POST /alternativo3/server.php  metodo=ObtenerListaTotalAlternativo&limit=10&limitant=0
//!          &options[o5]=base64(percent_encode(query)) -> [{a1,a2,a4,...}]
//! embeds   GET /testplayer.php?id=<a1> -> src="https://ok.ru/videoembed/..." | archive.org mp4
//! Movie-only in the source provider.

use super::super::embeds::{resolve_embed, DirectLink};
use super::super::http::{fetch as http_get, norm_title, Fetched, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use base64::Engine;
use regex::Regex;
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://zoowomaniacos.org";

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn b64_query(q: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(enc(q).as_bytes())
}

fn normalize(s: &str) -> String {
    norm_title(s)
}

fn tokenize(s: &str) -> Vec<String> {
    normalize(s)
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

fn build_queries(titles: &[String], year: Option<u16>) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    for t in titles {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(y) = year {
            raw.push(format!("{t} {y}"));
        }
        raw.push(t.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for q in raw {
        let k = normalize(&q);
        if k.is_empty() || !seen.insert(k) {
            continue;
        }
        out.push(q);
    }
    out
}

fn score_result(result_title: &str, result_year: u16, target: &str, target_year: Option<u16>) -> i32 {
    let result_title = normalize(result_title);
    let target_title = normalize(target);
    if result_title.is_empty() || target_title.is_empty() {
        return -9999;
    }
    let target_tokens = tokenize(&target_title);
    let result_tokens = tokenize(&result_title);
    let mut score: i32 = 0;
    let short_title = target_title.chars().count() <= 3;
    if result_title == target_title {
        score += 500;
    }
    let common = target_tokens.iter().filter(|t| result_tokens.contains(t)).count();
    score += common as i32 * 40;
    let is_single = target_tokens.len() == 1;
    if is_single {
        if result_tokens.contains(&target_tokens[0]) {
            score += 150;
        } else {
            score -= 300;
        }
        if result_tokens.len() > 2 {
            score -= 200;
        }
    }
    if !target_tokens.is_empty() && target_tokens.iter().all(|t| result_tokens.contains(t)) {
        let ratio = target_tokens.len() as f64 / result_tokens.len().max(1) as f64;
        if is_single {
            score += 150;
        } else if ratio >= 0.6 {
            score += 550;
        } else if ratio >= 0.4 {
            score += 300;
        } else {
            score += 100;
        }
    }
    if !short_title {
        let ratio = target_tokens.len() as f64 / result_tokens.len().max(1) as f64;
        if result_title.contains(&target_title) && ratio >= 0.4 {
            score += 120;
        }
        if target_title.contains(&result_title) {
            score += 60;
        }
    }
    if short_title && result_title != target_title {
        score -= 250;
    }
    if let Some(ty) = target_year {
        let diff = (ty as i32 - result_year as i32).abs();
        if diff == 0 {
            score += 150;
        } else if diff == 1 {
            score += 75;
        } else if diff == 2 {
            score += 25;
        } else if diff <= 5 {
            score -= diff * 15;
        } else {
            score -= diff * 60;
        }
    }
    score
}

fn best_result(results: &[Value], titles: &[String], year: Option<u16>) -> Option<(usize, i32)> {
    let mut best: Option<(usize, i32)> = None;
    for (i, r) in results.iter().enumerate() {
        let title = r.get("a2").and_then(|v| v.as_str()).unwrap_or("");
        let ryear = r
            .get("a4")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let mut s = -9999;
        for t in titles {
            s = s.max(score_result(title, ryear, t, year));
        }
        if best.map(|(_, bs)| s > bs).unwrap_or(true) {
            best = Some((i, s));
        }
    }
    best
}

async fn post_form(client: &reqwest::Client, url: &str, body: &str, referer: &str) -> Option<Fetched> {
    let resp = client
        .post(url)
        .timeout(Duration::from_millis(6000))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "application/json, text/javascript, */*; q=0.01")
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Origin", BASE)
        .header("Referer", referer)
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some(Fetched { status, text, url: url.to_string() })
}

async fn search_movie(client: &reqwest::Client, query: &str) -> Vec<Value> {
    let body = format!(
        "metodo=ObtenerListaTotalAlternativo&limit=10&limitant=0&order=&options%5Bo5%5D={}",
        b64_query(query)
    );
    let Some(res) = post_form(
        client,
        &format!("{BASE}/alternativo3/server.php"),
        &body,
        &format!("{BASE}/home/"),
    )
    .await
    else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    match serde_json::from_str::<Value>(res.text.trim()) {
        Ok(Value::Array(arr)) => arr,
        _ => Vec::new(),
    }
}

/// Parses testplayer HTML -> (ok.ru embed urls, archive.org direct urls)
fn parse_player(html: &str) -> (Vec<String>, Vec<String>) {
    let re = Regex::new(r##"src=["'](https?://[^"']+)["']"##).unwrap();
    let mut seen = std::collections::HashSet::new();
    let mut okru = Vec::new();
    let mut archive = Vec::new();
    for c in re.captures_iter(html) {
        let url = c[1].to_string();
        if !seen.insert(url.clone()) {
            continue;
        }
        if url.contains("ok.ru/videoembed/") {
            okru.push(url);
        } else if url.contains("archive.org")
            && (url.ends_with(".mp4") || url.ends_with(".mkv") || url.ends_with(".avi"))
        {
            archive.push(url);
        }
    }
    (okru, archive)
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    _season: Option<u32>,
    _episode: Option<u32>,
) -> Vec<ResolvedStream> {
    if meta.is_series() {
        return Vec::new();
    }
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let queries = build_queries(&titles, meta.year);
    if queries.is_empty() {
        return Vec::new();
    }

    let mut selected: Option<String> = None;
    let mut best_score = i32::MIN;
    for q in &queries {
        let results = search_movie(client, q).await;
        if results.is_empty() {
            continue;
        }
        let Some((idx, score)) = best_result(&results, &titles, meta.year) else {
            continue;
        };
        if score < 550 {
            continue;
        }
        let id = results[idx].get("a1").map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        let Some(id) = id.filter(|s| !s.is_empty()) else { continue };
        if score >= 600 {
            selected = Some(id);
            best_score = score;
            break;
        }
        if score > best_score {
            best_score = score;
            selected = Some(id);
        }
    }
    let Some(id) = selected else { return Vec::new() };

    let Some(tp) = http_get(
        client,
        &format!("{BASE}/testplayer.php?id={}", enc(&id)),
        Some(&format!("{BASE}/")),
        6000,
    )
    .await
    else {
        return Vec::new();
    };
    if tp.status != 200 {
        return Vec::new();
    }
    let (okru, archive) = parse_player(&tp.text);
    let mut out = Vec::new();
    for url in okru.into_iter().take(4) {
        if out.len() >= 6 {
            break;
        }
        if let Some(direct) = resolve_embed(&client, &url, Some(&format!("{BASE}/"))).await {
            out.push(resolved_from_direct("Zoowomaniacos", direct, "Latino", None, 72));
        }
    }
    for url in archive.into_iter().take(2) {
        if out.len() >= 6 {
            break;
        }
        let direct = DirectLink {
            is_hls: false,
            url,
            referer: Some(format!("{BASE}/")),
            user_agent: None,
            cookie: None, extra_headers: vec![], };
        out.push(resolved_from_direct("Zoowomaniacos", direct, "Latino", Some(480), 72));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_and_parses_player() {
        assert_eq!(b64_query("matrix"), "bWF0cml4");
        let qs = build_queries(&["Nobi".to_string()], Some(2014));
        assert_eq!(qs, vec!["Nobi 2014".to_string(), "Nobi".to_string()]);

        let html = r##"<div><iframe src="https://ok.ru/videoembed/123"></iframe>
        <iframe src="https://archive.org/download/x/movie.mp4"></iframe>
        <img src="https://example.com/a.png"></div>"##;
        let (okru, archive) = parse_player(html);
        assert_eq!(okru, vec!["https://ok.ru/videoembed/123".to_string()]);
        assert_eq!(archive, vec!["https://archive.org/download/x/movie.mp4".to_string()]);
    }

    #[test]
    fn scores_results() {
        let results: Vec<Value> = serde_json::from_str(
            r##"[{"a1":"1","a2":"Otra pelicula","a4":"2010"},{"a1":"2","a2":"Nobi","a4":"2014"}]"##,
        )
        .unwrap();
        let (idx, score) = best_result(&results, &["Nobi".to_string()], Some(2014)).unwrap();
        assert_eq!(idx, 1);
        assert!(score >= 550, "score was {score}");
    }
}
