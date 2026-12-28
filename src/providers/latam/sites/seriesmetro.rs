//! SeriesMetro (www3.seriesmetro.net) scraper.
//! Ported from latinuvio-V2 `providers/seriesmetro.js` (selectors verified live 2026-12-27).
//!
//! lookup   probe /serie/<slug>/ | /pelicula/<slug>/   (200 + "trembed=" or "data-post=")
//! tv       /capitulo/<slug>-temporada-<S>-capitulo-<E>/ (direct link) or
//!          POST /wp-admin/admin-ajax.php action=action_select_season
//! episode  <a href="#options-N">..<span class="server">-Latino</span>  +  ?trembed=0&#038;trid=<id>&trtype=<t>
//!          GET /?trembed=<N>&trid=<id>&trtype=<t> -> <iframe src="https://fastream.to/embed-...">

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, first_capture, quality_from_str, slugify, unescape_html, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://www3.seriesmetro.net";

struct Opt {
    id: String,
    label: String,
}

fn lang_label(raw: &str) -> String {
    let clean = raw
        .replace('<', " ")
        .split(['<', '>', '-', '\n', '\t', ' '])
        .filter(|s| !s.trim().is_empty())
        .last()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let token = if clean.is_empty() { raw.trim().to_lowercase() } else { clean };
    match token.as_str() {
        "latino" | "lat" => "Latino".to_string(),
        "castellano" | "español" | "espanol" | "esp" => "Spanish".to_string(),
        "vose" | "sub" | "subtitulado" => "Spanish sub".to_string(),
        _ => "Latino".to_string(),
    }
}

fn lang_rank(label: &str) -> u8 {
    match label {
        "Latino" => 0,
        "Spanish" => 1,
        "Spanish sub" => 2,
        _ => 3,
    }
}

