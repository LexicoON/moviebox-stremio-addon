//! MonosChinos (vww.monoschinos2.net) scraper.
//! Ported from latinuvio-V2 `providers/monoschinos.js`.
//!
//! search   GET /animes?buscar=<q>              -> li blocks with `ficha_efecto">` (title attr + href)
//! episodes GET series page                     -> data-i / data-u
//!          POST /ajax_pagination acc=episodes&i=..&u=..&p=N -> <article> cards (href + alt "episodio N")
//! embeds   GET episode page                    -> target="_blank" href, plus data-encrypt
//!          POST /ajax_pagination acc=opt&i=<encrypt>      -> data-player="<base64 embed>"

use super::super::embeds::resolve_embed;
use super::super::http::{b64_decode_str, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html, Fetched, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use std::collections::HashSet;

const HOST: &str = "https://vww.monoschinos2.net";

struct Candidate {
    url: String,
    title: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn parse_search(html: &str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)ficha_efecto">([\s\S]*?)</li>"##) else { return out };
    let title_re = Regex::new(r##"(?is)title="([^"]*)""##).ok();
    let href_re = Regex::new(r##"(?is)href="([^"]*)""##).ok();
    for c in re.captures_iter(html) {
        let block = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let title = title_re
            .as_ref()
            .and_then(|r| r.captures(block))
            .and_then(|c| c.get(1))
            .map(|m| {
                let t = unescape_html(m.as_str());
                t.replace("Ver Anime", "")
                    .replace("Online Gratis", "")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let href = href_re
            .as_ref()
            .and_then(|r| r.captures(block))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if title.is_empty() || href.is_empty() {
            continue;
        }
        let mut url = href.clone();
        if url.starts_with("./") {
            url = format!("{HOST}/{}", &url[2..]);
        } else if url.starts_with('/') {
            url = format!("{HOST}{url}");
        } else if !url.starts_with("http") {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        out.push(Candidate { url, title });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String]) -> Option<usize> {
    let mut best: Option<(i32, usize)> = None;
    for (i, c) in cands.iter().enumerate() {
        let ct = norm_title(&c.title);
        let mut score = 0i32;
        for t in titles {
            let nt = norm_title(t);
            if nt.is_empty() {
                continue;
            }
            if ct == nt {
                score = score.max(100);
            } else if ct.contains(&nt) || nt.contains(&ct) {
                score = score.max(50);
            }
        }
        // MonosChinos entries carry the dub in the title ("Naruto Latino").
        if c.url.to_lowercase().contains("latino") {
            score += 5;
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

/// Parses `<article> href="..." alt="... episodio N" </article>` cards -> (episode number, url).
fn parse_episode_articles(html: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(re) = Regex::new(r##"(?is)<article[^>]*>([\s\S]*?)</article>"##) else { return out };
    let href_re = Regex::new(r##"(?is)href="([^"]+)""##).ok();
    let num_re = Regex::new(r##"(?is)alt="[^"]*(?:episodio|capitulo|capítulo)\s*(\d+)"##).ok();
    for c in re.captures_iter(html) {
        let block = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(href) = href_re
            .as_ref()
            .and_then(|r| r.captures(block))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        else {
            continue;
        };
        let Some(num) = num_re
            .as_ref()
            .and_then(|r| r.captures(block))
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<u32>().ok())
        else {
            continue;
        };
        let mut url = href;
        if url.starts_with('/') {
            url = format!("{HOST}{url}");
        }
        if url.starts_with("http") {
            out.push((num, url));
        }
    }
    out
}

/// Plain embed links on the episode page (`target="_blank" href="https://...">`, skipping rpmplayer).
fn parse_direct_embeds(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for pat in [
        r##"(?is)target="_blank"[^>]*href="(https?://[^"]+)""##,
        r##"(?is)href="(https?://[^"]+)"[^>]*target="_blank""##,
    ] {
        let Ok(re) = Regex::new(pat) else { continue };
        for c in re.captures_iter(html) {
            let u = c.get(1).map(|m| m.as_str()).unwrap_or("");
            if u.is_empty() || u.contains("rpmplayer") {
                continue;
            }
            if seen.insert(u.to_string()) {
                out.push(u.to_string());
            }
        }
    }
    out
}

/// `data-player="<base64>"` payloads from `/ajax_pagination` -> decoded http URLs.
fn parse_data_players(ajax_html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)data-player="([^"]+)""##) else { return out };
    for c in re.captures_iter(ajax_html) {
        let b64 = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(dec) = b64_decode_str(b64) {
            let url = dec.trim().to_string();
            if url.starts_with("http") && !url.contains("rpmplayer") && seen.insert(url.clone()) {
                out.push(url);
            }
        }
    }
    out
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    referer: &str,
    body: String,
    timeout_ms: u64,
) -> Option<Fetched> {
    let resp = client
        .post(url)
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "es-MX,es;q=0.9,en;q=0.8")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", referer)
        .body(body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let text = resp.text().await.unwrap_or_default();
    Some(Fetched { status, text, url: final_url })
}

fn label_for(url: &str, title: &str) -> String {
    let l = format!("{} {}", url.to_lowercase(), title.to_lowercase());
    if l.contains("latino") {
        "Latino".to_string()
    } else if l.contains("castellano") {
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

    let mut series: Option<Candidate> = None;
    for t in &titles {
        let url = format!("{HOST}/animes?buscar={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let cands = parse_search(&res.text);
        if let Some(i) = pick(&cands, &titles) {
            series = Some(Candidate { url: cands[i].url.clone(), title: cands[i].title.clone() });
            break;
        }
    }
    let Some(series) = series else { return Vec::new() };

    let mut page_url = series.url.clone();
    if meta.is_series() {
        let Some(series_page) = http_get(&client, &series.url, Some(&format!("{HOST}/")), 5000).await
        else {
            return Vec::new();
        };
        if series_page.status != 200 {
            return Vec::new();
        }
        let Some(data_i) = first_capture(r##"data-i="([^"]+)""##, &series_page.text) else {
            return Vec::new();
        };
        let Some(data_u) = first_capture(r##"data-u="([^"]+)""##, &series_page.text) else {
            return Vec::new();
        };
        let mut ep_url: Option<String> = None;
        for page in 1..=8u32 {
            let body = format!(
                "acc=episodes&i={}&u={}&p={}",
                urlencode(&data_i),
                urlencode(&data_u),
                page
            );
            let Some(ajax) = post_form(
                client,
                &format!("{HOST}/ajax_pagination"),
                &series.url,
                body,
                5000,
            )
            .await
            else {
                break;
            };
            if ajax.status < 200 || ajax.status >= 300 {
                break;
            }
            let articles = parse_episode_articles(&ajax.text);
            if articles.is_empty() {
                break;
            }
            if let Some((_, u)) = articles.into_iter().find(|(n, _)| *n == ep) {
                ep_url = Some(u);
                break;
            }
        }
        let Some(u) = ep_url else { return Vec::new() };
        page_url = u;
    }

    let Some(ep_page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 5000).await else {
        return Vec::new();
    };
    if ep_page.status != 200 {
        return Vec::new();
    }

    let mut embeds: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for u in parse_direct_embeds(&ep_page.text) {
        if seen.insert(u.clone()) {
            embeds.push(u);
        }
    }
    if let Some(enc) = first_capture(r##"(?is)data-encrypt="([^"]+)""##, &ep_page.text) {
        if !enc.is_empty() {
            let body = format!("acc=opt&i={}", urlencode(&enc));
            if let Some(ajax) = post_form(
                client,
                &format!("{HOST}/ajax_pagination"),
                &page_url,
                body,
                5000,
            )
            .await
            {
                if ajax.status >= 200 && ajax.status < 300 {
                    for u in parse_data_players(&ajax.text) {
                        if seen.insert(u.clone()) {
                            embeds.push(u);
                        }
                    }
                }
            }
        }
    }
    embeds.retain(|u| !u.contains("mega.nz") && !u.contains("mega.co") && !u.contains("1fichier"));
    embeds.truncate(6);

    let label = label_for(&series.url, &series.title);
    let futs = embeds.into_iter().map(|u| {
        let client = client.clone();
        let referer = page_url.clone();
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
        let q = quality_from_str(&embed_url);
        out.push(resolved_from_direct("MonosChinos", direct, &label, q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_fixture() {
        let html = r##"<ul class="row">
            <li class="col ficha_efecto"><a href="./anime/naruto-latino" title="Ver Anime Naruto Latino Online Gratis"><div class="tarjeta"><h3>Naruto Latino</h3></div></a></li>
            <li class="col ficha_efecto"><a href="./anime/otro" title="Ver Anime Otro Online Gratis"><div class="tarjeta"><h3>Otro</h3></div></a></li>
        </ul>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].url, "https://vww.monoschinos2.net/anime/naruto-latino");
        assert_eq!(c[0].title, "Naruto Latino");
        let i = pick(&c, &["Naruto".to_string()]).unwrap();
        assert_eq!(i, 0);
        assert_eq!(label_for(&c[0].url, &c[0].title), "Latino");
    }

    #[test]
    fn parse_episode_articles_fixture() {
        let html = r##"<article class="col"><a href="https://vww.monoschinos2.net/ver/naruto-latino-episodio-2"><img alt="Naruto Latino episodio 2"></a></article>
        <article class="col"><a href="https://vww.monoschinos2.net/ver/naruto-latino-episodio-1"><img alt="Naruto Latino episodio 1"></a></article>"##;
        let a = parse_episode_articles(html);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].0, 2);
        assert!(a[0].1.ends_with("episodio-2"));
    }

    #[test]
    fn parse_embeds_fixture() {
        let html = r##"<a target="_blank" href="https://streamwish.to/e/abc">Ver</a>
        <a href="https://rpmplayer.com/x" target="_blank">rpm</a>
        <div data-encrypt="xyz"></div>"##;
        let e = parse_direct_embeds(html);
        assert_eq!(e, vec!["https://streamwish.to/e/abc".to_string()]);
        // aHR0cHM6Ly92b2Uuc3gvZS9hYmM= = https://voe.sx/e/abc
        let p = parse_data_players(r##"<a data-player="aHR0cHM6Ly92b2Uuc3gvZS9hYmM="></a>"##);
        assert_eq!(p, vec!["https://voe.sx/e/abc".to_string()]);
        assert_eq!(first_capture(r##"data-encrypt="([^"]+)""##, html).unwrap(), "xyz");
    }
}
