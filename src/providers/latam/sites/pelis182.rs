//! Pelis182 (pelis182.net) scraper.
//! Ported from latinuvio-V2 `providers/pelis182.js` (selectors verified live 2026-12-27).
//!
//! search  GET /?s=<q>                 -> <article class="p182-card"> with aria-label/title/alt + href
//! movie   content page                -> <iframe src="https://paulinito.com/player/<id>/"> (player 403s without
//!                                        Referer pelis182.net, so it is resolved here with the site referer)
//! tv      /<slug>-temporada-N/ page   -> <button data-iframe="&lt;iframe src=...&gt;" data-episode-label="T1X2">
//!                                        legacy layout: id="tab-...-t1x2" + <iframe src="...">
//!
//! Embed hosts (streamwish/vidhide/filemoon/voe/doodstream/streamtape mirrors) go through the shared resolver.

use super::super::embeds::{resolve_embed, DirectLink};
use super::super::http::{all_captures, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://pelis182.net";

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

/// Token-coverage title score (0..100), same rules as pelis182.js `titleScore`.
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

fn clean_result_title(raw: &str) -> String {
    let t = unescape_html(raw);
    let t = t.replace("Póster de ", "");
    let re = Regex::new(r##"(?i)(?:Temporada\s*\d+|Todas las Temporadas)"##).unwrap();
    let t = re.replace_all(&t, "");
    t.trim().trim_matches(|c: char| c == '-' || c == ':' || c == '|' || c.is_whitespace()).to_string()
}

fn search_hits(html: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in all_captures(r##"(?i)<article[^>]*>([\s\S]*?)</article>"##, html) {
        let block = caps.get(1).map(|s| s.as_str()).unwrap_or("");
        let Some(href) = first_capture(r##"(?i)href="([^"]+)""##, block) else { continue };
        let mut url = unescape_html(&href);
        if url.starts_with('/') {
            url = format!("{HOST}{url}");
        }
        if !url.starts_with("http") || !seen.insert(url.clone()) {
            continue;
        }
        let title = first_capture(r##"(?i)title="([^"]+)""##, block)
            .or_else(|| first_capture(r##"(?i)aria-label="([^"]+)""##, block))
            .or_else(|| first_capture(r##"(?i)alt="([^"]+)""##, block))
            .unwrap_or_default();
        let lower = url.to_lowercase();
        let is_tv = lower.contains("-temporada-") || lower.contains("-temporadas") || lower.contains("/serie/");
        out.push(Hit { url, title: clean_result_title(&title), is_tv });
    }
    out
}

fn pick_best(hits: Vec<Hit>, titles: &[String], is_tv: bool) -> Option<Hit> {
    let mut best: Option<(u32, Hit)> = None;
    for h in hits {
        if h.is_tv != is_tv {
            continue;
        }
        let max = titles.iter().map(|t| title_score(&h.title, t)).max().unwrap_or(0);
        if best.as_ref().map(|(s, _)| max > *s).unwrap_or(true) {
            best = Some((max, h));
        }
    }
    best.filter(|(s, _)| *s >= 60).map(|(_, h)| h)
}

/// All non-youtube iframe `src` values found in a page (unescaped, protocol fixed).
fn iframes(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for caps in all_captures(r##"(?i)<iframe[^>]*\bsrc="([^"]+)""##, html) {
        let mut u = unescape_html(caps.get(1).map(|s| s.as_str()).unwrap_or(""));
        if u.starts_with("//") {
            u = format!("https:{u}");
        }
        let l = u.to_lowercase();
        if u.is_empty() || l.contains("youtube.com") || l.contains("youtu.be") || l.contains("googletagmanager") {
            continue;
        }
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// Embeds for a series page: the new player uses `<button data-iframe="<iframe ...>" data-episode-label="T1X2">`.
fn episode_embeds(html: &str, season: u32, episode: u32) -> Vec<String> {
    let want = format!("T{season}X{episode}");
    let btn_re = Regex::new(r##"(?i)<button[^>]*>[\s\S]{0,600}?</button>"##).unwrap();
    let attr_iframe = Regex::new(r##"(?is)data-iframe="([^"]+)""##).unwrap();
    let attr_label = Regex::new(r##"(?i)data-episode-label="([^"]+)""##).unwrap();
    for caps in btn_re.captures_iter(html) {
        let tag = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let Some(raw) = attr_iframe.captures(tag).and_then(|c| c.get(1)) else { continue };
        let label = attr_label.captures(tag).and_then(|c| c.get(1)).map(|m| m.as_str()).unwrap_or("");
        if label.trim().eq_ignore_ascii_case(&want) {
            let decoded = unescape_html(raw.as_str());
            let srcs = iframes(&decoded);
            if !srcs.is_empty() {
                return srcs;
            }
        }
    }
    // Legacy layout: id="tab-<...>-t1x2"><iframe src="...">
    let legacy = format!(r##"(?i)id="tab-[^"]*-t{season}x{episode}"[^>]*>\s*<iframe[^>]*src="([^"]+)""##);
    if let Some(src) = first_capture(&legacy, html) {
        let mut u = unescape_html(&src);
        if u.starts_with("//") {
            u = format!("https:{u}");
        }
        return vec![u];
    }
    // Last resort (old layout): Nth iframe holds the Nth episode.
    let all = iframes(html);
    let idx = episode.saturating_sub(1) as usize;
    all.get(idx).cloned().map(|u| vec![u]).unwrap_or_default()
}

/// Pelis182's own player (paulinito.com) answers 403 unless the Referer is the site itself.
async fn resolve_own_player(client: &reqwest::Client, embed: &str) -> Option<DirectLink> {
    let res = http_get(&client, embed, Some(&format!("{HOST}/")), 6000).await?;
    if res.status != 200 {
        return None;
    }
    let url = first_capture(r##"(?i)https?://[^"'\s<>\\]+\.m3u8[^"'\s<>\\]*"##, &res.text)
        .or_else(|| first_capture(r##"(?i)(?:file|source)\s*[:=]\s*["']([^"']+\.m3u8[^"']*)["']"##, &res.text))?;
    let is_paulinito = embed.to_lowercase().contains("paulinito");
    Some(DirectLink {
        url: url.replace("\\/", "/"),
        is_hls: true,
        referer: Some(if is_paulinito { "https://paulinito.com/".to_string() } else { format!("{HOST}/") }),
        user_agent: None,
        cookie: None, extra_headers: vec![], })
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
        if res.status == 200 && res.text.contains("<article") {
            hits = search_hits(&res.text);
            if !hits.is_empty() {
                break;
            }
        }
    }
    let Some(best) = pick_best(hits, &titles, meta.is_series()) else { return Vec::new() };
    let Some(page) = http_get(&client, &best.url, Some(&format!("{HOST}/")), 6000).await else { return Vec::new() };
    if page.status != 200 {
        return Vec::new();
    }
    let embeds = if meta.is_series() {
        episode_embeds(&page.text, season.unwrap_or(1), episode.unwrap_or(1))
    } else {
        iframes(&page.text)
    };

    let mut out = Vec::new();
    for embed in embeds.into_iter().take(5) {
        let quality = quality_from_str(&embed).or_else(|| quality_from_str(&page.text));
        let direct = match resolve_embed(&client, &embed, Some(&best.url)).await {
            Some(d) => Some(d),
            None => {
                let l = embed.to_lowercase();
                if l.contains("paulinito") || l.contains("barmonrey") || l.contains("pelis182") {
                    resolve_own_player(client, &embed).await
                } else {
                    None
                }
            }
        };
        if let Some(direct) = direct {
            out.push(resolved_from_direct("Pelis182", direct, "Latino", quality, 76));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_hits_from_cards() {
        let html = r##"<article class="p182-card">
            <a href="https://pelis182.net/breaking-bad-todas-las-temporadas/" aria-label="Breaking Bad - Todas las Temporadas">
              <img alt="Póster de Breaking Bad - Todas las Temporadas" src="x.jpg"></a></article>
        <article class="p182-card"><a href="/avatar-el-camino-del-agua/" aria-label="Avatar: El camino del agua">
              <img alt="Póster de Avatar: El camino del agua"></a></article>"##;
        let hits = search_hits(html);
        assert_eq!(hits.len(), 2);
        assert!(hits[0].is_tv);
        assert_eq!(hits[0].title, "Breaking Bad");
        assert!(!hits[1].is_tv);
        assert_eq!(hits[1].url, "https://pelis182.net/avatar-el-camino-del-agua/");
    }

    #[test]
    fn episode_embeds_new_and_legacy() {
        let html = r##"<button type="button" class="server-button is-active" data-iframe="&lt;iframe src=&quot;https://ok.ru/videoembed/111?nochat=1&quot;&gt;&lt;/iframe&gt;" data-episode-label="T1X1" data-pending="false"></button>
        <button type="button" class="server-button" data-iframe="&lt;iframe src=&quot;https://ok.ru/videoembed/222?nochat=1&quot;&gt;&lt;/iframe&gt;" data-episode-label="T1X2" data-pending="false"></button>"##;
        let e = episode_embeds(html, 1, 2);
        assert_eq!(e, vec!["https://ok.ru/videoembed/222?nochat=1".to_string()]);
        let legacy = r##"<div id="tab-abc-t2x3"><iframe src="https://voe.sx/e/xyz"></iframe></div>"##;
        assert_eq!(episode_embeds(legacy, 2, 3), vec!["https://voe.sx/e/xyz".to_string()]);
    }

    #[test]
    fn scores_title_tokens() {
        assert_eq!(title_score("Avatar: El camino del agua", "Avatar: El camino del agua"), 100);
        assert!(title_score("El Camino: Una película de Breaking Bad (2019)", "El Camino: Una película de Breaking Bad") >= 60);
        assert_eq!(title_score("Otra cosa", "Breaking Bad"), 0);
    }
}