/// Options tab list: `#options-N` paired with the `<span class="server">` label right after it.
fn parse_options(html: &str) -> Vec<Opt> {
    let mut out: Vec<Opt> = Vec::new();
    let re = Regex::new(r##"(?is)href="#options-(\d+)"[^>]*>[\s\S]{0,300}?<span class="server">([\s\S]{0,120}?)</span>"##).unwrap();
    for caps in re.captures_iter(html) {
        let id = caps.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
        let raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let label = lang_label(raw);
        if !id.is_empty() {
            out.push(Opt { id, label });
        }
    }
    out.sort_by_key(|o| lang_rank(&o.label));
    out
}

/// (trid, trtype) taken from any `?trembed=<n>&trid=<id>&trtype=<t>` occurrence in the page.
fn parse_trid(html: &str) -> Option<(String, String)> {
    let re = Regex::new(r##"(?i)[?&]trembed=\d+(?:&#038;|&amp;|&)trid=(\d+)(?:&#038;|&amp;|&)trtype=(\d+)"##).ok()?;
    let caps = re.captures(html)?;
    Some((caps.get(1)?.as_str().to_string(), caps.get(2)?.as_str().to_string()))
}

/// Direct episode link in the series page (current theme prints the episode list as links).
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

async fn ajax_season_episode(client: &reqwest::Client, series_url: &str, series_html: &str, season: u32, episode: u32) -> Option<String> {
    let post = first_capture(r##"(?i)data-post="(\d+)""##, series_html)?;
    let res = client
        .post(format!("{HOST}/wp-admin/admin-ajax.php"))
        .timeout(std::time::Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Referer", series_url)
        .header("X-Requested-With", "XMLHttpRequest")
        .form(&[
            ("action", "action_select_season"),
            ("post", post.as_str()),
            ("season", &season.to_string()),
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

/// Maps a `?trembed=.` wrapper to the embed URL it frames.
async fn trembed_embed(client: &reqwest::Client, page_url: &str, url: &str) -> Option<String> {
    let res = http_get(&client, url, Some(page_url), 5000).await?;
    if res.status != 200 {
        return None;
    }
    let src = first_capture(r##"(?i)<iframe[^>]*src="(https?:[^"]+)""##, &res.text)?;
    Some(unescape_html(&src))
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
    let section = if is_tv { "serie" } else { "pelicula" };

    let mut slugs: Vec<String> = Vec::new();
    for t in titles.iter().take(3) {
        let s = slugify(t);
        if !s.is_empty() && !slugs.contains(&s) {
            slugs.push(s);
        }
    }
    let probes: Vec<_> = slugs
        .iter()
        .map(|slug| {
            let client = client.clone();
            let url = format!("{HOST}/{section}/{slug}/");
            async move {
                let res = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await?;
                if res.status == 200 && (res.text.contains("trembed=") || res.text.contains("data-post=")) {
                    Some((url, res.text))
                } else {
                    None
                }
            }
        })
        .collect();
    let Some((mut page_url, mut page_html)) = futures_util::future::join_all(probes).await.into_iter().flatten().next() else {
        return Vec::new();
    };

    if is_tv {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let ep_url = match episode_link(&page_html, s, e) {
            Some(u) => Some(u),
            None => ajax_season_episode(client, &page_url, &page_html, s, e).await,
        };
        let Some(ep_url) = ep_url else { return Vec::new() };
        let Some(ep) = http_get(&client, &ep_url, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
        if ep.status != 200 {
            return Vec::new();
        }
        page_url = ep_url;
        page_html = ep.text;
    }

    let Some((trid, trtype)) = parse_trid(&page_html) else { return Vec::new() };
    let options = parse_options(&page_html);
    let mut embeds: Vec<(String, String)> = Vec::new();
    for opt in options.iter().take(4) {
        let u = format!("{HOST}/?trembed={}&trid={trid}&trtype={trtype}", opt.id);
        if let Some(embed) = trembed_embed(client, &page_url, &u).await {
            if !embed.to_lowercase().contains("youtube") && !embeds.iter().any(|(e, _)| e == &embed) {
                embeds.push((embed, opt.label.clone()));
            }
        }
    }
    if embeds.is_empty() {
        // No option tabs: use the raw trembed number from the page's own iframes.
        let re = Regex::new(r##"(?i)[?&]trembed=(\d+)"##).unwrap();
        let mut ids: Vec<String> = Vec::new();
        for c in re.captures_iter(&page_html) {
            if let Some(id) = c.get(1) {
                if !ids.contains(&id.as_str().to_string()) {
                    ids.push(id.as_str().to_string());
                }
            }
        }
        for id in ids.into_iter().take(4) {
            let u = format!("{HOST}/?trembed={id}&trid={trid}&trtype={trtype}");
            if let Some(embed) = trembed_embed(client, &page_url, &u).await {
                if !embed.to_lowercase().contains("youtube") {
                    embeds.push((embed, "Latino".to_string()));
                }
            }
        }
    }

    let tasks = embeds.into_iter().take(4).map(|(embed, label)| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            Some(resolved_from_direct("SeriesMetro", direct, &label, quality_from_str(&embed), 77))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_sorted_with_latino_first() {
        let html = r##"<ul><li><a href="#options-2" data-nume="2">opt</a><span class="server">
            -VOSE </span></li>
        <li><a href="#options-0" data-nume="0">opt</a><span class="server">
            -Latino </span></li>
        <li><a href="#options-1" data-nume="1">opt</a><span class="server"> -Castellano </span></li></ul>"##;
        let o = parse_options(html);
        assert_eq!(o.len(), 3);
        assert_eq!(o[0].label, "Latino");
        assert_eq!(o[0].id, "0");
        assert_eq!(o[1].label, "Spanish");
        assert_eq!(o[2].label, "Spanish sub");
    }

    #[test]
    fn trid_trtype_and_episode_link() {
        let html = r##"<iframe src="https://www3.seriesmetro.net/?trembed=0&#038;trid=25241&trtype=2"></iframe>"##;
        assert_eq!(parse_trid(html).unwrap(), ("25241".to_string(), "2".to_string()));
        let series = r##"<a href="https://www3.seriesmetro.net/capitulo/breaking-bad-temporada-1-capitulo-1/">x</a>"##;
        assert_eq!(
            episode_link(series, 1, 1).unwrap(),
            "https://www3.seriesmetro.net/capitulo/breaking-bad-temporada-1-capitulo-1/"
        );
        assert!(episode_link(series, 1, 2).is_none());
    }
}
