//! LaMovie scraper — JSON API (`/wp-api/v1/...`).
//! Ported from latinuvio-V2 `providers/lamovie.js` (API verified live 2026-12-27 on lamovie.org;
//! lamovie.cc is a parked React shell, so it is kept only as a secondary host).
//!
//! search   GET /wp-api/v1/search?q=<q>&postType=<movies|tvshows>
//! tv       GET /wp-api/v1/single/episodes/list?_id=<seriesId>&season=<S>&page=1&postsPerPage=50
//! players  GET /wp-api/v1/player?postId=<id>&demo=0 -> data.embeds[] {url, lang, language, server, quality}
//!
//! The JS provider's search never sends postType (the API then only returns movies); here the post type
//! is always sent so series lookups resolve.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch_with_headers, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;

const HOSTS: &[&str] = &["https://lamovie.org", "https://lamovie.cc"];
const API: &str = "/wp-api/v1";

struct Post {
    id: String,
    titles: Vec<String>,
    kind: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn tokens(s: &str) -> Vec<String> {
    norm_title(s).split_whitespace().map(|t| t.to_string()).collect()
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
    let common = c.iter().filter(|t| q.contains(t)).count() as f64;
    let cover_q = common / q.len() as f64;
    let cover_c = common / c.len() as f64;
    if cover_q >= 0.75 && cover_c >= 0.5 {
        (70.0 + 30.0 * cover_q).round() as u32
    } else if cover_q >= 0.6 && cover_c >= 0.8 {
        (60.0 + 30.0 * cover_q).round() as u32
    } else if cover_q >= 0.9 && (c.len() as i64 - common as i64) <= 3 {
        (70.0 + 20.0 * cover_q).round() as u32
    } else {
        0
    }
}

fn json_id(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_posts(data: &serde_json::Value) -> Vec<Post> {
    let mut out = Vec::new();
    let Some(posts) = data.get("data").and_then(|d| d.get("posts")).and_then(|p| p.as_array()) else { return out };
    for p in posts {
        let id = p.get("_id").map(json_id).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let mut titles = Vec::new();
        for key in ["title", "original_title"] {
            if let Some(t) = p.get(key).and_then(|v| v.as_str()) {
                if !t.is_empty() && !titles.iter().any(|x| x == t) {
                    titles.push(t.to_string());
                }
            }
        }
        // The API often returns "Title (2026)"; keep the base title as well.
        if let Some(first) = titles.first().cloned() {
            if let Some(idx) = first.rfind(" (") {
                let base = first[..idx].trim().to_string();
                if !base.is_empty() && !titles.iter().any(|x| x == &base) {
                    titles.push(base);
                }
            }
        }
        let kind = p.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string();
        out.push(Post { id, titles, kind });
    }
    out
}

fn kind_matches(kind: &str, is_tv: bool) -> bool {
    let k = kind.to_lowercase();
    if k.is_empty() {
        return true;
    }
    if is_tv {
        k == "tvshows" || k == "series" || k == "animes" || k == "anime"
    } else {
        k == "movies" || k == "movie"
    }
}

fn pick_best(posts: &[Post], titles: &[String], is_tv: bool) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for p in posts {
        if !kind_matches(&p.kind, is_tv) {
            continue;
        }
        let mut sc = 0;
        for pt in &p.titles {
            for t in titles {
                sc = sc.max(title_score(pt, t));
            }
        }
        if best.as_ref().map(|(s, _)| sc > *s).unwrap_or(true) {
            best = Some((sc, p.id.clone()));
        }
    }
    best.filter(|(s, _)| *s >= 60).map(|(_, id)| id)
}

fn lang_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") || l.contains("lat") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("español") || l.contains("espanol") || l.contains("spanish") {
        "Spanish".to_string()
    } else if l.contains("sub") {
        "Spanish sub".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else {
        "Latino".to_string()
    }
}

fn parse_embeds(data: &serde_json::Value) -> Vec<(String, String, Option<u32>)> {
    let mut out = Vec::new();
    let Some(embeds) = data.get("data").and_then(|d| d.get("embeds")).and_then(|e| e.as_array()) else { return out };
    for e in embeds {
        let url = unescape_html(e.get("url").and_then(|u| u.as_str()).unwrap_or(""));
        if url.is_empty() || !url.starts_with("http") {
            continue;
        }
        let lang = e
            .get("lang")
            .and_then(|v| v.as_str())
            .or_else(|| e.get("language").and_then(|v| v.as_str()))
            .unwrap_or("Latino");
        let quality = e
            .get("quality")
            .and_then(|q| q.as_str())
            .and_then(quality_from_str)
            .or_else(|| quality_from_str(&url));
        out.push((url, lang_label(lang), quality));
    }
    out
}

