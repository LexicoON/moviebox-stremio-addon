//! PelisForte (www2.pelisforte.se) scraper.
//! Ported from alfa-addon `channels/pelisforte.py` and yuzono/anime-extensions
//! `PelisForte.kt` (rewrite for the 2026-12 AniSource layout). Selectors verified live 2026-12-28.
//!
//! search  GET /page/1?s=<q>  -> <li id="post-N"> <h2 class="entry-title">T</h2> ... <a class="lnk-blk" href="/pelicula/...">
//! movie   GET /pelicula/<slug> -> <a href="#options-N"> ... <span class="server">Byse -Español Latino</span>
//!         and <div id="options-N"> <iframe src|data-src="https://mp4.nu/?h=...">
//! player  GET https://mp4.nu/r.php?h=<h> (no redirects, Referer=page) -> 302 Location: <real embed>
//!         -> shared embed resolver. (Byse's SPA player needs JS/PoW and is not resolved here.)
//! The site is movie-only today.

use super::super::embeds::resolve_embed;
use super::super::http::{
    fetch as http_get, norm_title, quality_from_str, unescape_html, BROWSER_UA,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://www2.pelisforte.se";

struct Hit {
    url: String,
    title: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn tokens(s: &str) -> Vec<String> {
    norm_title(s)
        .split_whitespace()
        .map(|t| t.to_string())
        .collect()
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
    let common = c.iter().filter(|t| q.contains(t)).count();
    let cover_q = common as f64 / q.len() as f64;
    let cover_c = common as f64 / c.len() as f64;
    if cover_q >= 0.75 && cover_c >= 0.5 {
        (70.0 + 30.0 * cover_q) as u32
    } else if cover_q >= 0.9 {
        (60.0 + 30.0 * cover_q) as u32
    } else if cover_q >= 0.6 && cover_c >= 0.8 {
        (50.0 + 30.0 * cover_q) as u32
    } else {
        0
    }
}

fn search_hits(html: &str) -> Vec<Hit> {
    let re = Regex::new(
        r##"(?s)<li id="post-\d+"[\s\S]{0,6000}?<h2 class="entry-title">([^<]*)</h2>[\s\S]{0,3000}?<a href="([^"]+)" class="lnk-blk""##,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in re.captures_iter(html) {
        let title = unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or("").trim());
        let href = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        if href.is_empty() || href.contains("/serie/") || !seen.insert(href.clone()) {
            continue;
        }
        let url = if href.starts_with("http") {
            href
        } else {
            format!("{HOST}{href}")
        };
        out.push(Hit { url, title });
    }
    out
}

fn pick_best(hits: Vec<Hit>, titles: &[String]) -> Option<Hit> {
    let mut ranked: Vec<(u32, Hit)> = hits
        .into_iter()
        .map(|h| {
            let sc = titles
                .iter()
                .map(|t| title_score(&h.title, t))
                .max()
                .unwrap_or(0);
            (sc, h)
        })
        .collect();
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    let (score, best) = ranked.remove(0);
    if score == 0 {
        return None;
    }
    Some(best)
}

fn lang_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("espa") {
        "Spanish".to_string()
    } else if l.contains("sub") {
        "Spanish sub".to_string()
    } else {
        "Latino".to_string()
    }
}

/// `(label, iframe_url)` pairs from a movie page.
fn parse_player_options(html: &str) -> Vec<(String, String)> {
    let mut labels: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(anchor_re) = Regex::new(
        r##"(?s)href="#options-(\d+)"[\s\S]{0,400}?<span class="server">([\s\S]*?)</span>"##,
    ) {
        for caps in anchor_re.captures_iter(html) {
            let idx = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let clean: String = unescape_html(raw)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            // "Byse -Español Latino" -> language is everything after the first '-'
            let lang = clean
                .split_once('-')
                .map(|(_, l)| l.trim().to_string())
                .unwrap_or_else(|| "Latino".to_string());
            labels.insert(idx, lang_label(&lang));
        }
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(block_re) = Regex::new(
        r##"(?s)id="options-(\d+)"[\s\S]{0,1800}?<iframe[^>]+(?:data-src|src)="([^"]+)""##,
    ) {
        for caps in block_re.captures_iter(html) {
            let idx = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let src = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or(""))
                .trim()
                .to_string();
            if !src.starts_with("http") || !seen.insert(src.clone()) {
                continue;
            }
            let label = labels
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| "Latino".to_string());
            out.push((label, src));
        }
    }
    // Language order: Latino, Spanish, Spanish sub.
    out.sort_by_key(|(label, _)| match label.as_str() {
        "Latino" => 0,
        "Spanish" => 1,
        _ => 2,
    });
    out
}

/// mp4.nu player URL (`https://mp4.nu/?h=...`) -> the redirect endpoint `https://mp4.nu/r.php?h=...`.
fn redirect_endpoint(player_url: &str) -> Option<String> {
    let mut u = url::Url::parse(player_url).ok()?;
    u.set_path("/r.php");
    Some(u.to_string())
}

