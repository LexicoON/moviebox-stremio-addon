//! Latanime (latanime.org) scraper.
//! Ported from Pigamer37 `routes/latanime.js`.
//!
//! search   GET /buscar?q=<q>                 -> <a href="/anime/<slug>"><h2|h3>Title</h3><span class="opacity-75">Anime</span>
//! episode  GET /ver/<slug>-episodio-<ep>     -> a.play-video[data-player] (base64 embed URL)
//!
//! Latanime lists each dub as its own entry (suffix Latino/Castellano/Catalán, season as "S2" or "2",
//! quality tags like 1080p/CR/HD). `parse_title` normalises base title + season + dub language.

use super::super::embeds::resolve_embed;
use super::super::http::{b64_decode_str, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use std::collections::HashSet;

const HOST: &str = "https://latanime.org";

struct Candidate {
    slug: String,
    title: String,
    key: String,
    season: u32,
    dub: Option<String>,
    is_movie: bool,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn text_of(html: &str) -> String {
    let Ok(re) = Regex::new(r##"(?s)<[^>]+>"##) else { return String::new() };
    let plain = re.replace_all(html, " ");
    unescape_html(&plain).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns (normalised base key, season, dub lang: Some("lat"|"esp"|"cat")).
fn parse_title(title: &str) -> (String, u32, Option<String>) {
    let mut base = title.trim().to_string();
    let mut dub: Option<String> = None;
    let mut season: Option<u32> = None;
    let Ok(re_lang) = Regex::new(r##"(?i)\s+(latino|castellano|catal[aá]n)$"##) else {
        return (norm_title(&base).replace(' ', ""), 1, None);
    };
    let Ok(re_q) = Regex::new(r##"(?i)\s+(\d{3,4}p|cr|hd)$"##) else {
        return (norm_title(&base).replace(' ', ""), 1, None);
    };
    let Ok(re_s) = Regex::new(r##"(?i)\s+(?:s|season\s*|temporada\s*)?(\d{1,2})$"##) else {
        return (norm_title(&base).replace(' ', ""), 1, None);
    };
    loop {
        let before = base.clone();
        if let Some(c) = re_lang.captures(&base) {
            let lang = c.get(1).map(|m| m.as_str().to_lowercase()).unwrap_or_default();
            dub = Some(
                match lang.as_str() {
                    "latino" => "lat",
                    "castellano" => "esp",
                    _ => "cat",
                }
                .to_string(),
            );
            base = re_lang.replace(&base, "").to_string();
        }
        if re_q.is_match(&base) {
            base = re_q.replace(&base, "").to_string();
        }
        if season.is_none() {
            if let Some(c) = re_s.captures(&base) {
                if let Some(n) = c.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
                    season = Some(n);
                    base = re_s.replace(&base, "").to_string();
                }
            }
        }
        if base == before {
            break;
        }
    }
    (norm_title(&base).replace(' ', ""), season.unwrap_or(1), dub)
}

fn parse_search(html: &str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(a_re) = Regex::new(r##"(?is)<a[^>]+href="([^"]*?/anime/([^"/?#]+))"[^>]*>([\s\S]*?)</a>"##)
    else {
        return out;
    };
    let h_re = Regex::new(r##"(?is)<h[23][^>]*>([\s\S]*?)</h[23]>"##).ok();
    let label_re = Regex::new(r##"(?is)<span[^>]*class="[^"]*opacity-75[^"]*"[^>]*>([\s\S]*?)</span>"##).ok();
    for c in a_re.captures_iter(html) {
        let inner = c.get(3).map(|m| m.as_str()).unwrap_or("");
        if !inner.contains("<h2") && !inner.contains("<h3") {
            continue;
        }
        let slug = c.get(2).map(|m| m.as_str().to_string()).unwrap_or_default();
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        let title = h_re
            .as_ref()
            .and_then(|r| r.captures(inner))
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .unwrap_or_else(|| slug.replace('-', " "));
        let label = label_re
            .as_ref()
            .and_then(|r| r.captures(inner))
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .unwrap_or_default();
        let (key, season, dub) = parse_title(&title);
        let is_movie = norm_title(&label).contains("pelicula");
        out.push(Candidate { slug, title, key, season, dub, is_movie });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String], wanted_season: u32, is_series: bool) -> Option<usize> {
    let mut best: Option<(i32, usize)> = None;
    for (i, c) in cands.iter().enumerate() {
        let mut score = 0i32;
        for t in titles {
            let (target_key, _, _) = parse_title(t);
            if target_key.is_empty() {
                continue;
            }
            if c.key == target_key {
                score = score.max(100);
            } else if c.key.contains(&target_key) || target_key.contains(&c.key) {
                score = score.max(50);
            }
        }
        if c.season == wanted_season {
            score += 5;
        } else {
            score -= 30;
        }
        if is_series {
            if c.is_movie {
                score -= 20;
            } else {
                score += 10;
            }
        } else if c.is_movie {
            score += 15;
        }
        if c.dub.as_deref() == Some("lat") {
            score += 4;
        }
        if score >= 40 && best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, i));
        }
    }
    best.map(|(_, i)| i)
}

fn parse_players(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)data-player="([^"]+)""##) else { return out };
    for c in re.captures_iter(html) {
        let b64 = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(dec) = b64_decode_str(b64) {
            let url = dec.trim().replace("mega.nz/embed#!", "mega.nz/embed/");
            if url.starts_with("http") && seen.insert(url.clone()) {
                out.push(url);
            }
        }
    }
    out
}