async fn api(client: &reqwest::Client, host: &str, path: &str) -> Option<serde_json::Value> {
    let url = format!("{host}{API}{path}");
    let referer = format!("{host}/");
    let res = fetch_with_headers(
        client,
        &url,
        &[("Accept", "application/json"), ("Referer", referer.as_str())],
        5000,
    )
    .await?;
    if res.status != 200 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&res.text).ok()?;
    if v.get("error").and_then(|e| e.as_bool()).unwrap_or(false) {
        return None;
    }
    Some(v)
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
    let is_tv = meta.is_series();
    let post_type = if is_tv { "tvshows" } else { "movies" };

    // Find a working host + a matching post.
    let mut found: Option<(String, Vec<Post>, String)> = None;
    for host in HOSTS {
        let mut host_posts: Vec<Post> = Vec::new();
        for t in titles.iter().take(2) {
            let path = format!("/search?q={}&postType={post_type}", urlencode(t));
            let Some(data) = api(client, host, &path).await else { continue };
            let posts = parse_posts(&data);
            if !posts.is_empty() {
                host_posts.extend(posts);
            }
            if host_posts.len() >= 5 {
                break;
            }
        }
        if host_posts.is_empty() {
            continue;
        }
        if let Some(id) = pick_best(&host_posts, &titles, is_tv) {
            found = Some((host.to_string(), host_posts, id));
            break;
        }
    }
    let Some((host, _posts, mut post_id)) = found else { return Vec::new() };

    if is_tv {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let path = format!("/single/episodes/list?_id={post_id}&season={s}&page=1&postsPerPage=50");
        let Some(data) = api(client, &host, &path).await else { return Vec::new() };
        let Some(posts) = data.get("data").and_then(|d| d.get("posts")).and_then(|p| p.as_array()) else { return Vec::new() };
        let ep = posts.iter().find(|p| {
            p.get("season_number").and_then(|v| v.as_i64()) == Some(s as i64)
                && p.get("episode_number").and_then(|v| v.as_i64()) == Some(e as i64)
        });
        let Some(ep) = ep else { return Vec::new() };
        post_id = ep.get("_id").map(json_id).unwrap_or_default();
        if post_id.is_empty() {
            return Vec::new();
        }
    }

    let path = format!("/player?postId={post_id}&demo=0");
    let Some(data) = api(client, &host, &path).await else { return Vec::new() };
    let embeds = parse_embeds(&data);
    let referer = format!("{host}/");
    let tasks = embeds.into_iter().take(6).map(|(embed, label, quality)| {
        let client = client.clone();
        let referer = referer.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&referer)).await?;
            Some(resolved_from_direct("LaMovie", direct, &label, quality.or_else(|| quality_from_str(&embed)), 78))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_posts_and_kind_filter() {
        let data: serde_json::Value = serde_json::from_str(
            r##"{"error":false,"data":{"posts":[
                {"_id":37038,"title":"Breaking Bad (2008)","original_title":"Breaking Bad","slug":"breaking-bad-2008","type":"tvshows"},
                {"_id":19259,"title":"El Camino: Una película de Breaking Bad (2019)","original_title":"El Camino: A Breaking Bad Movie","type":"movies"}]}}"##,
        )
        .unwrap();
        let posts = parse_posts(&data);
        assert_eq!(posts.len(), 2);
        assert_eq!(pick_best(&posts, &["Breaking Bad".to_string()], true).unwrap(), "37038");
        assert_eq!(pick_best(&posts, &["El Camino: Una película de Breaking Bad".to_string()], false).unwrap(), "19259");
        assert!(pick_best(&posts, &["Nada que ver".to_string()], false).is_none());
        assert!(posts[0].titles.iter().any(|t| t == "Breaking Bad"));
    }

    #[test]
    fn embeds_label_and_quality() {
        let data: serde_json::Value = serde_json::from_str(
            r##"{"error":false,"data":{"embeds":[
                {"url":"https://vimeos.net/embed-ccjygcfxujhd.html","server":"Online","language":"Latino","lang":"latino","quality":"Full HD"},
                {"url":"https://videoapp.zip/e/tv/1396/1/1","server":"Online","language":"Subtitulado","lang":"subtitulado","quality":"HD"}]}}"##,
        )
        .unwrap();
        let e = parse_embeds(&data);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].1, "Latino");
        assert_eq!(e[0].2, Some(1080));
        assert_eq!(e[1].1, "Spanish sub");
        assert_eq!(lang_label("Castellano"), "Spanish");
    }
}
