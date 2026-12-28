//! JKAnime (jkanime.net) scraper.
//! Ported from Pigamer37 `routes/jkanime.js` and latinuvio-V2 `providers/jkanime.js`.
//!
//! search   GET /buscar/<q>            -> div.anime__item blocks (href + h5 title)
//! episode  GET /<slug>/<ep>           -> <script> var servers = [{"remote":"<base64>","lang":1,...},...]
//!          fallback /<slug>/pelicula (movies)

use super::super::embeds::resolve_embed;
use super::super::http::{all_captures, b64_decode_str, fetch as http_get, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;

const HOST: &str = "https://jkanime.net";

struct Candidate {
    url: String,
    slug: String,
    title: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Embed {
    url: String,
    lang: u8,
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
    let Ok(re) = Regex::new(r##"(?is)href="([^"]+)""##) else { return out };
    let Ok(h5_re) = Regex::new(r##"(?is)<h5[^>]*>([\s\S]*?)</h5>"##) else { return out };
    for part in html.split(r##"<div class="anime__item">"##).skip(1) {
        let cut = part.len().min(4000);
        let block = &part[..cut];
        let Some(h) = re.captures(block) else { continue };
        let mut href = h.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
        if href.is_empty() || href.contains("#") {
            continue;
        }
        if href.starts_with('/') {
            href = format!("{HOST}{href}");
        }
        if !href.starts_with("http") {
            continue;
        }
        let href_norm = href.trim_end_matches('/').to_string();
        let Some(t) = h5_re.captures(block) else { continue };
        let title = text_of(t.get(1).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let slug = href_norm.rsplit('/').next().unwrap_or("").to_string();
        if slug.is_empty() || !seen.insert(href_norm.clone()) {
            continue;
        }
        out.push(Candidate { url: href_norm, slug, title });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String]) -> Option<usize> {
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
        if score >= 40 && best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, i));
        }
    }
    if let Some((_, i)) = best {
        Some(i)
    } else if cands.is_empty() {
        None
    } else {
        Some(0)
    }
}

fn parse_servers(html: &str) -> Vec<Embed> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)var\s+servers\s*=\s*(\[[\s\S]*?\]);"##) else {
        return out;
    };
    let Some(c) = re.captures(html) else { return out };
    let raw = c.get(1).map(|m| m.as_str()).unwrap_or("");
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return out };
    let Some(arr) = v.as_array() else { return out };
    for s in arr {
        let remote = s.get("remote").and_then(|x| x.as_str()).unwrap_or("");
        let lang = s.get("lang").and_then(|x| x.as_u64()).unwrap_or(1) as u8;
        let Some(dec) = b64_decode_str(remote) else { continue };
        let url = dec.trim().replace("mega.nz/embed#!", "mega.nz/embed/");
        if url.starts_with("http") && seen.insert(url.clone()) {
            out.push(Embed { url, lang });
        }
    }
    out
}

fn label_for(lang: u8, hint: &str) -> String {
    let h = hint.to_lowercase();
    if lang == 3 || h.contains("latino") || h.contains("castellano") {
        "Latino".to_string()
    } else if lang == 2 {
        "Spanish".to_string()
    } else {
        "Spanish sub".to_string()
    }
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

    let mut anime: Option<Candidate> = None;
    for t in &titles {
        let url = format!("{HOST}/buscar/{}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let cands = parse_search(&res.text);
        if let Some(i) = pick(&cands, &titles) {
            anime = Some(Candidate {
                url: cands[i].url.clone(),
                slug: cands[i].slug.clone(),
                title: cands[i].title.clone(),
            });
            break;
        }
    }
    let Some(anime) = anime else { return Vec::new() };

    let mut page: Option<(String, String)> = None;
    let mut urls = vec![format!("{}/{}", anime.url, ep)];
    if !meta.is_series() {
        urls.push(format!("{}/pelicula", anime.url));
    }
    for u in urls {
        if let Some(r) = http_get(&client, &u, Some(&format!("{HOST}/")), 5000).await {
            if r.status == 200 {
                page = Some((u, r.text));
                break;
            }
        }
    }
    let Some((page_url, html)) = page else { return Vec::new() };

    let embeds: Vec<Embed> = parse_servers(&html)
        .into_iter()
        .filter(|e| !e.url.contains("mega.nz") && !e.url.contains("mega.co"))
        .take(6)
        .collect();
    if embeds.is_empty() {
        return Vec::new();
    }
    let hint = format!("{} {}", anime.title, anime.slug);

    let futs = embeds.into_iter().map(|e| {
        let client = client.clone();
        let referer = page_url.clone();
        let hint = hint.clone();
        async move {
            let label = label_for(e.lang, &hint);
            let direct = resolve_embed(&client, &e.url, Some(&referer)).await?;
            Some((direct, label, e.url))
        }
    });
    let results = futures_util::future::join_all(futs).await;
    let mut out = Vec::new();
    for r in results.into_iter().flatten() {
        let (direct, label, embed_url) = r;
        let q = quality_from_str(&embed_url).or_else(|| quality_from_str(&html));
        out.push(resolved_from_direct("JKAnime", direct, &label, q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_fixture() {
        let html = r##"<div class="row page_directorio">
            <div class="col-lg-2"><div class="anime__item">
                <a href="https://jkanime.net/naruto/"><div class="anime__item__pic" data-setbg="x.jpg"></div></a>
                <div class="anime__item__text"><ul><li class="anime">Serie</li></ul>
                <h5><a href="https://jkanime.net/naruto/">Naruto</a></h5></div>
            </div></div>
            <div class="col-lg-2"><div class="anime__item">
                <a href="https://jkanime.net/boruto/"><div class="anime__item__pic"></div></a>
                <div class="anime__item__text"><h5><a href="https://jkanime.net/boruto/">Boruto</a></h5></div>
            </div></div>
        </div>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].slug, "naruto");
        assert_eq!(c[0].title, "Naruto");
        let i = pick(&c, &["Naruto".to_string()]).unwrap();
        assert_eq!(i, 0);
    }

    #[test]
    fn parse_servers_fixture() {
        // aHR0cHM6Ly92b2Uuc3gvZS9hYmM= = https://voe.sx/e/abc
        let html = r##"<script>var servers = [{"remote":"aHR0cHM6Ly92b2Uuc3gvZS9hYmM=","lang":1,"server":"Voe"},{"remote":"aHR0cHM6Ly9zdHJlYW13aXNoLnRvL2Uvenp6","lang":3,"server":"Streamwish"}];</script>"##;
        let s = parse_servers(html);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].url, "https://voe.sx/e/abc");
        assert_eq!(s[0].lang, 1);
        assert_eq!(s[1].lang, 3);
        assert_eq!(label_for(1, "Naruto"), "Spanish sub");
        assert_eq!(label_for(3, "Naruto"), "Latino");
        assert_eq!(label_for(1, "Naruto Latino"), "Latino");
    }

    #[test]
    fn b64_smoke() {
        assert_eq!(b64_decode_str("aHR0cHM6Ly9ldm9lLmRlL2UveA==").unwrap(), "https://evoe.de/e/x");
        let _ = all_captures(r##"href="([^"]+)""##, "<a href=\"x\">");
    }
}
