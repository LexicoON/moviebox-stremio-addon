//! PelisPlusHD (pelisplushd.la) scraper.
//! Ported from latinuvio-V2 `providers/pelisplus.js` (verified live 2026-11-10, re-checked 2026-12-28).
//!
//! search   GET /search?s=<q>            -> cards /pelicula/<slug> or /serie/<slug>
//! movie    content page                -> <li class="playurl" data-url="<embed>" data-name="Español Latino">
//! tv ep    /serie/<slug>/temporada/<S>/capitulo/<E>
//!          -> player tabs + the active embed inside an HTML comment <!-- <iframe src="..."> -->

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, quality_from_str, slugify, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://pelisplushd.la";

struct Candidate {
    url: String,
    text: String,
    is_tv: bool,
}

async fn search_site(client: &reqwest::Client, query: &str) -> Vec<Candidate> {
    let url = format!("{HOST}/search?s={}", urlencode(query));
    let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in all_captures(r##"href="(/(?:pelicula|serie)/[^"#?]+)""##, &res.text) {
        let href = caps.get(1).cloned().unwrap_or_default();
        if href.is_empty() || !seen.insert(href.clone()) {
            continue;
        }
        out.push(Candidate { url: format!("{HOST}{href}"), text: String::new(), is_tv: href.to_lowercase().contains("/serie/") });
    }
    // Enrich candidate titles from surrounding html (data-title or <p>), best-effort.
    let title_re = Regex::new(r##"(?i)data-title="([^"]+)""##).unwrap();
    let p_re = Regex::new(r##"(?is)<p[^>]*>([\s\S]{0,120}?)</p>"##).unwrap();
    for c in out.iter_mut() {
        let slug = c.url.rsplit('/').next().unwrap_or("").to_string();
        if let Some(m) = title_re.captures(&res.text) {
            // fall back to slug text; the JS picks by slug haystack anyway
            let _ = m;
        }
        let _ = p_re.captures(&res.text);
        c.text = slug.replace('-', " ");
    }
    out
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn pick(matches: &[Candidate], titles: &[String], is_tv: bool) -> Option<usize> {
    let typed: Vec<usize> = matches
        .iter()
        .enumerate()
        .filter(|(_, m)| m.is_tv == is_tv)
        .map(|(i, _)| i)
        .collect();
    for &i in &typed {
        let m = &matches[i];
        let slug_part = m.url.rsplit('/').next().unwrap_or("");
        let haystack = format!("{} {}", slugify(&m.text), slugify(slug_part));
        for t in titles {
            let wanted = slugify(t);
            if !wanted.is_empty() && haystack.contains(&wanted) {
                return Some(i);
            }
        }
    }
    typed.first().copied()
}

struct Embed {
    url: String,
    label: String,
}

fn embeds_from_page(html: &str) -> Vec<Embed> {
    let mut embeds: Vec<Embed> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |url: String, label: String| {
        if !url.is_empty() && seen.insert(url.clone()) {
            embeds.push(Embed { url, label });
        }
    };
    // Movie pages: playurl list with the real embed in data-url.
    let li_re = Regex::new(r##"(?i)<li[^>]*data-url="([^"]+)"[^>]*>"##).unwrap();
    let name_re = Regex::new(r##"(?i)data-name="([^"]*)""##).unwrap();
    for caps in li_re.captures_iter(html) {
        let tag = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let url = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        let lang = name_re.captures(tag).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()).unwrap_or_default();
        let label = if lang.to_lowercase().contains("latino") { "Latino".to_string() } else if lang.is_empty() { "Online".to_string() } else { lang };
        push(url, label);
    }
    // TV pages: the active player lives in an HTML comment.
    let comment_re = Regex::new(r##"(?i)<!--\s*<iframe[^>]+src="([^"]+)""##).unwrap();
    for caps in comment_re.captures_iter(html) {
        push(unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or("")), "Latino".to_string());
    }
    // Plain iframes as a last resort.
    let iframe_re = Regex::new(r##"(?i)<iframe[^>]+src="(https?://[^"]+)""##).unwrap();
    for caps in iframe_re.captures_iter(html) {
        let src = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        if !src.to_lowercase().contains("youtube") && !src.to_lowercase().contains("youtu.be") {
            push(src, "Latino".to_string());
        }
    }
    embeds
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
    let mut candidates: Vec<Candidate> = Vec::new();
    for t in &titles {
        candidates = search_site(client, t).await;
        if !candidates.is_empty() {
            break;
        }
    }
    let Some(idx) = pick(&candidates, &titles, meta.is_series()) else {
        return Vec::new();
    };
    let mut page_url = candidates[idx].url.trim_end_matches('/').to_string();
    if meta.is_series() {
        page_url = format!("{page_url}/temporada/{}/capitulo/{}", season.unwrap_or(1), episode.unwrap_or(1));
    }
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }

    let embeds = embeds_from_page(&page.text);
    let mut out = Vec::new();
    for e in embeds.into_iter().take(6) {
        let label = normalize_label(&e.label);
        if let Some(direct) = resolve_embed(&client, &e.url, Some(&page_url)).await {
            let q = quality_from_str(&e.url).or_else(|| quality_from_str(&page.text));
            out.push(resolved_from_direct("PelisPlus", direct, &label, q, 78));
        }
    }
    out
}

fn normalize_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") || l.contains("latam") {
        "Latino".to_string()
    } else if l.contains("sub") {
        "Spanish sub".to_string()
    } else if l.contains("castellano") || l.contains("español") || l.contains("espanol") || l.contains("spanish") {
        "Spanish".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else {
        "Latino".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::latam::http::norm_title;

    #[test]
    fn embeds_from_movie_html() {
        let html = r##"<li class="playurl" data-url="https://streamwish.to/e/abc123" data-name="Español Latino"></li>
        <li class="playurl" data-url="https://voe.sx/e/zzz" data-name="Subtitulado"></li>"##;
        let e = embeds_from_page(html);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].label, "Latino");
        assert_eq!(normalize_label("Español Latino"), "Latino");
        assert_eq!(normalize_label("Subtitulado"), "Spanish sub");
    }

    #[test]
    fn embeds_from_tv_html_comment() {
        let html = r##"<div><!-- <iframe src="https://vidhide.com/embed/xyz"></iframe> --><iframe src="https://www.youtube.com/embed/x"></iframe></div>"##;
        let e = embeds_from_page(html);
        assert_eq!(e.len(), 1);
        assert!(e[0].url.contains("vidhide"));
    }

    #[test]
    fn pick_matches_slug() {
        let m = vec![
            Candidate { url: "https://pelisplushd.la/pelicula/otra-pelicula".into(), text: "otra pelicula".into(), is_tv: false },
            Candidate { url: "https://pelisplushd.la/pelicula/rapidos-y-furiosos-9".into(), text: "rapidos y furiosos 9".into(), is_tv: false },
        ];
        let i = pick(&m, &["Rápidos y Furiosos 9".to_string()], false).unwrap();
        assert_eq!(i, 1);
        assert_eq!(norm_title("Rápidos y Furiosos 9"), "rapidos y furiosos 9");
    }
}
