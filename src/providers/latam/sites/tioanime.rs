//! TioAnime (tioanime.com) scraper.
//! Ported from Pigamer37 `routes/tioanime.js` and latinuvio-V2 `providers/tioanime.js`.
//!
//! search   GET /directorio?q=<q>&year=1950,2030&status=2&sort=recent
//!          -> <li> cards: href="/anime/<slug>", <h3> title, span.anime-type-peli
//! episode  GET /ver/<slug>-<ep>   -> <script> var videos = [["Name","https://embed",...],...]
//!          fallback /ver/<slug>

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, fetch as http_get, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;

const HOST: &str = "https://tioanime.com";

struct Candidate {
    slug: String,
    title: String,
    kind: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Embed {
    url: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn text_of(html: &str) -> String {
    let Ok(re) = Regex::new(r##"(?s)<[^>]+>"##) else { return String::new() };
    let plain = re.replace_all(html, " ");
    unescape_html(&plain).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_search(html: &str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(block_re) = Regex::new(r##"(?is)<li[^>]*>([\s\S]*?)</li>"##) else { return out };
    let Ok(href_re) = Regex::new(r##"href="/anime/([^"/?#]+)""##) else { return out };
    let Ok(h3_re) = Regex::new(r##"(?is)<h3[^>]*>([\s\S]*?)</h3>"##) else { return out };
    let Ok(type_re) = Regex::new(r##"(?is)<span[^>]*anime-type-peli[^>]*>([\s\S]*?)</span>"##) else {
        return out;
    };
    for c in block_re.captures_iter(html) {
        let block = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if !block.contains("/anime/") {
            continue;
        }
        let Some(h) = href_re.captures(block) else { continue };
        let slug = h.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        let title = h3_re
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .unwrap_or_else(|| slug.replace('-', " "));
        let kind = type_re
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .unwrap_or_default();
        out.push(Candidate { slug, title, kind });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String], is_series: bool) -> Option<usize> {
    let mut best: Option<(i32, usize)> = None;
    for (i, c) in cands.iter().enumerate() {
        let ct = norm_title(&c.title);
        let cs = norm_title(&c.slug);
        let mut score = 0i32;
        for t in titles {
            let nt = norm_title(t);
            if nt.is_empty() {
                continue;
            }
            if ct == nt || cs == nt {
                score = score.max(100);
            } else if ct.contains(&nt) || nt.contains(&ct) || cs.contains(&nt) {
                score = score.max(50);
            }
        }
        let kind = norm_title(&c.kind);
        let is_movie = kind.contains("pelicula") || kind.contains("especial");
        if is_series {
            if is_movie {
                score -= 20;
            } else {
                score += 10;
            }
        } else if kind.contains("pelicula") {
            score += 15;
        }
        if score >= 40 && best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, i));
        }
    }
    best.map(|(_, i)| i)
}

fn parse_videos(html: &str) -> Vec<Embed> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)var\s+videos\s*=\s*(\[\[[\s\S]*?\]\])"##) else {
        return out;
    };
    let Some(c) = re.captures(html) else { return out };
    let raw = c.get(1).map(|m| m.as_str()).unwrap_or("");
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return out };
    let Some(arr) = v.as_array() else { return out };
    for row in arr {
        let url = row.get(1).and_then(|x| x.as_str()).unwrap_or("");
        if url.starts_with("http") && seen.insert(url.to_string()) {
            out.push(Embed { url: url.to_string() });
        }
    }
    out
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    _season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let ep = episode.unwrap_or(1);

    let mut slug: Option<String> = None;
    for t in &titles {
        let url = format!(
            "{HOST}/directorio?q={}&year=1950%2C2030&status=2&sort=recent",
            urlencode(t)
        );
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let cands = parse_search(&res.text);
        if let Some(i) = pick(&cands, &titles, meta.is_series()) {
            slug = Some(cands[i].slug.clone());
            break;
        }
    }
    let Some(slug) = slug else { return Vec::new() };

    let mut page: Option<(String, String)> = None;
    for u in [format!("{HOST}/ver/{slug}-{ep}"), format!("{HOST}/ver/{slug}")] {
        if let Some(r) = http_get(&client, &u, Some(&format!("{HOST}/")), 5000).await {
            if r.status == 200 {
                page = Some((u, r.text));
                break;
            }
        }
    }
    let Some((page_url, html)) = page else { return Vec::new() };

    let embeds: Vec<Embed> = parse_videos(&html)
        .into_iter()
        .filter(|e| !e.url.contains("mega.nz") && !e.url.contains("mega.co"))
        .take(6)
        .collect();

    let futs = embeds.into_iter().map(|e| {
        let client = client.clone();
        let referer = page_url.clone();
        async move {
            let direct = resolve_embed(&client, &e.url, Some(&referer)).await?;
            Some((e, direct))
        }
    });
    let results = futures_util::future::join_all(futs).await;
    let mut out = Vec::new();
    for r in results.into_iter().flatten() {
        let (e, direct) = r;
        let q = quality_from_str(&e.url).or_else(|| quality_from_str(&html));
        out.push(resolved_from_direct("TioAnime", direct, "Spanish sub", q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_fixture() {
        let html = r##"<main><ul>
            <li><article class="anime"><a href="/anime/naruto"><div class="thumb"></div><h3 class="title">Naruto</h3></a></article></li>
            <li><article class="anime"><a href="/anime/naruto-shippuden"><div class="thumb"></div><h3 class="title">Naruto Shippuden</h3></a></article></li>
        </ul></main>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].slug, "naruto");
        assert_eq!(c[0].title, "Naruto");
        let i = pick(&c, &["Naruto Shippuden".to_string()], true).unwrap();
        assert_eq!(c[i].slug, "naruto-shippuden");
    }

    #[test]
    fn parse_videos_fixture() {
        let html = r##"<script>var videos = [["Mega","https:\/\/mega.nz\/embed\/x",0,0],["YourUpload","https:\/\/www.yourupload.com\/embed\/abc",0,0]];</script>"##;
        let v = parse_videos(html);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].url, "https://mega.nz/embed/x");
        assert_eq!(v[1].url, "https://www.yourupload.com/embed/abc");
        let _ = all_captures(r##"href="([^"]+)""##, "");
    }
}
