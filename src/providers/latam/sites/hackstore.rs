//! HackStore (hackstore.mx) scraper.
//! Ported from latinuvio-V2 `providers/hackstore2.js` (verified live 2026-12-27).
//!
//! JSON API (all GET):
//!   GET /wp-api/v1/search?postType=any&q=<q>&postsPerPage=10
//!       -> data.posts[{_id,title,type:"movies"|"tvshows",release_date,...}]
//!   GET /wp-api/v1/single/episodes/list?_id=<series>&season=<n>&page=1&postsPerPage=30
//!       -> data.posts[{_id,season_number,episode_number}] + data.seasons[]
//!   GET /wp-api/v1/player?postId=<id>&demo=0
//!       -> data.embeds[{url,server,lang,quality}]
//! Placeholder embeds point to `https://hackstore.mx/wait/` and are filtered out.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch_json, quality_from_str, slugify};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://hackstore.mx";
const API: &str = "https://hackstore.mx/wp-api/v1";

#[derive(Debug, Clone)]
struct Post {
    id: String,
    title: String,
    kind: String,
    release_date: String,
}

#[derive(Debug, Clone)]
struct PlayerEmbed {
    url: String,
    lang: String,
    quality: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn jstr(v: &serde_json::Value, key: &str) -> String {
    match v.get(key) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn jnum(v: Option<&serde_json::Value>) -> Option<u32> {
    match v? {
        serde_json::Value::Number(n) => n.as_u64().map(|x| x as u32),
        serde_json::Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn normalize_title(value: &str) -> String {
    let Ok(re) = Regex::new(r"\([^)]*\)|\[[^\]]*\]") else {
        return String::new();
    };
    let stripped = re.replace_all(value, " ");
    // slugify lowercases, strips accents and collapses punctuation to '-'
    slugify(&stripped).replace('-', " ").trim().to_string()
}

fn parse_search(json: &serde_json::Value) -> Vec<Post> {
    if json.get("error").and_then(|v| v.as_bool()) == Some(true) {
        return Vec::new();
    }
    let Some(posts) = json
        .get("data")
        .and_then(|d| d.get("posts"))
        .and_then(|p| p.as_array())
    else {
        return Vec::new();
    };
    posts
        .iter()
        .filter_map(|p| {
            let id = jstr(p, "_id");
            if id.is_empty() {
                return None;
            }
            Some(Post {
                id,
                title: jstr(p, "title"),
                kind: jstr(p, "type"),
                release_date: jstr(p, "release_date"),
            })
        })
        .collect()
}

fn post_year(post: &Post) -> i64 {
    if let Ok(re) = Regex::new(r"(\d{4})") {
        if let Some(c) = re.captures(&post.release_date) {
            if let Some(y) = c.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) {
                return y;
            }
        }
    }
    if let Ok(re) = Regex::new(r"\((\d{4})\)") {
        if let Some(c) = re.captures(&post.title) {
            if let Some(y) = c.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) {
                return y;
            }
        }
    }
    0
}

fn score_post(post: &Post, titles_norm: &[String], wanted_type: &str, wanted_year: i64) -> i32 {
    let kind = post.kind.as_str();
    let is_episode = kind == "episodes";
    if !is_episode && !kind.is_empty() && kind != wanted_type {
        return -1;
    }
    if is_episode && wanted_type != "tvshows" {
        return -1;
    }
    let mut score: i32 = 0;
    if kind == wanted_type {
        score += 60;
    }
    let title = normalize_title(&post.title);
    if title.is_empty() {
        return -1;
    }
    let exact = titles_norm.iter().any(|t| *t == title);
    let loose = titles_norm
        .iter()
        .any(|t| t.len() >= 3 && (title.contains(t.as_str()) || t.contains(title.as_str())));
    if exact {
        score += 60;
    } else if loose {
        score += 20;
    } else {
        return -1;
    }
    let year = post_year(post);
    if year > 0 && wanted_year > 0 {
        let delta = (year - wanted_year).abs();
        if delta == 0 {
            score += 30;
        } else if delta <= 1 {
            score += 10;
        } else if delta > 2 {
            score -= 25;
        }
    }
    score
}

fn is_usable_embed(url: &str) -> bool {
    let l = url.to_lowercase();
    if !l.starts_with("http") {
        return false;
    }
    if l.contains("hackstore.mx/wait") {
        return false;
    }
    if l.contains("/wait/") || l.ends_with("/wait") {
        return false;
    }
    true
}

fn parse_player(json: &serde_json::Value) -> Vec<PlayerEmbed> {
    let Some(embeds) = json
        .get("data")
        .and_then(|d| d.get("embeds"))
        .and_then(|e| e.as_array())
    else {
        return Vec::new();
    };
    embeds
        .iter()
        .filter_map(|e| {
            let url = jstr(e, "url");
            if !is_usable_embed(&url) {
                return None;
            }
            let lang = jstr(e, "lang");
            let quality = jstr(e, "quality");
            Some(PlayerEmbed {
                url,
                lang: if lang.is_empty() { "Latino".to_string() } else { lang },
                quality,
            })
        })
        .collect()
}

fn normalize_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("sub") {
        "Spanish sub".to_string()
    } else if l.contains("castellano")
        || l.contains("español")
        || l.contains("espanol")
        || l.contains("spanish")
    {
        "Spanish".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else {
        "Latino".to_string()
    }
}

fn quality_hint(quality: &str, url: &str) -> Option<u32> {
    if let Some(h) = quality_from_str(&format!("{quality} {url}")) {
        return Some(h);
    }
    let l = quality.to_lowercase();
    if l.contains("full hd") || l.contains("fullhd") || l.contains("fhd") {
        return Some(1080);
    }
    None
}

async fn search_posts(client: &reqwest::Client, query: &str) -> Vec<Post> {
    let url = format!(
        "{API}/search?postType=any&q={}&postsPerPage=10",
        urlencode(query)
    );
    let headers = [
        ("Referer", "https://hackstore.mx/"),
        ("Accept", "application/json, text/plain, */*"),
    ];
    match fetch_json(&client, &url, &headers, 5000).await {
        Some(json) => parse_search(&json),
        None => Vec::new(),
    }
}

async fn episode_list(
    client: &reqwest::Client,
    series_id: &str,
    season: Option<u32>,
) -> serde_json::Value {
    let mut url = format!(
        "{API}/single/episodes/list?_id={}&page=1&postsPerPage=30",
        urlencode(series_id)
    );
    if let Some(s) = season {
        url.push_str(&format!("&season={s}"));
    }
    let headers = [
        ("Referer", "https://hackstore.mx/"),
        ("Accept", "application/json, text/plain, */*"),
    ];
    fetch_json(&client, &url, &headers, 5000)
        .await
        .unwrap_or(serde_json::Value::Null)
}

fn match_episode(json: &serde_json::Value, season: u32, episode: u32) -> Option<String> {
    let posts = json
        .get("data")
        .and_then(|d| d.get("posts"))
        .and_then(|p| p.as_array())?;
    for p in posts {
        let s = jnum(p.get("season_number"));
        let e = jnum(p.get("episode_number"));
        if s == Some(season) && e == Some(episode) {
            let id = jstr(p, "_id");
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

async fn find_episode_id(
    client: &reqwest::Client,
    series_id: &str,
    season: u32,
    episode: u32,
) -> Option<String> {
    let primary = episode_list(client, series_id, Some(season)).await;
    if let Some(id) = match_episode(&primary, season, episode) {
        return Some(id);
    }
    // Season numbering may differ; fall back to the unpaginated series list.
    let all = episode_list(client, series_id, None).await;
    match_episode(&all, season, episode)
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
    let titles_norm: Vec<String> = titles
        .iter()
        .map(|t| normalize_title(t))
        .filter(|t| !t.is_empty())
        .collect();
    let wanted_type = if meta.is_series() { "tvshows" } else { "movies" };
    let wanted_year = meta.year.unwrap_or(0) as i64;

    let mut queries: Vec<String> = Vec::new();
    for t in &titles {
        let full = t.trim().to_string();
        if full.chars().count() >= 3 && !queries.contains(&full) {
            queries.push(full.clone());
        }
        let short = full
            .split_whitespace()
            .filter(|w| w.chars().count() > 1)
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        if short.chars().count() >= 3 && short != full && !queries.contains(&short) {
            queries.push(short);
        }
    }
    queries.truncate(5);

    if queries.is_empty() {
        return Vec::new();
    }

    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(Post, i32)> = Vec::new();
    for query in queries.iter().take(5) {
        let posts = search_posts(client, query).await;
        for post in posts {
            let key = format!("{}|{}", post.kind, post.id);
            if !seen.insert(key) {
                continue;
            }
            let score = score_post(&post, &titles_norm, wanted_type, wanted_year);
            if score > 0 {
                scored.push((post, score));
            }
        }
        if scored.iter().any(|(_, s)| *s >= 120) {
            break;
        }
    }
    scored.sort_by(|a, b| b.1.cmp(&a.1));
    let candidates: Vec<Post> = scored.into_iter().map(|(p, _)| p).collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for post in candidates.iter().take(3) {
        let target_id = if meta.is_series() {
            let s = season.unwrap_or(1);
            let e = episode.unwrap_or(1);
            match find_episode_id(client, &post.id, s, e).await {
                Some(id) => id,
                None => continue,
            }
        } else {
            post.id.clone()
        };
        let player_url = format!(
            "{API}/player?postId={}&demo=0",
            urlencode(&target_id)
        );
        let headers = [
            ("Referer", "https://hackstore.mx/"),
            ("Accept", "application/json, text/plain, */*"),
        ];
        let Some(json) = fetch_json(&client, &player_url, &headers, 5000).await else {
            continue;
        };
        let embeds = parse_player(&json);
        for embed in embeds.into_iter().take(6) {
            let label = normalize_label(&embed.lang);
            if let Some(direct) = resolve_embed(&client, &embed.url, Some(&format!("{HOST}/"))).await {
                let q = quality_hint(&embed.quality, &embed.url);
                out.push(resolved_from_direct("HackStore", direct, &label, q, 80));
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_search_results() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"error":false,"data":{"posts":[
              {"_id":145979,"title":"Rápidos y Furiosos: Hobbs y Shaw (2019)","type":"movies","release_date":"2019-07-31"},
              {"_id":900,"title":"Rápidos y Furiosos 9","type":"tvshows","release_date":"2021-01-01"}
            ]}}"#,
        )
        .unwrap();
        let posts = parse_search(&json);
        assert_eq!(posts.len(), 2);
        let titles = vec![normalize_title("Rápidos y Furiosos 9")];
        assert!(score_post(&posts[0], &titles, "movies", 2019) < 0);
        assert!(score_post(&posts[1], &titles, "movies", 2021) < 0);
        assert!(score_post(&posts[1], &titles, "tvshows", 2021) > 60);
    }

    #[test]
    fn parses_player_and_filters_wait() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"error":false,"data":{"embeds":[
              {"url":"https://vimeos.net/embed-abc.html","lang":"Latino","quality":"Full HD"},
              {"url":"https://hackstore.mx/wait/","lang":"Latino","quality":"HD"}
            ]}}"#,
        )
        .unwrap();
        let embeds = parse_player(&json);
        assert_eq!(embeds.len(), 1);
        assert!(embeds[0].url.contains("vimeos.net"));
        assert_eq!(normalize_label("Castellano"), "Spanish");
        assert_eq!(normalize_label("Subtitulado"), "Spanish sub");
        assert_eq!(quality_hint("Full HD", &embeds[0].url), Some(1080));
    }
}