fn label_from_server(raw: &str) -> String {
    raw.split_once('-')
        .map(|(_, l)| lang_label(l))
        .unwrap_or_else(|| "Latino".to_string())
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    _season: Option<u32>,
    _episode: Option<u32>,
) -> Vec<ResolvedStream> {
    if meta.is_series() {
        // Current site only lists movies.
        return Vec::new();
    }
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let mut hits: Vec<Hit> = Vec::new();
    for t in &titles {
        if t.trim().is_empty() {
            continue;
        }
        let url = format!("{HOST}/page/1?s={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5500).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        hits = search_hits(&res.text);
        if !hits.is_empty() {
            break;
        }
    }
    let Some(best) = pick_best(hits, &titles) else {
        return Vec::new();
    };
    let Some(page) = http_get(&client, &best.url, Some(&format!("{HOST}/")), 5500).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let options = parse_player_options(&page.text);
    if options.is_empty() {
        return Vec::new();
    }
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| client.clone());
    let tasks = options.into_iter().take(5).map(|(label, player_url)| {
        let client = client.clone();
        let no_redirect = no_redirect.clone();
        let page_url = best.url.clone();
        async move {
            let endpoint = redirect_endpoint(&player_url).unwrap_or(player_url.clone());
            let embed = match no_redirect
                .get(&endpoint)
                .timeout(std::time::Duration::from_millis(4500))
                .header("User-Agent", BROWSER_UA)
                .header("Referer", page_url.as_str())
                .send()
                .await
            {
                Ok(resp) => resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string())
                    .unwrap_or(endpoint.clone()),
                Err(_) => return None,
            };
            if embed.to_lowercase().contains("mp4.nu") {
                return None;
            }
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or(Some(720));
            Some(resolved_from_direct("PelisForte", direct, &label, q, 71))
        }
    });
    futures_util::future::join_all(tasks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_HTML: &str = r##"<div id="movies-a"><ul class="post-lst rw sm">
    <li id="post-14576" class="post-14576 movies type-movies">
        <article class="post dfx fcl movies">
            <header class="entry-header"><h2 class="entry-title">Matrix 4: Resurrecciones</h2></header>
            <div class="post-thumbnail or-1"><figure><img src="x.jpg"></figure></div>
            <a href="https://www2.pelisforte.se/pelicula/matrix-4-resurrecciones-2021-1711100326" class="lnk-blk"></a>
        </article>
    </li>
    <li id="post-9" class="post-9 movies"><article class="post">
        <h2 class="entry-title">Matrix</h2>
        <a href="https://www2.pelisforte.se/pelicula/matrix-1-1999-1640847890" class="lnk-blk"></a>
    </article></li></ul></div>"##;

    const MOVIE_HTML: &str = r##"<div class="lrt active"><ul class="aa-tbs aa-tbs-video"><li>
        <a class="btn on" href="#options-0">OPCIÓN <span>1</span>
            <span class="server">Byse                                                                        -Español Latino                                                                    </span>
        </a></li></ul></div>
    <div class="lrt "><ul class="aa-tbs aa-tbs-video"><li>
        <a class="btn" href="#options-1">OPCIÓN <span>2</span>
            <span class="server">Doodstream -Castellano</span></a></li></ul></div>
    <div id="options-0" class="video aa-tb hdd on">
        <iframe src="https://mp4.nu/?h=AAA111" data-src="https://mp4.nu/?h=AAA111" frameborder="0"></iframe>
    </div>
    <div id="options-1" class="video aa-tb hdd">
        <iframe src="https://mp4.nu/?h=BBB222" frameborder="0"></iframe>
    </div>"##;

    #[test]
    fn search_and_pick() {
        let hits = search_hits(SEARCH_HTML);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Matrix 4: Resurrecciones");
        assert_eq!(
            hits[0].url,
            "https://www2.pelisforte.se/pelicula/matrix-4-resurrecciones-2021-1711100326"
        );
        let best = pick_best(hits, &["Matrix".to_string()]).unwrap();
        assert!(best.url.contains("matrix-1-1999"));
        assert!(pick_best(search_hits(SEARCH_HTML), &["Interestelar".to_string()]).is_none());
    }

    #[test]
    fn player_options_with_language() {
        let opts = parse_player_options(MOVIE_HTML);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].0, "Latino");
        assert_eq!(opts[0].1, "https://mp4.nu/?h=AAA111");
        assert_eq!(opts[1].0, "Spanish");
        assert_eq!(opts[1].1, "https://mp4.nu/?h=BBB222");
        assert_eq!(label_from_server("Byse -Subtitulado"), "Spanish sub");
        assert_eq!(
            redirect_endpoint("https://mp4.nu/?h=YUNU").as_deref(),
            Some("https://mp4.nu/r.php?h=YUNU")
        );
    }
}
