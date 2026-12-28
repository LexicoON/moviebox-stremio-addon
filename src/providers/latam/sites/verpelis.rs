//! VerPelis (verpelis.gratis) scraper.
//! Ported from latinuvio-V2 `providers/verpelis.js` (verified live 2026-12-27).
//!
//! search  GET /search/<query>/                        -> <article> cards (href + alt/title)
//! series  GET /series/<slug>/ (season block `se-t ... >S</span>`, episode links)
//! page    `<li class="dooplayer_player_option" data-post data-type data-nume>`
//!         -> GET /wp-json/dooplayer/v2/<post>/<type>/<nume> -> {embed_url}
//! fallback: iframes (data-litespeed-src / src), skipping YouTube/ads.
//! Only `/search/<q>/` answers 200 (the `?s=` endpoint is Cloudflare-403).

use super::super::embeds::resolve_embed;
use super::super::http::{
    all_captures, fetch as http_get, fetch_with_headers, first_capture, quality_from_str,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use std::collections::HashSet;

const BASE: &str = "https://verpelis.gratis";

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn clean_title(title: &str) -> String {
    let stripped = Regex::new(r"\([^)]*\)|\[[^\]]*\]")
        .map(|r| r.replace_all(title, "").to_string())
        .unwrap_or_else(|_| title.to_string());
    let no_colon = stripped.split(':').next().unwrap_or(stripped.as_str());
    let spaced = no_colon.replace('-', " ").replace('_', " ");
    let filtered: String = spaced
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' { c } else { ' ' })
        .collect();
    filtered.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone)]
struct SearchItem {
    url: String,
    title: String,
    is_tv: bool,
}

fn parse_search(html: &str) -> Vec<SearchItem> {
    let mut out = Vec::new();
    let Ok(re) = Regex::new(
        r##"(?is)<article[^>]*>.*?<a href="([^"]+)".*?(?:alt="([^"]+)"|<h2 class="entry-title">([^<]+)</h2>)"##,
    ) else {
        return out;
    };
    for c in re.captures_iter(html) {
        let url = c.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        if url.is_empty() {
            continue;
        }
        let title = c
            .get(2)
            .or_else(|| c.get(3))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let is_tv = url.contains("/series/");
        out.push(SearchItem { url, title, is_tv });
    }
    out
}

fn pick_target<'a>(
    items: &'a [SearchItem],
    titles: &[String],
    is_series: bool,
) -> Option<&'a SearchItem> {
    let typed: Vec<&SearchItem> = items.iter().filter(|i| i.is_tv == is_series).collect();
    let cleaned: Vec<String> = titles
        .iter()
        .map(|t| clean_title(t).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for item in &typed {
        let rt = clean_title(&item.title).to_lowercase();
        if rt.is_empty() {
            continue;
        }
        for t in &cleaned {
            if rt.contains(t.as_str()) || t.contains(rt.as_str()) {
                return Some(item);
            }
        }
    }
    let mut best: Option<(&SearchItem, usize)> = None;
    for item in &typed {
        let rt = clean_title(&item.title).to_lowercase();
        let words: HashSet<&str> = rt
            .split(' ')
            .filter(|w| w.chars().count() > 3)
            .collect();
        let mut score = 0usize;
        for t in &cleaned {
            for w in t.split(' ').filter(|w| w.chars().count() > 3) {
                if words.contains(w) {
                    score += 2;
                }
            }
        }
        if score > 0 && best.as_ref().map(|b| score > b.1).unwrap_or(true) {
            best = Some((item, score));
        }
    }
    best.map(|(item, _)| item)
}

fn numerando_matches(numerando: &str, episode: u32) -> bool {
    let n = numerando.trim();
    let ep = episode.to_string();
    if n.ends_with(&format!("- {ep}")) || n.ends_with(&format!("-{ep}")) {
        return true;
    }
    if let Some(idx) = n.to_lowercase().find('x') {
        let rest = n[idx + 1..].trim();
        let trimmed = rest.trim_start_matches('0');
        let candidate = if trimmed.is_empty() { "0" } else { trimmed };
        if candidate.chars().all(|c| c.is_ascii_digit())
            && candidate.parse::<u32>().ok() == Some(episode)
        {
            return true;
        }
        if rest.parse::<u32>().ok() == Some(episode) {
            return true;
        }
    }
    false
}

