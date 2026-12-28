//! VerOnline (www.veronline.tax) scraper — series only.
//! Ported from latinuvio-V2 `providers/veronline.js` (best effort: the domain was a ParkLogic parking
//! page with an incomplete TLS chain on 2026-12-27, so every call returns empty until it comes back).
//!
//! search   GET /recherche?q=<q>   -> <a href=".." title=".." class="short-images-link">
//! series   season link            -> <a href=".." class="short-images-link">..<figcaption>Temporada N</figcaption>
//! season   episode link           -> <a href=".."><span>Episodio N</span></a>
//! episode  <li class="streamer"> data-url="/streamer/<base64(embed)>" + /icon/<lang>.png
//!          -> base64 decode -> shared embed resolver

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, b64_decode_str, fetch as http_get, first_capture, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://www.veronline.tax";

fn urlencode_plus(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn alnum_lower(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// `<a href=".." title="<title>" class="short-images-link">` results.
fn search_results(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let re = Regex::new(r##"(?is)<a\s+href="([^"]+)"\s+title="([^"]+)"\s+class="short-images-link">"##).unwrap();
    for caps in re.captures_iter(html) {
        let href = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        let title = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        if !href.is_empty() {
            out.push((href, title));
        }
    }
    out
}

fn pick_series(results: &[(String, String)], title: &str) -> Option<String> {
    let wanted = alnum_lower(title);
    for (href, name) in results {
        let n = alnum_lower(name);
        if !n.is_empty() && (n.contains(&wanted) || wanted.contains(&n)) {
            return Some(href.clone());
        }
    }
    results.first().map(|(h, _)| h.clone())
}

fn season_link(html: &str, season: u32) -> Option<String> {
    let re = Regex::new(r##"(?is)<a href="([^"]+)" class="short-images-link">[\s\S]*?<figcaption>Temporada\s*(\d+)</figcaption>"##).ok()?;
    for caps in re.captures_iter(html) {
        let n: u32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        if n == season {
            return Some(unescape_html(caps.get(1)?.as_str()));
        }
    }
    None
}

fn episode_link(html: &str, episode: u32) -> Option<String> {
    let re = Regex::new(r##"(?is)<a href="([^"]+)">\s*<span>(?:Episodio|Capitulo|Capítulo)\s*(\d+)</span>\s*</a>"##).ok()?;
    for caps in re.captures_iter(html) {
        let n: u32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        if n == episode {
            return Some(unescape_html(caps.get(1)?.as_str()));
        }
    }
    None
}

fn lang_label(code: &str) -> String {
    match code.to_lowercase().as_str() {
        "latino" => "Latino".to_string(),
        "de" | "castellano" | "es" => "Spanish".to_string(),
        "subtitulado" | "sub" => "Spanish sub".to_string(),
        "vo" => "Original".to_string(),
        _ => "Original".to_string(),
    }
}

/// `<li class="streamer">` blocks -> (embed_url, label); the embed URL is base64 in `data-url="/streamer/<b64>"`.
fn streamers(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for caps in all_captures(r##"(?i)<li class="streamer">([\s\S]*?)</li>"##, html) {
        let block = caps.get(1).map(|s| s.as_str()).unwrap_or("");
        let Some(b64) = first_capture(r##"(?i)data-url="/streamer/([^"]+)""##, block) else { continue };
        let Some(url) = b64_decode_str(&b64) else { continue };
        let url = unescape_html(url.trim());
        if !url.starts_with("http") {
            continue;
        }
        let code = first_capture(r##"(?i)/icon/([^.]+)\.png"##, block).unwrap_or_else(|| "vo".to_string());
        out.push((url, lang_label(&code)));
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
    if !meta.is_series() {
        return Vec::new();
    }
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let mut series_url: Option<String> = None;
    for t in titles.iter().take(2) {
        let url = format!("{HOST}/recherche?q={}", urlencode_plus(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else { continue };
        if res.status != 200 {
            continue;
        }
        let results = search_results(&res.text);
        if let Some(u) = pick_series(&results, t) {
            series_url = Some(u);
            break;
        }
    }
    let Some(series_url) = series_url else { return Vec::new() };
    let Some(series) = http_get(&client, &series_url, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
    if series.status != 200 {
        return Vec::new();
    }
    let Some(season_url) = season_link(&series.text, season.unwrap_or(1)) else { return Vec::new() };
    let Some(season_page) = http_get(&client, &season_url, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
    if season_page.status != 200 {
        return Vec::new();
    }
    let Some(ep_url) = episode_link(&season_page.text, episode.unwrap_or(1)) else { return Vec::new() };
    let Some(ep_page) = http_get(&client, &ep_url, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
    if ep_page.status != 200 {
        return Vec::new();
    }
    let streams = streamers(&ep_page.text);
    let tasks = streams.into_iter().take(6).map(|(embed, label)| {
        let client = client.clone();
        let referer = ep_url.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&referer)).await?;
            Some(resolved_from_direct("VerOnline", direct, &label, None, 79))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_and_lang_parsing() {
        let html = r##"<a href="https://www.veronline.tax/serie/breaking-bad-1" title="Breaking Bad" class="short-images-link">x</a>
        <a href="https://www.veronline.tax/serie/otra" title="Otra" class="short-images-link">y</a>"##;
        let r = search_results(html);
        assert_eq!(r.len(), 2);
        assert_eq!(pick_series(&r, "Breaking Bad").unwrap(), "https://www.veronline.tax/serie/breaking-bad-1");
        assert!(r[1].0.ends_with("/serie/otra"));
        assert_eq!(search_results("").len(), 0);
        let li = r##"<li class="streamer"><a data-url="/streamer/aHR0cHM6Ly92b2Uuc3gvZS9hYmM="><img src="/icon/latino.png"></a></li>
        <li class="streamer"><a data-url="/streamer/aHR0cHM6Ly9kb29kc3RyZWFtLmNvbS9lL3h5eg=="><img src="/icon/subtitulado.png"></a></li>"##;
        let s = streamers(li);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].0, "https://voe.sx/e/abc");
        assert_eq!(s[0].1, "Latino");
        assert_eq!(s[1].1, "Spanish sub");
    }

    #[test]
    fn season_and_episode_links() {
        let series = r##"<a href="https://www.veronline.tax/temporada/bb-1" class="short-images-link"><figure><figcaption>Temporada 1</figcaption></figure></a>
        <a href="https://www.veronline.tax/temporada/bb-2" class="short-images-link"><figure><figcaption>Temporada 2</figcaption></figure></a>"##;
        assert_eq!(season_link(series, 2).unwrap(), "https://www.veronline.tax/temporada/bb-2");
        assert!(season_link(series, 5).is_none());
        let season = r##"<a href="/ep/bb-1x1"><span>Episodio 1</span></a><a href="/ep/bb-1x2"><span>Capítulo 2</span></a>"##;
        assert_eq!(episode_link(season, 2).unwrap(), "/ep/bb-1x2");
        assert!(episode_link(season, 9).is_none());
    }
}
