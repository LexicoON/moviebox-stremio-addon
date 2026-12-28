//! AllpeliculasSE (allpeliculas.la) scraper — JSON API (`/wp-api/v1/...`).
//! Ported from latinuvio-V2 `providers/allpeliculasse.js` (API verified live 2026-12-27).
//!
//! search   GET /wp-api/v1/search?filter=[]&q=<q>&orderBy=latest&order=desc&postType=<movies|tvshows>&...
//! tv       GET /wp-api/v1/single/episodes/list?_id=<seriesId>&season=<S>&postsPerPage=100&page=1
//! players  GET /wp-api/v1/player?postId=<id>&demo=0   -> data.embeds[] {url, server, lang, language, quality}
//!
//! The JS provider probes the origin first (Cloudflare 522 guard); here any non-200 simply yields no streams.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch_with_headers, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;

const HOST: &str = "https://allpeliculas.la";

struct Post {
    id: String,
    title: String,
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
        let title = p.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let kind = p.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string();
        if !id.is_empty() {
            out.push(Post { id, title, kind });
        }
    }
    out
}

fn pick_best(posts: &[Post], titles: &[String], kind: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for p in posts {
        if !p.kind.is_empty() && p.kind != kind {
            continue;
        }
        let mut sc = 0;
        for t in titles {
            sc = sc.max(title_score(&p.title, t));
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

/// Extracts (url, label, quality) tuples from the player API payload, dropping torrents.
fn parse_embeds(data: &serde_json::Value) -> Vec<(String, String, Option<u32>)> {
    let mut out = Vec::new();
    let Some(embeds) = data.get("data").and_then(|d| d.get("embeds")).and_then(|e| e.as_array()) else { return out };
    for e in embeds {
        let url = unescape_html(e.get("url").and_then(|u| u.as_str()).unwrap_or(""));
        let server = e.get("server").and_then(|s| s.as_str()).unwrap_or("");
        if url.is_empty() || !url.starts_with("http") {
            continue;
        }
        let lower = url.to_lowercase();
        if server.eq_ignore_ascii_case("torrent") || lower.starts_with("magnet:") || lower.contains(".torrent") {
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

async fn api(client: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    let res = fetch_with_headers(
        client,
        url,
        &[("Accept", "application/json, text/plain, */*"), ("Referer", "https://allpeliculas.la/")],
        5000,
    )
    .await?;
    if res.status != 200 {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&res.text).ok()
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
    let kind = if is_tv { "tvshows" } else { "movies" };

    let mut matched: Option<(u32, String)> = None;
    for t in titles.iter().take(3) {
        let url = format!(
            "{HOST}/wp-api/v1/search?filter=[]&q={}&orderBy=latest&order=desc&postType={kind}&postsPerPage=20&page=1",
            urlencode(t)
        );
        let Some(data) = api(client, &url).await else { continue };
        let posts = parse_posts(&data);
        if let Some(cand) = pick_best(&posts, &titles, kind) {
            let title = posts.iter().find(|p| p.id == cand).map(|p| p.title.clone()).unwrap_or_default();
            let sc = titles.iter().map(|x| title_score(&title, x)).max().unwrap_or(0);
            if matched.as_ref().map(|(s, _)| sc > *s).unwrap_or(true) {
                matched = Some((sc, cand));
            }
        }
        if matched.as_ref().map(|(s, _)| *s >= 80).unwrap_or(false) {
            break;
        }
    }
    let Some((score, mut post_id)) = matched else { return Vec::new() };
    if score < 60 {
        return Vec::new();
    }

    if is_tv {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let url = format!("{HOST}/wp-api/v1/single/episodes/list?_id={post_id}&season={s}&postsPerPage=100&page=1");
        let Some(data) = api(client, &url).await else { return Vec::new() };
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

    let url = format!("{HOST}/wp-api/v1/player?postId={post_id}&demo=0");
    let Some(data) = api(client, &url).await else { return Vec::new() };
    let embeds = parse_embeds(&data);
    let tasks = embeds.into_iter().take(6).map(|(embed, label, quality)| {
        let client = client.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&format!("{HOST}/"))).await?;
            Some(resolved_from_direct("AllpeliculasSE", direct, &label, quality.or_else(|| quality_from_str(&embed)), 75))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_post_by_title_and_type() {
        let data: serde_json::Value = serde_json::from_str(
            r##"{"error":false,"data":{"posts":[
                {"_id":68,"title":"Breaking Bad (2008)","slug":"breaking-bad-2008","type":"tvshows"},
                {"_id":12,"title":"Bad Boys","slug":"bad-boys","type":"movies"}]}}"##,
        )
        .unwrap();
        let posts = parse_posts(&data);
        assert_eq!(posts.len(), 2);
        assert_eq!(pick_best(&posts, &["Breaking Bad".to_string()], "tvshows").unwrap(), "68");
        assert_eq!(pick_best(&posts, &["Bad Boys".to_string()], "movies").unwrap(), "12");
        assert!(pick_best(&posts, &["Otra peli".to_string()], "movies").is_none());
    }

    #[test]
    fn embeds_skip_torrents_and_label_langs() {
        let data: serde_json::Value = serde_json::from_str(
            r##"{"data":{"embeds":[
                {"url":"https://vimeos.net/embed-ccjygcfxujhd.html","server":"Online","lang":"latino","language":"Latino","quality":"Full HD"},
                {"url":"magnet:?xt=urn:btih:abc","server":"Torrent","lang":"latino"},
                {"url":"https://goodstream.one/e/xyz","server":"GoodStream","lang":"castellano","quality":"720p"}]}}"##,
        )
        .unwrap();
        let e = parse_embeds(&data);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].1, "Latino");
        assert_eq!(e[0].2, Some(1080));
        assert_eq!(e[1].1, "Spanish");
        assert_eq!(e[1].2, Some(720));
    }
}
