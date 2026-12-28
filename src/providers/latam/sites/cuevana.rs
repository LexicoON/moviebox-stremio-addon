//! Cuevana (wv3.cuevana3.eu) scraper.
//! Ported from latinuvio-V2 `providers/cuevana.js` (live-checked 2026-12-28: Next.js pages, __NEXT_DATA__).
//!
//! search   GET /search?q=<q>     -> __NEXT_DATA__ props.pageProps.movies[] {TMDbId, titles.name, url.slug}
//! movie    GET /ver-pelicula/<slug-last-segment>
//!          -> __NEXT_DATA__ props.pageProps.thisMovie.videos.{latino,spanish,english}
//!          -> each item.result is /player.php?h=... page containing the real embed (voe/streamwish/...)
//! Movie-only in the source provider (returns empty for series).

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, quality_from_str, slugify, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;

const HOST: &str = "https://wv3.cuevana3.eu";

fn next_data(html: &str) -> Option<Value> {
    let re = Regex::new(r##"(?is)<script id="__NEXT_DATA__"[^>]*>([\s\S]*?)</script>"##).ok()?;
    let caps = re.captures(html)?;
    serde_json::from_str(&caps[1]).ok()
}

struct MovieHit {
    tmdb: String,
    name: String,
    slug: String,
}

fn search_hits(data: &Value) -> Vec<MovieHit> {
    let Some(arr) = data.pointer("/props/pageProps/movies").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|m| {
            let tmdb = match m.get("TMDbId") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            let name = m
                .pointer("/titles/name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let slug = m
                .pointer("/url/slug")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if slug.is_empty() && name.is_empty() {
                None
            } else {
                Some(MovieHit { tmdb, name, slug })
            }
        })
        .collect()
}

fn tokens(s: &str) -> Vec<String> {
    slugify(s)
        .split('-')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

/// Quick Spanish-title lookup: returns `(spanish_name, tmdb_id)` from Cuevana's search top hit.
/// Cinemeta hands us English titles, but most LATAM sites index the Spanish title.
pub async fn lookup_spanish_title(
    client: &reqwest::Client,
    query: &str,
) -> Option<(String, Option<u64>)> {
    let url = format!("{HOST}/search?q={}", urlencode(query));
    let res = http_get(client, &url, Some(&format!("{HOST}/")), 2500).await?;
    if res.status != 200 {
        return None;
    }
    let data = next_data(&res.text)?;
    let hits = search_hits(&data);
    let first = hits.first()?;
    if first.name.trim().is_empty() {
        return None;
    }
    let tmdb = first.tmdb.parse::<u64>().ok();
    Some((first.name.clone(), tmdb))
}

fn title_score(candidate: &str, query: &str) -> u32 {
    let c = tokens(candidate);
    let q = tokens(query);
    if c.is_empty() || q.is_empty() {
        return 0;
    }
    if c == q {
        return 100;
    }
    let common = c.iter().filter(|t| q.contains(t)).count();
    let cover_q = common as f64 / q.len() as f64;
    let cover_c = common as f64 / c.len() as f64;
    if cover_q >= 0.75 && cover_c >= 0.5 {
        return (70.0 + 30.0 * cover_q).round() as u32;
    }
    if cover_q >= 0.6 && cover_c >= 0.8 {
        return (60.0 + 30.0 * cover_q).round() as u32;
    }
    if cover_q >= 0.9 && c.len() as i64 - common as i64 <= 3 {
        return (70.0 + 20.0 * cover_q).round() as u32;
    }
    0
}

fn pick_movie(hits: &[MovieHit], tmdb: Option<u64>, title: &str) -> Option<usize> {
    if let Some(id) = tmdb {
        let wanted = id.to_string();
        if let Some(i) = hits.iter().position(|h| h.tmdb == wanted) {
            return Some(i);
        }
    }
    let mut best: Option<usize> = None;
    let mut best_score = 0u32;
    for (i, h) in hits.iter().enumerate() {
        let sc = title_score(&h.name, title);
        if sc > best_score {
            best_score = sc;
            best = Some(i);
        }
    }
    if best_score >= 60 {
        best
    } else {
        None
    }
}

/// Returns (lang_key, player_page_url) pairs in a stable priority order (latino first).
fn videos_from_detail(data: &Value) -> Vec<(String, String)> {
    let Some(obj) = data
        .pointer("/props/pageProps/thisMovie/videos")
        .and_then(|v| v.as_object())
    else {
        return Vec::new();
    };
    let mut keys: Vec<String> = obj.keys().cloned().collect();
    keys.sort_by_key(|k| match k.to_ascii_lowercase().as_str() {
        "latino" => 0,
        "spanish" => 1,
        "english" => 2,
        "japanese" => 3,
        _ => 4,
    });
    let mut out = Vec::new();
    for key in keys {
        if let Some(list) = obj.get(&key).and_then(|v| v.as_array()) {
            for item in list.iter().take(3) {
                if let Some(u) = item.get("result").and_then(|v| v.as_str()) {
                    if !u.is_empty() {
                        out.push((key.clone(), u.to_string()));
                    }
                }
            }
        }
    }
    out
}

fn lang_label(key: &str) -> &'static str {
    match key.to_ascii_lowercase().as_str() {
        "latino" => "Latino",
        "spanish" => "Spanish",
        "english" => "English",
        "japanese" => "Original",
        _ => "Latino",
    }
}

fn embed_from_player_html(html: &str) -> Option<String> {
    let host_re = Regex::new(
        r##"(?i)(voe\.sx|voe\.|streamwish|strwish|hlswish|awish|embedwish|vidhide|minochinos|dintezuvio|filemoon|ok\.ru|streamtape|dood|uqload|vimeos|mixdrop)"##,
    )
    .ok()?;
    let url_re = Regex::new(r##"https?://[^\s"'<>]+"##).ok()?;
    for m in url_re.find_iter(html) {
        let u = m.as_str();
        if host_re.is_match(u) {
            return Some(unescape_html(u));
        }
    }
    None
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

    let mut hits: Vec<MovieHit> = Vec::new();
    let mut used_title: Option<String> = None;
    for t in &titles {
        let url = format!("{HOST}/search?q={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let Some(data) = next_data(&res.text) else { continue };
        let found = search_hits(&data);
        if pick_movie(&found, meta.tmdb_id, t).is_some() {
            hits = found;
            used_title = Some(t.clone());
            break;
        }
        if hits.is_empty() && !found.is_empty() {
            hits = found;
            used_title = Some(t.clone());
        }
    }
    let Some(title_for_pick) = used_title else { return Vec::new() };
    let Some(idx) = pick_movie(&hits, meta.tmdb_id, &title_for_pick) else {
        return Vec::new();
    };
    let name = hits[idx].slug.rsplit('/').next().unwrap_or("").to_string();
    if name.is_empty() {
        return Vec::new();
    }
    let detail_url = format!("{HOST}/ver-pelicula/{name}");
    let Some(detail) = http_get(&client, &detail_url, Some(&format!("{HOST}/")), 6000).await else {
        return Vec::new();
    };
    if detail.status != 200 {
        return Vec::new();
    }
    let Some(data) = next_data(&detail.text) else { return Vec::new() };

    let mut jobs = Vec::new();
    for (lang_key, player_url) in videos_from_detail(&data).into_iter().take(6) {
        let client = client.clone();
        let detail_url = detail_url.clone();
        jobs.push(async move {
            let player = http_get(&client, &player_url, Some(&format!("{HOST}/")), 5000).await?;
            if player.status != 200 {
                return None;
            }
            let embed = embed_from_player_html(&player.text)?;
            let direct = resolve_embed(&client, &embed, Some(&detail_url)).await?;
            let label = lang_label(&lang_key);
            let q = quality_from_str(&direct.url);
            Some(resolved_from_direct("Cuevana", direct, label, q, 80))
        });
    }
    futures_util::future::join_all(jobs)
        .await
        .into_iter()
        .flatten()
        .collect()
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_next_data_search_and_detail() {
        let html = r##"<html><body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"movies":[{"TMDbId":"603","titles":{"name":"Matrix"},"url":{"slug":"movies/603/matrix"}},{"TMDbId":"624860","titles":{"name":"Matrix resurrecciones"},"url":{"slug":"movies/624860/matrix-resurrecciones"}}]}}}</script></body></html>"##;
        let data = next_data(html).unwrap();
        let hits = search_hits(&data);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].tmdb, "603");
        assert_eq!(pick_movie(&hits, Some(603), "Matrix"), Some(0));
        assert_eq!(pick_movie(&hits, None, "Matrix resurrecciones"), Some(1));

        let detail = r##"{"props":{"pageProps":{"thisMovie":{"videos":{"latino":[{"result":"https://player.cuevana3.eu/player.php?h=abc"}],"spanish":[{"result":"https://player.cuevana3.eu/player.php?h=def"}],"english":[]}}}}}"##;
        let d: Value = serde_json::from_str(detail).unwrap();
        let vids = videos_from_detail(&d);
        assert_eq!(vids.len(), 2);
        assert_eq!(vids[0].0, "latino");
        assert_eq!(lang_label("latino"), "Latino");
        assert_eq!(lang_label("spanish"), "Spanish");
    }

    #[test]
    fn extracts_embed_from_player_page() {
        let html = r##"<html><body><iframe src="https://hlswish.com/e/xxxx"></iframe><script src="https://cdn.example.com/a.js"></script></body></html>"##;
        let embed = embed_from_player_html(html).unwrap();
        assert!(embed.contains("hlswish.com"));
    }

    #[test]
    fn title_scoring() {
        assert_eq!(title_score("Matrix", "Matrix"), 100);
        assert!(title_score("Matrix resurrecciones", "Matrix") >= 60);
        assert_eq!(title_score("Otra cosa", "Matrix"), 0);
    }
}