fn label_for(dub: Option<&str>) -> String {
    match dub {
        Some("lat") => "Latino".to_string(),
        Some("esp") => "Spanish".to_string(),
        Some("cat") => "Original".to_string(),
        _ => "Spanish sub".to_string(),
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
    let ep = episode.unwrap_or(1);
    let wanted_season = season.unwrap_or(1);

    let mut chosen: Option<Candidate> = None;
    for t in &titles {
        let url = format!("{HOST}/buscar?q={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let cands = parse_search(&res.text);
        if let Some(i) = pick(&cands, &titles, wanted_season, meta.is_series()) {
            chosen = Some(Candidate {
                slug: cands[i].slug.clone(),
                title: cands[i].title.clone(),
                key: cands[i].key.clone(),
                season: cands[i].season,
                dub: cands[i].dub.clone(),
                is_movie: cands[i].is_movie,
            });
            break;
        }
    }
    let Some(cand) = chosen else { return Vec::new() };

    let episode_url = format!("{HOST}/ver/{}-episodio-{}", cand.slug, ep);
    let Some(page) = http_get(&client, &episode_url, Some(&format!("{HOST}/")), 5000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }

    let embeds: Vec<String> = parse_players(&page.text)
        .into_iter()
        .filter(|u| !u.contains("mega.nz") && !u.contains("mega.co"))
        .take(6)
        .collect();

    let dub_ep = first_capture(r##"(?is)<h1[^>]*>([\s\S]*?)</h1>"##, &page.text)
        .map(|t| parse_title(&text_of(&t)).2)
        .unwrap_or(None);
    let dub = dub_ep.or_else(|| cand.dub.clone());
    let label = label_for(dub.as_deref());

    let futs = embeds.into_iter().map(|u| {
        let client = client.clone();
        let referer = episode_url.clone();
        let label = label.clone();
        async move {
            let direct = resolve_embed(&client, &u, Some(&referer)).await?;
            Some((direct, label, u))
        }
    });
    let results = futures_util::future::join_all(futs).await;
    let mut out = Vec::new();
    for r in results.into_iter().flatten() {
        let (direct, label, embed_url) = r;
        let q = quality_from_str(&embed_url).or_else(|| quality_from_str(&page.text));
        out.push(resolved_from_direct("Latanime", direct, &label, q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_title_fixture() {
        let (k, s, d) = parse_title("Shingeki no Kyojin S2 Latino");
        assert_eq!(k, "shingekinokyojin");
        assert_eq!(s, 2);
        assert_eq!(d.as_deref(), Some("lat"));
        let (k, s, d) = parse_title("Dr. Stone: Stone Wars Latino S2");
        assert_eq!(k, "drstonestonewars");
        assert_eq!(s, 2);
        assert_eq!(d.as_deref(), Some("lat"));
        let (k, s, d) = parse_title("Dandadan CR Latino");
        assert_eq!(k, "dandadan");
        assert_eq!(s, 1);
        assert_eq!(d.as_deref(), Some("lat"));
        assert_eq!(label_for(d.as_deref()), "Latino");
        assert_eq!(label_for(None), "Spanish sub");
    }

    #[test]
    fn parse_search_fixture() {
        let html = r##"<div class="col"><a href="https://latanime.org/anime/naruto-latino"><div class="series">
            <img src="x.jpg"><h3 class="my-1">Naruto Latino</h3>
            <span class="opacity-75">Anime</span></div></a></div>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].slug, "naruto-latino");
        assert_eq!(c[0].title, "Naruto Latino");
        assert_eq!(c[0].dub.as_deref(), Some("lat"));
        let i = pick(&c, &["Naruto".to_string()], 1, true).unwrap();
        assert_eq!(i, 0);
    }

    #[test]
    fn parse_players_fixture() {
        // aHR0cHM6Ly9maWxlbW9vbi5zeC9lL2x0dmdrdHk0M2IwZQ== = https://filemoon.sx/e/ltvgkty43b0e
        let html = r##"<a class="play-video" data-player="aHR0cHM6Ly9maWxlbW9vbi5zeC9lL2x0dmdrdHk0M2IwZQ=="></a>
        <a class="play-video" data-player="bm90LWEtdXJs"></a>"##;
        let p = parse_players(html);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0], "https://filemoon.sx/e/ltvgkty43b0e");
    }
}
