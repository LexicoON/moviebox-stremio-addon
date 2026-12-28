//! PoseidonHD (www.poseidonhd2.co) scraper.
//! Ported from alfa-addon `channels/poseidonhd.py` + jhdez171108-bit/combo-latino-addon
//! `src/providers/poseidonhd.mjs` (selectors verified live 2026-12-28).
//!
//! search  GET /search?q=<q>   -> __NEXT_DATA__.props.pageProps.movies[] {TMDbId, titles.name, url.slug}
//!          slug "movies/<tmdb>/<slug>" (movie) or "series/<tmdb>/<slug>" (tv)
//! movie   GET /pelicula/<tmdb>/<slug>  -> pageProps.thisMovie.videos.{latino,spanish,english}[]
//! tv      GET /serie/<tmdb>/x/temporada/<S>/episodio/<E> -> pageProps.episode.videos.{...}[]
//!         each video: {cyberlocker, result, quality}; result = player.poseidonhd2.co/player.php?h=...
//! player  GET player.php?h=... -> `var url = '<embed>'` -> shared embed resolver (netu is unsupported)

use super::super::embeds::resolve_embed;
use super::super::http::{
    fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;

const HOST: &str = "https://www.poseidonhd2.co";

struct Hit {
    tmdb: String,
    title: String,
    slug: String,
    is_tv: bool,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn next_data(html: &str) -> Option<Value> {
    let re = Regex::new(r##"(?is)<script id="__NEXT_DATA__"[^>]*>([\s\S]*?)</script>"##).ok()?;
    let caps = re.captures(html)?;
    serde_json::from_str(&caps[1]).ok()
}

fn value_to_id(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn search_hits(html: &str) -> Vec<Hit> {
    let Some(data) = next_data(html) else {
        return Vec::new();
    };
    let Some(arr) = data
        .pointer("/props/pageProps/movies")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for m in arr {
        let tmdb = value_to_id(m.get("TMDbId"));
        let title = m
            .pointer("/titles/name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let slug = m
            .pointer("/url/slug")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if slug.is_empty() || tmdb.is_empty() {
            continue;
        }
        let is_tv = slug.starts_with("series/");
        out.push(Hit {
            tmdb,
            title,
            slug,
            is_tv,
        });
    }
    out
}

fn tokens(s: &str) -> Vec<String> {
    norm_title(s)
        .split_whitespace()
        .map(|t| t.to_string())
        .collect()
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
    let qs = q.len() as f64;
    let cs = c.len() as f64;
    let cover_q = common as f64 / qs;
    let cover_c = common as f64 / cs;
    if cover_q >= 0.75 && cover_c >= 0.5 {
        (70.0 + 30.0 * cover_q) as u32
    } else if cover_q >= 0.9 {
        (60.0 + 30.0 * cover_q) as u32
    } else if cover_q >= 0.6 && cover_c >= 0.8 {
        (50.0 + 30.0 * cover_q) as u32
    } else {
        0
    }
}

fn pick_best(hits: Vec<Hit>, titles: &[String], is_tv: bool) -> Option<Hit> {
    let mut typed: Vec<(u32, Hit)> = hits
        .into_iter()
        .filter(|h| h.is_tv == is_tv)
        .map(|h| {
            let sc = titles
                .iter()
                .map(|t| title_score(&h.title, t))
                .max()
                .unwrap_or(0);
            (sc, h)
        })
        .collect();
    if typed.is_empty() {
        return None;
    }
    typed.sort_by(|a, b| b.0.cmp(&a.0));
    // Only accept a real title match: a wrong title is worse than no stream.
    let (score, best) = typed.remove(0);
    if score == 0 {
        return None;
    }
    Some(best)
}

fn movie_url(hit: &Hit) -> String {
    let last = hit.slug.rsplit('/').next().unwrap_or("x");
    format!("{HOST}/pelicula/{}/{}", hit.tmdb, last)
}

fn episode_url(hit: &Hit, season: u32, episode: u32) -> String {
    format!(
        "{HOST}/serie/{}/x/temporada/{}/episodio/{}",
        hit.tmdb, season, episode
    )
}

/// `(label, player_url, cyberlocker)` for every server of a movie/episode page.
fn videos_from_page(html: &str) -> Vec<(String, String, String)> {
    let Some(data) = next_data(html) else {
        return Vec::new();
    };
    let Some(pp) = data.pointer("/props/pageProps") else {
        return Vec::new();
    };
    let mut videos: Option<&Value> = None;
    for key in ["thisMovie", "episode", "thisEpisode", "thisSerie"] {
        if let Some(v) = pp.get(key).and_then(|c| c.get("videos")) {
            if v.is_object() {
                videos = Some(v);
                break;
            }
        }
    }
    let Some(vids) = videos else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (json_key, label) in [
        ("latino", "Latino"),
        ("spanish", "Spanish"),
        ("english", "English"),
    ] {
        let Some(arr) = vids.get(json_key).and_then(|v| v.as_array()) else {
            continue;
        };
        for item in arr {
            let result = item
                .get("result")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let locker = item
                .get("cyberlocker")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            if result.starts_with("http") {
                out.push((label.to_string(), result, locker));
            }
        }
    }
    // Supported hosts first, Latino before the others.
    out.sort_by_key(|(label, _, locker)| {
        let host_rank = if locker.contains("streamwish")
            || locker.contains("vidhide")
            || locker.contains("voe")
            || locker.contains("filemoon")
        {
            0
        } else if locker.contains("netu") || locker.contains("1fichier") {
            2
        } else {
            1
        };
        let lang_rank = if label == "Latino" {
            0
        } else if label == "Spanish" {
            1
        } else {
            2
        };
        (host_rank, lang_rank)
    });
    out
}

fn player_embed(html: &str) -> Option<String> {
    let raw = first_capture(r##"(?i)var\s+url\s*=\s*['"]([^'"]+)['"]"##, html)?;
    let u = unescape_html(&raw);
    if u.starts_with("http") {
        Some(u)
    } else {
        None
    }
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
    if titles.iter().all(|t| t.trim().is_empty()) {
        return Vec::new();
    }
    let mut hits: Vec<Hit> = Vec::new();
    for t in &titles {
        if t.trim().is_empty() {
            continue;
        }
        let url = format!("{HOST}/search?q={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5500).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        hits = search_hits(&res.text);
        if !hits.is_empty() {
            break;
        }
    }
    let Some(best) = pick_best(hits, &titles, meta.is_series()) else {
        return Vec::new();
    };
    let page_url = if meta.is_series() {
        episode_url(&best, season.unwrap_or(1), episode.unwrap_or(1))
    } else {
        movie_url(&best)
    };
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 5500).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let vids = videos_from_page(&page.text);
    if vids.is_empty() {
        return Vec::new();
    }
    let tasks = vids.into_iter().take(5).map(|(label, player_url, locker)| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let f = http_get(&client, &player_url, Some(&page_url), 4500).await?;
            if f.status != 200 {
                return None;
            }
            let embed = player_embed(&f.text)?;
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed)
                .or_else(|| quality_from_str(&locker))
                .or(Some(720));
            Some(resolved_from_direct("PoseidonHD", direct, &label, q, 74))
        }
    });
    futures_util::future::join_all(tasks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_HTML: &str = r##"<html><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"movies":[
        {"TMDbId":"603","titles":{"name":"Matrix"},"url":{"slug":"movies/603/matrix"}},
        {"TMDbId":"1396","titles":{"name":"Breaking Bad"},"url":{"slug":"series/1396/breaking-bad"}}
    ]}}}</script></html>"##;

    const MOVIE_HTML: &str = r##"<html><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{
        "thisMovie":{"TMDbId":"603","videos":{"latino":[
            {"cyberlocker":"netu","result":"https://player.poseidonhd2.co/player.php?h=NETU","quality":"HD"},
            {"cyberlocker":"streamwish","result":"https://player.poseidonhd2.co/player.php?h=SW1","quality":"HD"}
        ],"spanish":[{"cyberlocker":"netu","result":"https://player.poseidonhd2.co/player.php?h=NETU2","quality":"HD"}]}}
    }}}</script></html>"##;

    const EPISODE_HTML: &str = r##"<html><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{
        "episode":{"TMDbId":"1396","videos":{"latino":[{"cyberlocker":"voe","result":"https://player.poseidonhd2.co/player.php?h=VOE1","quality":"HD"}]}}
    }}}</script></html>"##;

    #[test]
    fn search_hits_from_next_data() {
        let hits = search_hits(SEARCH_HTML);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].tmdb, "603");
        assert!(!hits[0].is_tv);
        assert!(hits[1].is_tv);
        assert_eq!(
            movie_url(&hits[0]),
            "https://www.poseidonhd2.co/pelicula/603/matrix"
        );
        assert_eq!(
            episode_url(&hits[1], 2, 7),
            "https://www.poseidonhd2.co/serie/1396/x/temporada/2/episodio/7"
        );
        let best = pick_best(hits, &["Breaking Bad".to_string()], true).unwrap();
        assert_eq!(best.tmdb, "1396");
        assert!(pick_best(search_hits(SEARCH_HTML), &["Otra Cosa".to_string()], false).is_none());
    }

    #[test]
    fn videos_sorted_with_supported_hosts_first() {
        let v = videos_from_page(MOVIE_HTML);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].1, "https://player.poseidonhd2.co/player.php?h=SW1");
        assert_eq!(v[0].0, "Latino");
        assert_eq!(v[2].2, "netu");
        let ep = videos_from_page(EPISODE_HTML);
        assert_eq!(ep.len(), 1);
        assert_eq!(ep[0].0, "Latino");
        assert_eq!(ep[0].2, "voe");
    }

    #[test]
    fn player_embed_extraction() {
        let html = r##"<script>var url = 'https://streamwish.to/e/cvo7cu3rk3bj';</script>"##;
        assert_eq!(
            player_embed(html).as_deref(),
            Some("https://streamwish.to/e/cvo7cu3rk3bj")
        );
        assert!(player_embed("<script>var x = 1;</script>").is_none());
        assert_eq!(title_score("Matrix", "Matrix"), 100);
    }
}
