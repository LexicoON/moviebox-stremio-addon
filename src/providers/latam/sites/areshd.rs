//! AresHD (areshd.com) scraper.
//! Ported from latinuvio-V2 `providers/areshd.js` (selectors verified live 2026-12-27).
//!
//! search   GET /search/<q>                    -> <a class="Posters-link" href="/serie|/pelicula/..."> ... <img alt="<title>">
//! tv       /episodio/<slug>-temporada-S-episodio-E
//! page     <li class="pres"><a class="playr">Latino</a></li>       (language tabs, in order)
//!          <ul class="TbVideoNv ... hide"><li class="pres" data-tr="https://player.areshd.com/player.php?h=...">
//!              <a class="playr">voesx</a></li></ul>                   (servers per language tab)
//! player   GET player.php -> var url = '<embed>'  -> shared embed resolver

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://areshd.com";

struct Hit {
    url: String,
    title: String,
    is_tv: bool,
}

struct Server {
    url: String,
    name: String,
    label: String,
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
    let re = Regex::new(r##"(?s)<a class="Posters-link"[^>]*href="([^"]+)"[^>]*>[\s\S]{0,1500}?<img[^>]*alt="([^"]+)""##).unwrap();
    for caps in re.captures_iter(html) {
        let href = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        let title = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        let url = if href.starts_with("http") { href } else { format!("{HOST}{href}") };
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let is_tv = url.to_lowercase().contains("/serie/");
        out.push(Hit { url, title, is_tv });
    }
    out
}

fn pick_best(hits: Vec<Hit>, titles: &[String], is_tv: bool) -> Option<Hit> {
    let mut typed: Vec<(u32, Hit)> = hits
        .into_iter()
        .filter(|h| h.is_tv == is_tv)
        .map(|h| {
            let sc = titles.iter().map(|t| title_score(&h.title, t)).max().unwrap_or(0);
            (sc, h)
        })
        .collect();
    if typed.is_empty() {
        return None;
    }
    typed.sort_by(|a, b| b.0.cmp(&a.0));
    // search is already relevance-ranked; keep the best typed result even on a weak title score.
    Some(typed.remove(0).1)
}

fn lang_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") || l.contains("lat") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("español") || l.contains("espanol") {
        "Spanish".to_string()
    } else if l.contains("subtitulado") || l.contains("vose") || l.contains("sub") {
        "Spanish sub".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else {
        "Latino".to_string()
    }
}

/// Pairs the language tabs with the server `<ul class="... hide">` blocks.
fn parse_servers(html: &str) -> Vec<Server> {
    let langs: Vec<String> = all_captures(r##"(?i)<li class="pres"><a class="playr">([^<]+)</a></li>"##, html)
        .iter()
        .filter_map(|c| c.get(1).map(|s| lang_label(s)))
        .collect();
    let server_re = Regex::new(r##"(?i)<li class="pres" data-tr="([^"]+)"[^>]*>[\s\S]{0,400}?<a class="playr">([^<]+)</a>"##).unwrap();
    let mut out = Vec::new();
    for (idx, caps) in all_captures(r##"(?i)<ul class="TbVideoNv[^"]*hide[^"]*"[^>]*>([\s\S]*?)</ul>"##, html)
        .iter()
        .enumerate()
    {
        let block = caps.get(1).map(|s| s.as_str()).unwrap_or("");
        let label = langs.get(idx).cloned().unwrap_or_else(|| "Latino".to_string());
        for c in server_re.captures_iter(block) {
            let tr = unescape_html(c.get(1).map(|m| m.as_str()).unwrap_or(""));
            let name = unescape_html(c.get(2).map(|m| m.as_str()).unwrap_or("")).trim().to_string();
            if tr.is_empty() || name.to_lowercase().contains("youtube") {
                continue;
            }
            out.push(Server { url: tr, name, label: label.clone() });
        }
    }
    out
}

fn episode_url_for(series_url: &str, season: u32, episode: u32) -> String {
    let slug = first_capture(r##"/serie/([^/]+)"##, series_url).unwrap_or_default();
    format!("{HOST}/episodio/{slug}-temporada-{season}-episodio-{episode}")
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
        let url = format!("{HOST}/search/{}", urlencode(t));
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
    let mut page_url = best.url.clone();
    if meta.is_series() {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        page_url = episode_url_for(&best.url, s, e);
        let probe = http_get(&client, &page_url, Some(&format!("{HOST}/")), 5000).await;
        if probe.map(|p| p.status != 200).unwrap_or(true) {
            // fall back to the slug advertised inside the series page JSON
            let Some(series) = http_get(&client, &best.url, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
            let pat = format!(r##"(?i)"slug":"([^"]*{s}-episodio-{e}[^"]*)""##);
            let Some(slug) = first_capture(&pat, &series.text) else { return Vec::new() };
            page_url = format!("{HOST}/episodio/{slug}");
        }
    }
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
    if page.status != 200 {
        return Vec::new();
    }
    let servers = parse_servers(&page.text);
    let tasks = servers.into_iter().take(6).map(|srv| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let player = http_get(&client, &srv.url, Some(&page_url), 5000).await?;
            if player.status != 200 {
                return None;
            }
            let embed = first_capture(r##"(?i)var\s+url\s*=\s*['"]([^'"]+)['"]"##, &player.text)?;
            let embed = unescape_html(&embed);
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or_else(|| quality_from_str(&srv.name));
            Some(resolved_from_direct("AresHD", direct, &srv.label, q, 76))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_from_search_html() {
        let html = r##"<a class="Posters-link" href="/serie/breaking-bad"><span><img alt="Breaking Bad"></span></a>
        <a class="Posters-link" href="/pelicula/el-camino"><span><img alt="El Camino"></span></a>"##;
        let h = search_hits(html);
        assert_eq!(h.len(), 2);
        assert!(h[0].is_tv);
        assert_eq!(h[0].url, "https://areshd.com/serie/breaking-bad");
        assert_eq!(h[1].title, "El Camino");
        assert!(!h[1].is_tv);
    }

    #[test]
    fn servers_grouped_by_language() {
        let html = r##"<ul class="TbVideoNv nav nav-tabs" role="tablist"><li class="pres"><a class="playr">Latino</a></li><li class="pres"><a class="playr">Subtitulado</a></li></ul>
        <ul class="TbVideoNv nav nav-tabs hide" role="tablist"><li class="pres" data-tr="https://player.areshd.com/player.php?h=AAA"><a class="playr">voesx</a></li><li class="pres" data-tr="https://player.areshd.com/player.php?h=BBB"><a class="playr">streamwish</a></li></ul>
        <ul class="TbVideoNv nav nav-tabs hide" role="tablist"><li class="pres" data-tr="https://player.areshd.com/player.php?h=CCC"><a class="playr">netu</a></li></ul>"##;
        let s = parse_servers(html);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].label, "Latino");
        assert_eq!(s[0].name, "voesx");
        assert_eq!(s[2].label, "Spanish sub");
        assert_eq!(lang_label("Castellano"), "Spanish");
        assert_eq!(episode_url_for("https://areshd.com/serie/breaking-bad", 2, 7), "https://areshd.com/episodio/breaking-bad-temporada-2-episodio-7");
    }
}
