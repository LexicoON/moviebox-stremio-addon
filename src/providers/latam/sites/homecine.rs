//! HomeCine (www3.homecine.to) scraper — series-first catalogue.
//! Ported from latinuvio-V2 `providers/homecine.js` + `provider_helpers.js` (verified live 2026-12-27).
//!
//! search   GET /?s=<q>                       -> cards /series/<slug> | /pelicula/<slug>
//! series   /series/<slug>                    -> /episode/<slug>-temporada-<S>-capitulo-<E>
//! page     episode/movie page                -> <IFRAME SRC="https://fastream.to/embed-..."> (uppercase tags on the live site)

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://www3.homecine.to";

struct Hit {
    url: String,
    text: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn clean(text: &str) -> String {
    let re = Regex::new(r##"<[^>]+>"##).unwrap();
    re.replace_all(text, " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Like provider_helpers.js `slugSlug`: lowercase words, parentheses removed, non alnum -> space.
fn slug_words(text: &str) -> String {
    let re = Regex::new(r##"\(.*?\)|\[.*?\]"##).unwrap();
    let lowered = text.to_lowercase();
    let t = re.replace_all(&lowered, " ");
    t.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn search_hits(html: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let re = Regex::new(r##"(?is)<a[^>]+href="([^"]+)"[^>]*>([\s\S]{0,200}?)</a>"##).unwrap();
    let target = Regex::new(r##"(?i)/(series|serie|pelicula|movie|episode)/"##).unwrap();
    let skip = Regex::new(r##"(?i)/genre/|/category/|\?s=|/feed/|/wp-json/"##).unwrap();
    for caps in re.captures_iter(html) {
        let href = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        if !target.is_match(&href) || skip.is_match(&href) {
            continue;
        }
        let url = if href.starts_with("http") { href } else { format!("{HOST}{href}") };
        if !seen.insert(url.clone()) {
            continue;
        }
        out.push(Hit { url, text: clean(caps.get(2).map(|m| m.as_str()).unwrap_or("")) });
    }
    out
}

fn pick(hits: &[Hit], titles: &[String], is_tv: bool) -> Option<String> {
    let typed: Vec<&Hit> = hits
        .iter()
        .filter(|h| {
            let u = h.url.to_lowercase();
            if u.contains("/episode/") {
                return false;
            }
            if is_tv { u.contains("/series/") || u.contains("/serie/") } else { u.contains("/pelicula/") || u.contains("/movie/") }
        })
        .collect();
    let pool: Vec<&Hit> = if typed.is_empty() { hits.iter().collect() } else { typed };
    for h in &pool {
        let last = h.url.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let haystack = format!("{} {}", slug_words(last), slug_words(&h.text));
        for t in titles {
            let wanted = slug_words(t);
            if !wanted.is_empty() && haystack.contains(&wanted) {
                return Some(h.url.clone());
            }
        }
    }
    pool.first().map(|h| h.url.clone())
}

/// Finds the episode link `<S>-<E>` inside a series page (tolerant to 0-padding and `-`/space).
fn episode_link(series_html: &str, season: u32, episode: u32) -> Option<String> {
    let re = Regex::new(r##"(?i)href="([^"]*/episode/[^"]*temporada[\s-]*0*(\d+)[\s-]*capitulo[\s-]*0*(\d+)[^"]*)""##).ok()?;
    for caps in re.captures_iter(series_html) {
        let s: u32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let e: u32 = caps.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        if s == season && e == episode {
            let href = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
            return Some(if href.starts_with("http") { href } else { format!("{HOST}{href}") });
        }
    }
    None
}

/// Every non-youtube iframe on the page (case-insensitive: live pages use `<IFRAME SRC="...">`).
fn page_embeds(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for caps in all_captures(r##"(?i)<iframe[^>]+src="([^"]+)""##, html) {
        let mut u = unescape_html(caps.get(1).map(|s| s.as_str()).unwrap_or(""));
        if u.starts_with("//") {
            u = format!("https:{u}");
        }
        let l = u.to_lowercase();
        if u.is_empty() || l.contains("youtube") || l.contains("youtu.be") || l.contains("googletagmanager") {
            continue;
        }
        if !out.contains(&u) {
            out.push(u);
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
    let mut hits: Vec<Hit> = Vec::new();
    for t in &titles {
        let url = format!("{HOST}/?s={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await else { continue };
        if res.status != 200 {
            continue;
        }
        hits = search_hits(&res.text);
        if !hits.is_empty() {
            break;
        }
    }
    let Some(mut page_url) = pick(&hits, &titles, meta.is_series()) else { return Vec::new() };
    if meta.is_series() {
        let Some(series) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
        if series.status != 200 {
            return Vec::new();
        }
        let Some(ep) = episode_link(&series.text, season.unwrap_or(1), episode.unwrap_or(1)) else { return Vec::new() };
        page_url = ep;
    }
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
    if page.status != 200 {
        return Vec::new();
    }
    let embeds = page_embeds(&page.text);
    let tasks = embeds.into_iter().take(6).map(|embed| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed);
            Some(resolved_from_direct("HomeCine", direct, "Latino", q, 74))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_matches_slug_and_type() {
        let html = r##"<a href="https://www3.homecine.to/series/breaking-bad">Breaking Bad</a>
        <a href="https://www3.homecine.to/pelicula/breaking-bad-la-pelicula">Breaking Bad: La película</a>
        <a href="https://www3.homecine.to/genre/drama/">Drama</a>"##;
        let hits = search_hits(html);
        assert_eq!(hits.len(), 2);
        let url = pick(&hits, &["Breaking Bad".to_string()], true).unwrap();
        assert_eq!(url, "https://www3.homecine.to/series/breaking-bad");
        let movie = pick(&hits, &["Breaking Bad: La película".to_string()], false).unwrap();
        assert!(movie.contains("/pelicula/"));
    }

    #[test]
    fn episode_link_and_uppercase_iframes() {
        let series = r##"<a href="https://www3.homecine.to/episode/breaking-bad-temporada-1-capitulo-1">
        <a href="/episode/breaking-bad-temporada-02-capitulo-07">ep</a>"##;
        assert_eq!(
            episode_link(series, 1, 1).unwrap(),
            "https://www3.homecine.to/episode/breaking-bad-temporada-1-capitulo-1"
        );
        assert!(episode_link(series, 2, 7).is_some());
        let page = r##"<div id="tab1"><IFRAME SRC="https://fastream.to/embed-abc.html" FRAMEBORDER=0></IFRAME></div>
        <IFRAME SRC="https://www.youtube.com/embed/x"></IFRAME>"##;
        assert_eq!(page_embeds(page), vec!["https://fastream.to/embed-abc.html".to_string()]);
    }
}
