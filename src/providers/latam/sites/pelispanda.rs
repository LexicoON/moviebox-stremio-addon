//! PelisPanda (pelispanda.org) scraper.
//! Ported from latinuvio-V2 `providers/pelispanda.js` (verified live 2026-12-27).
//!
//! JSON API (WordPress wpreact):
//!   GET /wp-json/wpreact/v1/search?query=<q>
//!       -> results[{slug,title,type:"pelicula"|"serie",tmdb_id}]
//!   GET /wp-json/wpreact/v1/{movie|serie}/<slug>/related
//!       -> embeds[{url,quality,lang,season?,episode?}]
//! The API expects a short query (first 3 words). Subtitled entries are skipped;
//! the remaining ones are labeled Latino (or Spanish for castellano).

use super::super::embeds::resolve_embed;
use super::super::http::{fetch_json, quality_from_str};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;

const BASE: &str = "https://pelispanda.org";

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn jnum(v: Option<&serde_json::Value>) -> Option<u32> {
    match v? {
        serde_json::Value::Number(n) => n.as_u64().map(|x| x as u32),
        serde_json::Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn tmdb_eq(v: Option<&serde_json::Value>, id: u64) -> bool {
    match v {
        Some(serde_json::Value::Number(n)) => n.as_u64() == Some(id),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().ok() == Some(id),
        _ => false,
    }
}

fn parse_search(json: &serde_json::Value, meta: &LatamMeta) -> Option<String> {
    let results = json.get("results")?.as_array()?;
    let target_type = if meta.is_series() { "serie" } else { "pelicula" };
    let matches_type = |r: &&serde_json::Value| {
        r.get("type").and_then(|v| v.as_str()) == Some(target_type)
    };
    if let Some(tmdb) = meta.tmdb_id {
        if let Some(r) = results
            .iter()
            .find(|r| matches_type(r) && tmdb_eq(r.get("tmdb_id"), tmdb))
        {
            if let Some(slug) = r.get("slug").and_then(|v| v.as_str()) {
                if !slug.is_empty() {
                    return Some(slug.to_string());
                }
            }
        }
    }
    results
        .iter()
        .find(matches_type)
        .and_then(|r| r.get("slug").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

#[derive(Debug, Clone)]
struct Player {
    url: String,
    quality: String,
    label: String,
}

fn parse_embeds(
    json: &serde_json::Value,
    is_series: bool,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<Player> {
    let Some(embeds) = json.get("embeds").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for e in embeds {
        let raw_url = e.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if !raw_url.starts_with("http") {
            continue;
        }
        if is_series {
            if let (Some(s), Some(ep)) = (season, episode) {
                if jnum(e.get("season")) != Some(s) || jnum(e.get("episode")) != Some(ep) {
                    continue;
                }
            }
        }
        let lang = e
            .get("lang")
            .and_then(|v| v.as_str())
            .unwrap_or("Latino")
            .to_lowercase();
        if lang.contains("sub") || lang.contains("vose") || lang.contains("espana") {
            continue;
        }
        let label = if lang.contains("castellano") || lang.contains("español") || lang.contains("espanol") {
            "Spanish"
        } else {
            "Latino"
        };
        if seen.insert(raw_url.to_string()) {
            out.push(Player {
                url: raw_url.to_string(),
                quality: e
                    .get("quality")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                label: label.to_string(),
            });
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
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let mut queries: Vec<String> = Vec::new();
    for t in titles.iter().take(2) {
        let short = t
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        let full = t.trim().to_string();
        if !short.is_empty() && !queries.contains(&short) {
            queries.push(short);
        }
        if !full.is_empty() && full != queries.last().cloned().unwrap_or_default() && !queries.contains(&full) {
            queries.push(full);
        }
    }
    let headers = [("Referer", "https://pelispanda.org/")];
    let mut slug: Option<String> = None;
    for q in queries.iter().take(2) {
        let url = format!(
            "{BASE}/wp-json/wpreact/v1/search?query={}",
            urlencode(q)
        );
        if let Some(json) = fetch_json(&client, &url, &headers, 5000).await {
            if let Some(found) = parse_search(&json, meta) {
                slug = Some(found);
                break;
            }
        }
    }
    let Some(slug) = slug else {
        return Vec::new();
    };
    let endpoint_type = if meta.is_series() { "serie" } else { "movie" };
    let players_url = format!("{BASE}/wp-json/wpreact/v1/{endpoint_type}/{slug}/related");
    let Some(players_json) = fetch_json(&client, &players_url, &headers, 5000).await else {
        return Vec::new();
    };
    let players = parse_embeds(&players_json, meta.is_series(), season, episode);
    let mut out = Vec::new();
    for player in players.into_iter().take(6) {
        if let Some(direct) = resolve_embed(&client, &player.url, Some(&format!("{BASE}/"))).await {
            let q = quality_from_str(&player.quality).or_else(|| quality_from_str(&player.url));
            out.push(resolved_from_direct(
                "PelisPanda",
                direct,
                &player.label,
                q,
                76,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_by_tmdb_and_type() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"results":[
              {"slug":"tom-y-jerry-rapidos-y-furiosos","title":"Tom y Jerry","type":"pelicula","tmdb_id":"42246"},
              {"slug":"interestelar","title":"Interestelar","type":"pelicula","tmdb_id":"157336"}
            ]}"#,
        )
        .unwrap();
        let mut meta = LatamMeta {
            title: "Interestelar".into(),
            alt_titles: vec![],
            year: Some(2014),
            media_type: "movie".into(),
            imdb_id: "tt0816692".into(),
            tmdb_id: Some(157336),
        };
        assert_eq!(parse_search(&json, &meta).as_deref(), Some("interestelar"));
        meta.tmdb_id = None;
        assert_eq!(
            parse_search(&json, &meta).as_deref(),
            Some("tom-y-jerry-rapidos-y-furiosos")
        );
    }

    #[test]
    fn filters_embeds_by_episode_and_subtitles() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"embeds":[
              {"url":"https://vimeos.net/embed-a.html","quality":"Full HD","lang":"Latino","season":1,"episode":2},
              {"url":"https://vimeos.net/embed-b.html","quality":"Full HD","lang":"Latino","season":1,"episode":3},
              {"url":"https://voe.sx/e/sub","quality":"HD","lang":"Subtitulado","season":1,"episode":2}
            ]}"#,
        )
        .unwrap();
        let embeds = parse_embeds(&json, true, Some(1), Some(2));
        assert_eq!(embeds.len(), 1);
        assert_eq!(embeds[0].url, "https://vimeos.net/embed-a.html");
        assert_eq!(embeds[0].label, "Latino");
        let all = parse_embeds(&json, false, None, None);
        assert_eq!(all.len(), 2);
    }
}
