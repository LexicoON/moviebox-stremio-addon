//! AnimeAV1 (animeav1.com, SvelteKit) scraper.
//! Ported from latinuvio-V2 `providers/animeav1.js` and Pigamer37 `routes/animeav1.js`.
//!
//! search   GET /catalogo?search=<q>                 -> <article> cards (href="/media/<slug>", h3, type badge)
//! episode  GET /media/<slug>/<ep>/__data.json       -> SvelteKit devalue flat array (embeds SUB/DUB)
//!
//! Embeds come from `nodes[].data[0]` schema: {"media":1,"embeds":N} where data[N] is
//! {"SUB": idx, "DUB": idx}; each array entry points to {"server": idx, "url": idx}.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch_with_headers, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;

const HOST: &str = "https://animeav1.com";

struct Candidate {
    slug: String,
    title: String,
    kind: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Embed {
    url: String,
    label: String,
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
    let Ok(art_re) = Regex::new(r##"(?is)<article[^>]*>([\s\S]*?)</article>"##) else { return out };
    let Ok(href_re) = Regex::new(r##"href="/media/([^"/?#]+)""##) else { return out };
    let Ok(h3_re) = Regex::new(r##"(?is)<h3[^>]*>([\s\S]*?)</h3>"##) else { return out };
    let Ok(type_re) = Regex::new(r##"(?is)bg-line[^>]*>\s*([^<]+?)\s*<"##) else { return out };
    for c in art_re.captures_iter(html) {
        let block = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if !block.contains("/media/") {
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

/// Parses a SvelteKit devalue `data` array from an `__data.json` node.
fn parse_devalue(data: &[Value]) -> Vec<Embed> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(schema) = data.first().and_then(|x| x.as_object()) else { return out };
    let Some(embeds_idx) = schema.get("embeds").and_then(|x| x.as_u64()) else { return out };
    let Some(lang_obj) = data.get(embeds_idx as usize).and_then(|x| x.as_object()) else {
        return out;
    };
    for (lang, arr_idx) in lang_obj {
        let Some(arr_idx) = arr_idx.as_u64() else { continue };
        let Some(arr) = data.get(arr_idx as usize).and_then(|x| x.as_array()) else { continue };
        let label = if lang.eq_ignore_ascii_case("DUB") { "Latino" } else { "Spanish sub" };
        for entry in arr {
            let Some(si) = entry.as_u64() else { continue };
            let Some(obj) = data.get(si as usize).and_then(|x| x.as_object()) else { continue };
            let url = obj
                .get("url")
                .and_then(|x| x.as_u64())
                .and_then(|u| data.get(u as usize))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if url.starts_with("http") && seen.insert(url.to_string()) {
                out.push(Embed { url: url.to_string(), label: label.to_string() });
            }
        }
    }
    out
}

fn parse_data_json(v: &Value) -> Vec<Embed> {
    let Some(nodes) = v.get("nodes").and_then(|n| n.as_array()) else { return Vec::new() };
    for node in nodes {
        if let Some(data) = node.get("data").and_then(|d| d.as_array()) {
            let embeds = parse_devalue(data);
            if !embeds.is_empty() {
                return embeds;
            }
        }
    }
    Vec::new()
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
        let url = format!("{HOST}/catalogo?search={}", urlencode(t));
        let Some(res) = super::super::http::fetch(&client, &url, Some(&format!("{HOST}/")), 5000).await
        else {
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

    let data_url = format!("{HOST}/media/{slug}/{ep}/__data.json");
    let Some(res) = fetch_with_headers(
        client,
        &data_url,
        &[
            ("Accept", "application/json"),
            ("Referer", HOST),
            ("Accept-Language", "es-MX,es;q=0.9,en;q=0.8"),
        ],
        5000,
    )
    .await
    else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    let Ok(json) = serde_json::from_str::<Value>(&res.text) else { return Vec::new() };

    let embeds: Vec<Embed> = parse_data_json(&json)
        .into_iter()
        .filter(|e| !e.url.contains("mega.nz") && !e.url.contains("mega.co"))
        .take(6)
        .collect();
    let page_url = format!("{HOST}/media/{slug}/{ep}");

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
        let q = quality_from_str(&e.url);
        out.push(resolved_from_direct("AnimeAV1", direct, &e.label, q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_fixture() {
        let html = r##"<main><section><div>
            <article class="group/item"><figure><img src="x.jpg"/></figure>
                <div><div class="rounded bg-line px-2">TV Anime</div></div>
                <header><h3>Naruto</h3></header>
                <a href="/media/naruto">Ver Naruto</a>
            </article>
            <article class="group/item"><figure><img src="y.jpg"/></figure>
                <div><div class="rounded bg-line px-2">Película</div></div>
                <header><h3>Naruto: The Last</h3></header>
                <a href="/media/naruto-the-last">Ver</a>
            </article>
        </div></section></main>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].slug, "naruto");
        assert_eq!(c[0].title, "Naruto");
        assert_eq!(c[0].kind, "TV Anime");
        assert_eq!(c[1].kind, "Película");
        let i = pick(&c, &["Naruto".to_string()], true).unwrap();
        assert_eq!(c[i].slug, "naruto");
    }

    #[test]
    fn parse_data_json_fixture() {
        // data[0] schema; embeds -> 2 -> {SUB:3, DUB:4}; 3 -> [6]; 4 -> [8];
        // 6 -> {server:7, url:5}; 7="Voe"; 5=url; 8 -> {server:9, url:10}
        let raw = r##"{
          "type":"data",
          "nodes":[null,
            {"type":"data","data":[{"user":1},null]},
            {"type":"data","data":[
              {"media":1,"embeds":2},
              {"id":1},
              {"SUB":3,"DUB":4},
              [6],
              [8],
              "https://voe.sx/e/sub",
              {"server":7,"url":5},
              "Voe",
              {"server":9,"url":10},
              "Streamwish",
              "https://streamwish.to/e/dub"
            ]}
          ]
        }"##;
        let v: Value = serde_json::from_str(raw).unwrap();
        let e = parse_data_json(&v);
        assert_eq!(e.len(), 2);
        let sub = e.iter().find(|x| x.label == "Spanish sub").unwrap();
        let dub = e.iter().find(|x| x.label == "Latino").unwrap();
        assert_eq!(sub.url, "https://voe.sx/e/sub");
        assert_eq!(dub.url, "https://streamwish.to/e/dub");
    }
}
