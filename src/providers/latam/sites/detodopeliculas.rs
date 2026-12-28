//! DeTodoPeliculas (detodopeliculas.nu) scraper.
//! Ported from KennethJYS/Nuvio-Providers-Latino `providers/detodopeliculas.js`.
//! NOTE: the site currently answers 403 (Cloudflare/WAF) from this PC IP; scraper is best-effort and
//! fails closed (returns empty) on non-200.
//!
//! content  GET /<pelicula|serie>/<slug>/     (slug derived from title + year, dooplay WP theme)
//! series   GET <seriesUrl>?ep_season=<S>     -> /episodio/<slug> link for ">S - E<" / ">SxE<"
//! embeds   li.dooplay_player_option[data-post/data-nume/data-type]
//!          POST /wp-admin/admin-ajax.php action=doo_player_ajax -> {embed_url, type}

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, slugify, unescape_html, Fetched, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://detodopeliculas.nu";

#[derive(Debug, Clone, PartialEq, Eq)]
struct AjaxCall {
    post: String,
    nume: String,
    ptype: String,
    lang: String,
}

fn build_slug(title: &str, year: Option<u16>) -> String {
    let s = slugify(title);
    match year {
        Some(y) if !s.is_empty() => format!("{s}-{y}"),
        _ => s,
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn detect_lang(block_lower: &str) -> String {
    if block_lower.contains("lat") || block_lower.contains("latino") || block_lower.contains("mx") {
        "LAT".to_string()
    } else if block_lower.contains("cast")
        || block_lower.contains("español")
        || block_lower.contains("espanol")
        || block_lower.contains("es ")
    {
        "ESP".to_string()
    } else {
        "SUB".to_string()
    }
}

fn parse_options(html: &str) -> Vec<AjaxCall> {
    let li_re = Regex::new(
        r##"(?is)<li[^>]*class=["'][^"']*dooplay_player_option[^"']*["'][^>]*>([\s\S]*?)</li>"##,
    )
    .unwrap();
    let post_re = Regex::new(r##"(?i)data-post=["']([^"']+)["']"##).unwrap();
    let nume_re = Regex::new(r##"(?i)data-nume=["']([^"']+)["']"##).unwrap();
    let type_re = Regex::new(r##"(?i)data-type=["']([^"']+)["']"##).unwrap();
    let mut out = Vec::new();
    for c in li_re.captures_iter(html) {
        let full = c.get(0).map(|m| m.as_str()).unwrap_or("");
        let inner = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let (Some(post), Some(nume), Some(ptype)) = (
            post_re.captures(full).map(|x| x[1].to_string()),
            nume_re.captures(full).map(|x| x[1].to_string()),
            type_re.captures(full).map(|x| x[1].to_string()),
        ) else {
            continue;
        };
        let lang = detect_lang(&inner.to_lowercase());
        out.push(AjaxCall { post, nume, ptype, lang });
    }
    out
}

fn extract_src(raw: &str) -> Option<String> {
    if let Some(src) = regex_cap(r##"(?i)src=["']([^"']+)["']"##, raw) {
        return Some(unescape_html(&src));
    }
    let t = raw.trim();
    if t.starts_with("http") {
        Some(t.to_string())
    } else {
        None
    }
}

fn regex_cap(pattern: &str, text: &str) -> Option<String> {
    Regex::new(pattern).ok()?.captures(text).map(|c| c[1].to_string())
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
    referer: &str,
) -> Option<Fetched> {
    let body = form
        .iter()
        .map(|(k, v)| format!("{}={}", k, enc(v)))
        .collect::<Vec<_>>()
        .join("&");
    let resp = client
        .post(url)
        .timeout(Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "text/html,application/json")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", referer)
        .body(body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some(Fetched { status, text, url: url.to_string() })
}

fn lang_label(lang: &str) -> &'static str {
    match lang {
        "LAT" => "Latino",
        "ESP" => "Spanish",
        "SUB" => "Spanish sub",
        _ => "Latino",
    }
}

fn find_episode_link(html: &str, season: u32, episode: u32) -> Option<String> {
    let href_re = Regex::new(r##"(?i)href=["'](https://detodopeliculas\.nu/episodio/[^"']+)["']"##).unwrap();
    let m1 = format!(">{season} - {episode}<");
    let m2 = format!(">{season}x{episode}<");
    let split_re = Regex::new(r##"(?i)<article|<li|<div class=["']episodios"##).unwrap();
    for block in split_re.split(html) {
        if block.contains(&m1) || block.contains(&m2) {
            if let Some(c) = href_re.captures(block) {
                return Some(c[1].to_string());
            }
        }
    }
    None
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
    let category = if meta.is_series() { "serie" } else { "pelicula" };

    // 1) locate content page
    let mut media_url: Option<String> = None;
    let mut slug_tries = Vec::new();
    for t in &titles {
        slug_tries.push(build_slug(t, meta.year));
        slug_tries.push(build_slug(t, None));
    }
    let mut seen = std::collections::HashSet::new();
    for slug in slug_tries {
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        let url = format!("{BASE}/{category}/{slug}/");
        if let Some(res) = http_get(&client, &url, Some(&format!("{BASE}/")), 4000).await {
            if res.status == 200 && res.text.len() > 500 {
                media_url = Some(url);
                break;
            }
        }
    }
    let Some(media_url) = media_url else { return Vec::new() };

    // 2) episode page for series
    let target_url = if meta.is_series() {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let ep_query = format!("{media_url}?ep_season={s}");
        let Some(ep_page) = http_get(&client, &ep_query, Some(&format!("{BASE}/")), 5000).await else {
            return Vec::new();
        };
        if ep_page.status != 200 {
            return Vec::new();
        }
        let Some(link) = find_episode_link(&ep_page.text, s, e) else { return Vec::new() };
        link
    } else {
        media_url.clone()
    };

    let Some(page) = http_get(&client, &target_url, Some(&format!("{BASE}/")), 5000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }

    let mut calls = parse_options(&page.text);
    calls.truncate(10);

    let mut embeds_by_lang: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut unique = std::collections::HashSet::new();
    if calls.is_empty() {
        // fallback: raw iframes
        let ifr_re = Regex::new(r##"(?i)<iframe[^>]+src=["']([^"']+)["']"##).unwrap();
        for c in ifr_re.captures_iter(&page.text) {
            let u = unescape_html(&c[1]);
            if u.starts_with("http")
                && !u.contains("youtube.com")
                && !u.contains("googletagmanager")
                && unique.insert(u.clone())
            {
                embeds_by_lang.entry("LAT".to_string()).or_default().push(u);
            }
        }
    } else {
        for call in calls {
            let Some(resp) = post_form(
                client,
                &format!("{BASE}/wp-admin/admin-ajax.php"),
                &[
                    ("action", "doo_player_ajax"),
                    ("post", call.post.as_str()),
                    ("nume", call.nume.as_str()),
                    ("type", call.ptype.as_str()),
                ],
                &target_url,
            )
            .await
            else {
                continue;
            };
            if resp.status != 200 {
                continue;
            }
            let Ok(json) = serde_json::from_str::<Value>(&resp.text) else { continue };
            if json.get("type").and_then(|v| v.as_str()) == Some("trailer") {
                continue;
            }
            let Some(raw) = json.get("embed_url").and_then(|v| v.as_str()) else { continue };
            let Some(embed) = extract_src(raw) else { continue };
            if !embed.starts_with("http")
                || embed.contains("youtube.com")
                || embed.contains("googletagmanager")
            {
                continue;
            }
            if unique.insert(embed.clone()) {
                embeds_by_lang.entry(call.lang).or_default().push(embed);
            }
        }
    }

    let mut out = Vec::new();
    for lang in ["LAT", "ESP", "SUB"] {
        let Some(urls) = embeds_by_lang.get(lang).cloned() else { continue };
        let mut lang_streams = Vec::new();
        for url in urls.into_iter().take(3) {
            if let Some(direct) = resolve_embed(&client, &url, Some(&target_url)).await {
                lang_streams.push(resolved_from_direct(
                    "DeTodoPeliculas",
                    direct,
                    lang_label(lang),
                    None,
                    74,
                ));
            }
        }
        if !lang_streams.is_empty() {
            out.extend(lang_streams);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_options_and_slug() {
        assert_eq!(build_slug("Rápidos y Furiosos 9", Some(2021)), "rapidos-y-furiosos-9-2021");
        let html = r##"<ul>
        <li class="dooplay_player_option" data-post="123" data-nume="1" data-type="movie"><span>Español Latino</span></li>
        <li class="dooplay_player_option" data-post="123" data-nume="2" data-type="tv"><span>Subtitulado</span></li>
        </ul>"##;
        let calls = parse_options(html);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].lang, "LAT");
        assert_eq!(calls[1].lang, "SUB");
        assert_eq!(calls[0].post, "123");
        assert_eq!(calls[0].ptype, "movie");
        assert_eq!(extract_src(r##"<iframe src="https://voe.sx/e/abc"></iframe>"##).unwrap(), "https://voe.sx/e/abc");
        assert_eq!(extract_src("https://ok.ru/videoembed/1").unwrap(), "https://ok.ru/videoembed/1");
    }
}
