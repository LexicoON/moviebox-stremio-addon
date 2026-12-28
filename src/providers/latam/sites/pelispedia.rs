//! PelisPedia (pelispedia.is) scraper.
//! Ported from latinuvio-V2 `providers/pelispedia.js` (selectors verified live 2026-12-27).
//!
//! search   GET /?s=<q>                       -> <article><h2 class="entry-title">TITLE</h2>...<a href="/pelicula|/serie/..." class="lnk-blk">
//! series   /serie/<slug>                     -> /capitulo/<slug>-temporada-<S>-capitulo-<E>/ (direct link) or
//!                                               POST /wp-admin/admin-ajax.php action=action_select_season
//! page     movie/episode page                -> <iframe src="/?trembed=<n>&trid=<id>&trtype=<t>">
//! trembed  that URL answers with the real embed <iframe src="https://fastream.to/embed-...">

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://pelispedia.is";

struct Hit {
    url: String,
    title: String,
    is_tv: bool,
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

fn search_hits(html: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in all_captures(r##"(?is)<article[\s\S]*?</article>"##, html) {
        let block = caps.get(0).map(|s| s.as_str()).unwrap_or("");
        let Some(title) = first_capture(r##"(?is)entry-title[^>]*>([^<]+)"##, block) else { continue };
        let href = first_capture(r##"(?is)class="[^"]*lnk-blk[^"]*"[^>]*href="([^"]+)""##, block)
            .or_else(|| first_capture(r##"(?is)href="([^"]+)"[^>]*class="[^"]*lnk-blk[^"]*""##, block))
            .or_else(|| first_capture(r##"(?is)href="([^"]+)""##, block));
        let Some(href) = href else { continue };
        let mut url = unescape_html(&href);
        if url.starts_with('/') {
            url = format!("{HOST}{url}");
        }
        let lower = url.to_lowercase();
        if !lower.contains("/pelicula/") && !lower.contains("/serie/") {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        out.push(Hit {
            url,
            title: unescape_html(title.trim()),
            is_tv: lower.contains("/serie/"),
        });
    }
    out
}

fn pick_best(hits: Vec<Hit>, titles: &[String], is_tv: bool) -> Option<Hit> {
    let mut best: Option<(u32, Hit)> = None;
    for h in hits {
        if h.is_tv != is_tv {
            continue;
        }
        let sc = titles.iter().map(|t| title_score(&h.title, t)).max().unwrap_or(0);
        if best.as_ref().map(|(s, _)| sc > *s).unwrap_or(true) {
            best = Some((sc, h));
        }
    }
    best.filter(|(s, _)| *s >= 60).map(|(_, h)| h)
}

/// Direct `<a href="...temporada-S-capitulo-E...">` link (the current theme prints the episode list as links).
fn episode_link(series_html: &str, season: u32, episode: u32) -> Option<String> {
    let pair = Regex::new(r##"(?i)temporada[\/-](\d+)[\/-]capitulo[\/-](\d+)"##).ok()?;
    for caps in all_captures(r##"(?i)href="([^"]*/capitulo/[^"]+)""##, series_html) {
        let href = unescape_html(caps.get(1).map(|s| s.as_str()).unwrap_or(""));
        if let Some(c) = pair.captures(&href) {
            let s: u32 = c.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
            let e: u32 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
            if s == season && e == episode {
                return Some(if href.starts_with("http") { href } else { format!("{HOST}{href}") });
            }
        }
    }
    None
}

/// Fallback used by the JS provider: ask admin-ajax for the season episode list.
async fn ajax_season_episode(client: &reqwest::Client, series_url: &str, series_html: &str, season: u32, episode: u32) -> Option<String> {
    let mut posts: Vec<(String, String)> = Vec::new();
    for caps in all_captures(r##"(?i)data-post="(\d+)"[^>]*data-season="(\d+)""##, series_html) {
        if let (Some(p), Some(s)) = (caps.get(1), caps.get(2)) {
            posts.push((p.to_string(), s.to_string()));
        }
    }
    if posts.is_empty() {
        for caps in all_captures(r##"(?i)data-season="(\d+)"[^>]*data-post="(\d+)""##, series_html) {
            if let (Some(s), Some(p)) = (caps.get(1), caps.get(2)) {
                posts.push((p.to_string(), s.to_string()));
            }
        }
    }
    let post = posts.iter().find(|(_, s)| s == &season.to_string()).map(|(p, _)| p.clone()).or_else(|| posts.first().map(|(p, _)| p.clone()))?;
    let res = client
        .post(format!("{HOST}/wp-admin/admin-ajax.php"))
        .timeout(std::time::Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Referer", series_url)
        .header("X-Requested-With", "XMLHttpRequest")
        .form(&[
            ("action", "action_select_season"),
            ("season", &season.to_string()),
            ("post", &post),
        ])
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let html = res.text().await.ok()?;
    episode_link(&html, season, episode)
}

/// The inline embed pages (`/?trembed=..&trid=..&trtype=..`) that point at the real player iframe.
fn trembed_iframes(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for caps in all_captures(r##"(?i)<iframe[^>]*(?:src|data-src)="([^"]*trembed[^"]*)""##, html) {
        let u = unescape_html(caps.get(1).map(|s| s.as_str()).unwrap_or(""))
            .replace("&#038;", "&")
            .replace("&#38;", "&");
        let u = if u.starts_with('/') { format!("{HOST}{u}") } else { u };
        if !u.is_empty() && !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// Resolve every trembed wrapper into the real embed URL, then hand off to the shared resolver.
async fn resolve_page(client: &reqwest::Client, page_url: &str, html: &str) -> Vec<ResolvedStream> {
    let trembs = trembed_iframes(html);
    let mut embeds: Vec<String> = Vec::new();
    for t in trembs.into_iter().take(4) {
        let Some(res) = http_get(&client, &t, Some(page_url), 5000).await else { continue };
        if res.status != 200 {
            continue;
        }
        if let Some(src) = first_capture(r##"(?i)<iframe[^>]+src="(https?:[^"]+)""##, &res.text) {
            let u = unescape_html(&src);
            if !u.to_lowercase().contains("youtube") && !embeds.contains(&u) {
                embeds.push(u);
            }
        }
    }
    if embeds.is_empty() {
        // Some pages inline the real embed directly.
        for caps in all_captures(r##"(?i)<iframe[^>]+src="(https?://[^"]+)""##, html) {
            let u = unescape_html(caps.get(1).map(|s| s.as_str()).unwrap_or(""));
            if !u.contains("trembed") && !u.to_lowercase().contains("youtube") && !embeds.contains(&u) {
                embeds.push(u);
            }
        }
    }
    let tasks = embeds.into_iter().take(4).map(|embed| {
        let client = client.clone();
        let page_url = page_url.to_string();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            Some(resolved_from_direct("PelisPedia", direct, "Latino", quality_from_str(&embed), 77))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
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
    let Some(best) = pick_best(hits, &titles, meta.is_series()) else { return Vec::new() };
    let Some(landing) = http_get(&client, &best.url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
    if landing.status != 200 {
        return Vec::new();
    }
    if !meta.is_series() {
        return resolve_page(client, &best.url, &landing.text).await;
    }
    let s = season.unwrap_or(1);
    let e = episode.unwrap_or(1);
    let ep_url = match episode_link(&landing.text, s, e) {
        Some(u) => Some(u),
        None => ajax_season_episode(client, &best.url, &landing.text, s, e).await,
    };
    let Some(ep_url) = ep_url else { return Vec::new() };
    let Some(ep) = http_get(&client, &ep_url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
    if ep.status != 200 {
        return Vec::new();
    }
    resolve_page(client, &ep_url, &ep.text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_from_articles() {
        let html = r##"<article class="post dfx fcl movies"><header class="entry-header"><h2 class="entry-title">Breaking Bad</h2></header>
            <div class="post-thumbnail"><span class="year">2008</span></div>
            <a href="https://pelispedia.is/serie/breaking-bad/" class="lnk-blk"></a></article>
        <article class="post dfx fcl movies"><h2 class="entry-title">Jumanji</h2>
            <a href="https://pelispedia.is/pelicula/jumanji/" class="lnk-blk"></a></article>"##;
        let h = search_hits(html);
        assert_eq!(h.len(), 2);
        assert!(h[0].is_tv);
        assert_eq!(h[0].title, "Breaking Bad");
        assert!(!h[1].is_tv);
        assert_eq!(pick_best(h, &["Jumanji".to_string()], false).unwrap().url, "https://pelispedia.is/pelicula/jumanji/");
    }

    #[test]
    fn episode_link_and_trembeds() {
        let series = r##"<a href="https://pelispedia.is/capitulo/breaking-bad-temporada-1-capitulo-1/">E1</a>
        <a href="https://pelispedia.is/capitulo/breaking-bad-temporada-2-capitulo-5/">E2</a>"##;
        assert_eq!(episode_link(series, 2, 5).unwrap(), "https://pelispedia.is/capitulo/breaking-bad-temporada-2-capitulo-5/");
        assert!(episode_link(series, 3, 1).is_none());
        let page = r##"<div><iframe src="https://pelispedia.is/?trembed=0&#038;trid=25241&trtype=2"></iframe>
        <iframe src="https://pelispedia.is/?trembed=1&trid=25241&trtype=2"></iframe></div>"##;
        let t = trembed_iframes(page);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0], "https://pelispedia.is/?trembed=0&trid=25241&trtype=2");
    }
}