fn parse_episode(html: &str, season: u32, episode: u32) -> Option<String> {
    let clean = Regex::new(r"[\n\r\t]|\s{2}")
        .ok()?
        .replace_all(html, "")
        .to_string();
    let block_pat = format!(
        r##"(?is)class=['"]se-t.*?['"]>{season}</span>(.*?)(?:</ul>|<div class=['"]se-q['"]|$)"##
    );
    let block = first_capture(&block_pat, &clean)?;
    let ep_re = Regex::new(
        r##"(?is)<div class=['"]numerando['"]>([^<]+)</div>.*?<a href=['"]([^'"]+)['"]"##,
    )
    .ok()?;
    for c in ep_re.captures_iter(&block) {
        let num = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let link = c.get(2).map(|m| m.as_str()).unwrap_or("");
        if numerando_matches(num, episode) && !link.is_empty() {
            return Some(link.to_string());
        }
    }
    None
}

#[derive(Debug, Clone)]
struct PlayerOption {
    post: String,
    nume: String,
    kind: String,
    lang: String,
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let pat = format!(r##"(?i){}\s*=\s*['"]([^'"]+)['"]"##, name);
    first_capture(&pat, tag)
}

fn parse_options(html: &str) -> Vec<PlayerOption> {
    let mut out = Vec::new();
    let Ok(re) = Regex::new(
        r##"(?is)<li[^>]*dooplay(?:er)?_player_option[^>]*>"##,
    ) else {
        return out;
    };
    let mut seen = HashSet::new();
    for m in re.find_iter(html) {
        let tag = m.as_str();
        let post = match attr(tag, "data-post") {
            Some(v) => v,
            None => continue,
        };
        let nume = match attr(tag, "data-nume") {
            Some(v) => v,
            None => continue,
        };
        let kind = match attr(tag, "data-type") {
            Some(v) => v,
            None => continue,
        };
        if nume.eq_ignore_ascii_case("trailer") || kind.eq_ignore_ascii_case("trailer") {
            continue;
        }
        let rest = &html[m.end()..];
        let end_rel = rest.find("</li>").unwrap_or(rest.len());
        let after: String = rest[..end_rel].chars().take(400).collect();
        let lower = format!("{tag}{after}").to_lowercase();
        let lang = if lower.contains("lat.png")
            || lower.contains("latino")
            || lower.contains("mx.png")
        {
            "Lat"
        } else if lower.contains("es.png")
            || lower.contains("cas.png")
            || lower.contains("castellano")
            || lower.contains("español")
        {
            "Esp"
        } else if lower.contains("sub.png")
            || lower.contains("vose")
            || lower.contains("subtitulado")
        {
            "Sub"
        } else {
            "Lat"
        };
        let key = format!("{post}|{kind}|{nume}");
        if seen.insert(key) {
            out.push(PlayerOption {
                post,
                nume,
                kind,
                lang: lang.to_string(),
            });
        }
    }
    out
}

fn lang_label(lang: &str) -> String {
    match lang {
        "Esp" => "Spanish".to_string(),
        "Sub" => "Spanish sub".to_string(),
        _ => "Latino".to_string(),
    }
}

fn normalize_embed(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    if s.starts_with('<') {
        s = first_capture(r##"(?is)src=['"]([^'"]+)['"]"##, &s)?;
    }
    if s.starts_with("//") {
        s = format!("https:{s}");
    }
    if s.starts_with("http") {
        Some(s)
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
    let mut target: Option<SearchItem> = None;
    for title in titles.iter().take(2) {
        if title.trim().is_empty() {
            continue;
        }
        let search_url = format!("{BASE}/search/{}/", urlencode(title.trim()));
        let Some(res) = http_get(&client, &search_url, Some(&format!("{BASE}/")), 5000).await
        else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let items = parse_search(&res.text);
        if items.is_empty() {
            continue;
        }
        if let Some(found) = pick_target(&items, &titles, meta.is_series()) {
            target = Some(found.clone());
            break;
        }
    }
    let Some(target) = target else {
        return Vec::new();
    };
    let mut page_url = target.url.clone();
    if meta.is_series() {
        if let Some(res) = http_get(&client, &page_url, Some(&format!("{BASE}/")), 5000).await {
            if res.status == 200 {
                if let Some(ep_url) =
                    parse_episode(&res.text, season.unwrap_or(1), episode.unwrap_or(1))
                {
                    page_url = ep_url;
                }
            }
        }
    }
    let Some(page) = http_get(&client, &page_url, Some(&format!("{BASE}/")), 5000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let options = parse_options(&page.text);
    if !options.is_empty() {
        for opt in options.into_iter().take(6) {
            let api_url = format!(
                "{BASE}/wp-json/dooplayer/v2/{}/{}/{}",
                urlencode(&opt.post),
                urlencode(&opt.kind),
                urlencode(&opt.nume)
            );
            let headers = [
                ("Accept", "application/json, text/plain, */*"),
                ("Referer", page_url.as_str()),
            ];
            let Some(res) = fetch_with_headers(&client, &api_url, &headers, 4000).await else {
                continue;
            };
            if res.status < 200 || res.status >= 300 {
                continue;
            }
            let Ok(json) = serde_json::from_str::<serde_json::Value>(&res.text) else {
                continue;
            };
            let Some(embed_raw) = json.get("embed_url").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(embed) = normalize_embed(embed_raw) else {
                continue;
            };
            let label = lang_label(&opt.lang);
            if let Some(direct) = resolve_embed(&client, &embed, Some(&page_url)).await {
                let q = quality_from_str(&embed).or_else(|| quality_from_str(&page.text));
                out.push(resolved_from_direct("VerPelis", direct, &label, q, 77));
            }
        }
    } else {
        let lower_page = page.text.to_lowercase();
        let default_label = if lower_page.contains("idioma: español")
            || lower_page.contains("español castellano")
        {
            "Spanish"
        } else {
            "Latino"
        };
        let mut seen = HashSet::new();
        for caps in all_captures(
            r##"(?is)<iframe[^>]*?(?:data-litespeed-src|src)="([^"]+)""##,
            &page.text,
        ) {
            let raw = caps.get(1).cloned().unwrap_or_default();
            let lower = raw.to_lowercase();
            if lower.contains("youtube.") || lower.contains("youtu.be") || lower.contains("amazon-adsystem") {
                continue;
            }
            let Some(embed) = normalize_embed(&raw) else {
                continue;
            };
            if !seen.insert(embed.clone()) {
                continue;
            }
            if let Some(direct) = resolve_embed(&client, &embed, Some(&page_url)).await {
                let q = quality_from_str(&embed).or_else(|| quality_from_str(&page.text));
                out.push(resolved_from_direct("VerPelis", direct, default_label, q, 77));
            }
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_and_picks_target() {
        let html = r##"<article><div class="image"><a href="https://verpelis.gratis/peliculas/rapidos-y-furiosos-8/"><img src="x.jpg" alt="Rápidos y Furiosos 8" /></a></div><div class="details"><div class="title"><a href="https://verpelis.gratis/peliculas/rapidos-y-furiosos-8/">Rápidos y Furiosos 8</a></div></div></article>
        <article><div class="image"><a href="https://verpelis.gratis/series/otra-serie/"><img src="y.jpg" alt="Otra Serie" /></a></div></article>"##;
        let items = parse_search(html);
        assert_eq!(items.len(), 2);
        assert!(!items[0].is_tv);
        assert!(items[1].is_tv);
        assert_eq!(items[0].title, "Rápidos y Furiosos 8");
        let picked = pick_target(&items, &["Rápidos y Furiosos 8".to_string()], false).unwrap();
        assert!(picked.url.contains("rapidos-y-furiosos-8"));
        let picked_tv = pick_target(&items, &["Otra Serie".to_string()], true).unwrap();
        assert!(picked_tv.url.contains("/series/"));
    }

    #[test]
    fn parses_player_options_and_episode_links() {
        let html = r##"<ul id="playeroptionsul"><li class='dooplayer_player_option' data-post='10082' data-type='movie' data-nume='trailer'><span>Ver trailer</span></li>
        <li class='dooplayer_player_option' data-post='10082' data-type='movie' data-nume='1'><span class='title'>Online</span><span class='flag'><img src='lat.png'></span></li>
        <li class='dooplayer_player_option' data-post='10082' data-type='movie' data-nume='2'><span class='flag'>Castellano</span></li></ul>"##;
        let opts = parse_options(html);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].nume, "1");
        assert_eq!(opts[0].lang, "Lat");
        assert_eq!(opts[1].lang, "Esp");

        let series = r##"<div class="se-c"><span class="se-t">1</span><ul class="episodios"><li><div class="numerando">1 - 2</div><div class="episodiotitle"><a href="https://verpelis.gratis/series/x/temporada-1-capitulo-2/">Ep 2</a></div></li></ul></div>"##;
        let ep = parse_episode(series, 1, 2).unwrap();
        assert!(ep.contains("temporada-1-capitulo-2"));
    }
}
