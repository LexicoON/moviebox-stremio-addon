//! DoramasYT (www.doramasyt.com) scraper.
//! Ported from scratch following the live site structure (verified 2026-12-28).
//!
//! search   GET /buscar?q=<q>                 -> /dorama/<slug> cards
//! series   GET /ver/<base>-episodio-<E>      (base = slug without trailing "-sub-espanol")
//!          -> buttons button.play-video[data-player="<tok>"][data-usa-api]
//!          -> GET /reproductor?video=<tok>&player=<name> -> iframe src (voe/filemoon/streamtape/...)
//! movie    page (/pelicula/<slug> or /dorama/<slug>) -> same button + reproductor flow.
//! The site truncates the data-player attribute ("eyJpdi...xxx"); the reproductor endpoint accepts it.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, slugify, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://www.doramasyt.com";

struct Candidate {
    url: String,
    slug: String,
    kind: String,
}

struct PlayerBtn {
    token: String,
    name: String,
    usa_api: bool,
}

fn parse_search(html: &str) -> Vec<Candidate> {
    let re = Regex::new(r##"href="(https://www\.doramasyt\.com/(dorama|pelicula)/([^"#?]+))""##).unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for c in re.captures_iter(html) {
        let url = c[1].to_string();
        if !seen.insert(url.clone()) {
            continue;
        }
        out.push(Candidate {
            url,
            slug: c[3].to_string(),
            kind: c[2].to_string(),
        });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String], is_series: bool) -> Option<usize> {
    let wanted_kind = if is_series { "dorama" } else { "pelicula" };
    let typed: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| c.kind == wanted_kind)
        .map(|(i, _)| i)
        .collect();
    let pool: Vec<usize> = if typed.is_empty() {
        cands.iter().enumerate().map(|(i, _)| i).collect()
    } else {
        typed
    };
    for t in titles {
        let wanted = slugify(t);
        if wanted.is_empty() {
            continue;
        }
        for &i in &pool {
            let hs = slugify(&cands[i].slug);
            if hs.contains(&wanted) || wanted.contains(&hs) {
                return Some(i);
            }
        }
    }
    pool.first().copied()
}

fn episode_url(slug: &str, _season: u32, episode: u32) -> String {
    let mut base = slug.to_string();
    if let Some(stripped) = base.strip_suffix("-sub-espanol") {
        base = stripped.to_string();
    }
    format!("{HOST}/ver/{base}-episodio-{episode}")
}

fn parse_buttons(html: &str) -> Vec<PlayerBtn> {
    let btn_re = Regex::new(r##"(?is)<button([^>]*play-video[^>]*)>([^<]*)</button>"##).unwrap();
    let tok_re = Regex::new(r##"data-player="([^"]+)""##).unwrap();
    let api_re = Regex::new(r##"data-usa-api="([^"]+)""##).unwrap();
    let mut out = Vec::new();
    for c in btn_re.captures_iter(html) {
        let attrs = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(tok) = tok_re.captures(attrs).map(|x| x[1].to_string()) else {
            continue;
        };
        if tok.is_empty() {
            continue;
        }
        let usa_api = api_re
            .captures(attrs)
            .map(|x| &x[1] == "1")
            .unwrap_or(false);
        let name = unescape_html(c.get(2).map(|m| m.as_str()).unwrap_or("").trim());
        out.push(PlayerBtn { token: tok, name, usa_api });
    }
    out
}

fn label_for_slug(slug: &str) -> &'static str {
    if slug.to_lowercase().contains("latino") {
        "Latino"
    } else {
        "Spanish sub"
    }
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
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

    let mut cands: Vec<Candidate> = Vec::new();
    for t in &titles {
        let url = format!("{HOST}/buscar?q={}", urlencode(t));
        if let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 6000).await {
            if res.status == 200 {
                cands = parse_search(&res.text);
                if !cands.is_empty() {
                    break;
                }
            }
        }
    }
    let Some(idx) = pick(&cands, &titles, meta.is_series()) else {
        return Vec::new();
    };
    let slug = cands[idx].slug.clone();
    let label = label_for_slug(&slug);

    let mut page_url = if meta.is_series() {
        episode_url(&slug, season.unwrap_or(1), episode.unwrap_or(1))
    } else {
        cands[idx].url.clone()
    };

    let mut page_text: Option<String> = None;
    for attempt in 0..2 {
        let Some(res) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 6000).await else {
            break;
        };
        if res.status != 200 {
            break;
        }
        if !parse_buttons(&res.text).is_empty() {
            page_text = Some(res.text);
            break;
        }
        // Fallback: movie page may link to /ver/<slug>
        if attempt == 0 && !meta.is_series() {
            if let Some(m) = Regex::new(r##"href="(https://www\.doramasyt\.com/ver/[^"#?]+)""##)
                .ok()
                .and_then(|re| re.captures(&res.text))
                .map(|c| c[1].to_string())
            {
                page_url = m;
                continue;
            }
        }
        break;
    }
    let Some(html) = page_text else { return Vec::new() };
    let buttons = parse_buttons(&html);
    if buttons.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for btn in buttons.into_iter().take(4) {
        if out.len() >= 6 {
            break;
        }
        let iframe_src: Option<String> = if btn.usa_api {
            let purl = format!(
                "{HOST}/reproductor?video={}&player={}",
                urlencode(&btn.token),
                urlencode(&btn.name)
            );
            match http_get(&client, &purl, Some(&page_url), 5000).await {
                Some(res) if res.status == 200 => Regex::new(r##"(?is)<iframe[^>]+src="([^"]+)""##)
                    .ok()
                    .and_then(|re| re.captures(&res.text))
                    .map(|c| unescape_html(&c[1])),
                _ => None,
            }
        } else if btn.token.starts_with("http") {
            Some(btn.token.clone())
        } else {
            None
        };
        let Some(src) = iframe_src else { continue };
        let low = src.to_lowercase();
        // file/storage hosts not playable via embed resolvers
        if low.contains("mega.nz") || low.contains("gofile.io") || low.contains("pixeldrain")
            || low.contains("savefiles") || low.contains("1fichier") || low.contains("drive.google")
        {
            continue;
        }
        if let Some(direct) = resolve_embed(&client, &src, Some(&page_url)).await {
            out.push(resolved_from_direct("DoramasYT", direct, label, None, 72));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_and_buttons() {
        let html = r##"<a href="https://www.doramasyt.com/dorama/amor-sin-variables-latino-sub-espanol"><img></a>
        <a href="https://www.doramasyt.com/dorama/otra-cosa-sub-espanol">x</a>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].slug, "amor-sin-variables-latino-sub-espanol");
        assert_eq!(pick(&c, &["Amor sin Variables".to_string()], true), Some(0));

        let ep = r##"<button class="play-video fs-6 nav-link" data-player="eyJpdi...IiJ9" data-usa-api="1">mega</button>
        <button class="play-video fs-6 nav-link" data-player="directurl" data-usa-api="0">voe</button>"##;
        let b = parse_buttons(ep);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].name, "mega");
        assert!(b[0].usa_api);
        assert!(!b[1].usa_api);
    }

    #[test]
    fn episode_url_strips_sub_espanol() {
        assert_eq!(
            episode_url("amor-sin-variables-latino-sub-espanol", 1, 5),
            "https://www.doramasyt.com/ver/amor-sin-variables-latino-episodio-5"
        );
        assert_eq!(label_for_slug("amor-sin-variables-latino-sub-espanol"), "Latino");
        assert_eq!(label_for_slug("big-bet-sub-espanol"), "Spanish sub");
    }
}
