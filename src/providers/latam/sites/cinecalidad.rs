//! CineCalidad (cinecalidad.vg) scraper.
//! Ported from latinuvio-V2 `providers/cinecalidad.js` (verified live 2026-12-27).
//!
//! Movies: the site resolves by slug directly:
//!   GET /pelicula/<slugify(title)>/  (then -2, -3 suffixes)
//! The `<h1>` carries the release year `Title (YYYY)` (used to disambiguate).
//! Embeds live in base64 `data-src="..."` attributes:
//!   - known hosts (voe/streamwish/filemoon/goodstream/vimeos) are direct embeds;
//!   - intermediate pages expose the real player via `id="btn_enlace" ... href`
//!     or an `<iframe src>`.
//! Series are not implemented by the reference (CineCalidad TV uses JS-loaded
//! episode lists); return empty for series.

use super::super::embeds::resolve_embed;
use super::super::http::{
    all_captures, b64_decode_str, fetch as http_get, first_capture, quality_from_str, slugify,
    unescape_html,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;

const HOST: &str = "https://www.cinecalidad.vg";

const DIRECT_HOSTS: &[&str] = &[
    "goodstream.one",
    "voe.sx",
    "filemoon.sx",
    "filemoon.to",
    "hlswish.com",
    "streamwish.com",
    "streamwish.to",
    "strwish.com",
    "vimeos.net",
];

fn slug_candidates(title: &str) -> Vec<String> {
    let base = slugify(title);
    if base.is_empty() {
        return Vec::new();
    }
    vec![base.clone(), format!("{base}-2"), format!("{base}-3")]
}

fn page_year(html: &str) -> Option<String> {
    first_capture(
        r##"<h1[^>]*>[^<]*\((\d{4})\)[^<]*</h1>"##,
        html,
    )
}

fn parse_embed_urls(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in all_captures(r##"data-src="([A-Za-z0-9+/=]{20,})""##, html) {
        let encoded = caps.get(1).cloned().unwrap_or_default();
        if let Some(url) = b64_decode_str(&encoded) {
            if url.starts_with("http") && seen.insert(url.clone()) {
                out.push(url);
            }
        }
    }
    out
}

fn is_direct_host(url: &str) -> bool {
    let l = url.to_lowercase();
    DIRECT_HOSTS.iter().any(|h| l.contains(h))
}

async fn expand_embed(client: &reqwest::Client, url: &str) -> Option<String> {
    if is_direct_host(url) {
        return Some(url.to_string());
    }
    if let Some(res) = http_get(&client, url, Some(&format!("{HOST}/")), 4000).await {
        if res.status == 200 {
            let html = &res.text;
            if let Some(link) = first_capture(
                r##"(?is)id="btn_enlace"[^>]*>[\s\S]*?href="([^"]+)""##,
                html,
            ) {
                let link = unescape_html(&link);
                if link.starts_with("http") {
                    return Some(link);
                }
            }
            if let Some(link) = first_capture(r##"(?is)<iframe[^>]+src="([^"]+)""##, html) {
                let link = unescape_html(&link);
                if link.starts_with("http") {
                    return Some(link);
                }
            }
        }
    }
    if url.contains("/e/") {
        Some(url.to_string())
    } else {
        None
    }
}

async fn find_movie_page(
    client: &reqwest::Client,
    meta: &LatamMeta,
) -> Option<(String, String)> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let mut attempts = 0;
    for title in titles.iter().take(2) {
        for slug in slug_candidates(title).into_iter().take(2) {
            if attempts >= 4 {
                return None;
            }
            attempts += 1;
            let url = format!("{HOST}/pelicula/{slug}/");
            let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 4000).await else {
                continue;
            };
            if res.status != 200 {
                continue;
            }
            if let (Some(found), Some(wanted)) = (page_year(&res.text), meta.year) {
                if found != wanted.to_string() {
                    continue;
                }
            }
            return Some((url, res.text));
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
    let Some((page_url, html)) = find_movie_page(client, meta).await else {
        return Vec::new();
    };
    let mut urls = parse_embed_urls(&html);
    let mut seen = std::collections::HashSet::new();
    let mut final_urls = Vec::new();
    for url in urls.drain(..) {
        if let Some(expanded) = expand_embed(client, &url).await {
            if seen.insert(expanded.clone()) {
                final_urls.push(expanded);
            }
        }
    }
    let mut out = Vec::new();
    for url in final_urls.into_iter().take(6) {
        if let Some(direct) = resolve_embed(&client, &url, Some(&page_url)).await {
            let q = quality_from_str(&url).or_else(|| quality_from_str(&html));
            out.push(resolved_from_direct("CineCalidad", direct, "Latino", q, 80));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_year() {
        assert_eq!(slug_candidates("Rápidos y Furiosos 9")[0], "rapidos-y-furiosos-9");
        assert_eq!(slug_candidates("Rápidos y Furiosos 9")[1], "rapidos-y-furiosos-9-2");
        let html = r##"<h1 class="mb-2 text-lg font-bold">Rápidos y Furiosos 9 (2021)</h1>"##;
        assert_eq!(page_year(html).as_deref(), Some("2021"));
    }

    #[test]
    fn parses_base64_data_src() {
        // "https://voe.sx/e/abc" -> aHR0cHM6Ly92b2Uuc3gvZS9hYmM=
        let html = r##"<div data-src="aHR0cHM6Ly92b2Uuc3gvZS9hYmM="></div>
        <div data-src="aHR0cHM6Ly92aW1lb3MubmV0L2VtYmVkLTEyMy5odG1s"></div>"##;
        let urls = parse_embed_urls(html);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "https://voe.sx/e/abc");
        assert!(urls[1].contains("vimeos.net"));
        assert!(is_direct_host(&urls[0]));
        assert!(!is_direct_host("https://videoapp.zip/e/movie/1"));
    }
}
