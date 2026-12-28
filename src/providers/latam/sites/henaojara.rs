//! Henaojara (ww1.henaojara.net) scraper.
//! Ported from Pigamer37 `routes/henaojara.js` and latinuvio-V2 `providers/henaojara.js`.
//!
//! search   GET /animes?buscar=<q>          -> #m section div article (href="./anime/<slug>", h3, b type)
//! episode  GET /ver/<slug>-<ep>            -> .opt[data-encrypt] + div.dwn[data-dwn]
//!          POST /hj acc=opt&i=<encrypt>      -> <li encrypt="<hex url>">
//!
//! Dubbed versions are separate entries whose slug ends in -latino / -castellano.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, norm_title, quality_from_str, unescape_html, Fetched, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;

const HOST: &str = "https://ww1.henaojara.net";

struct Candidate {
    slug: String,
    title: String,
    kind: String,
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
    let Ok(href_re) = Regex::new(r##"href="(?:\./|/)?anime/([^"#?]+)""##) else { return out };
    let Ok(h3_re) = Regex::new(r##"(?is)<h3[^>]*>([\s\S]*?)</h3>"##) else { return out };
    let Ok(alt_re) = Regex::new(r##"(?is)<img[^>]*alt="([^"]*)"[^>]*>"##) else { return out };
    let Ok(b_re) = Regex::new(r##"(?is)<b[^>]*>([\s\S]*?)</b>"##) else { return out };
    for c in art_re.captures_iter(html) {
        let block = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if !block.contains("/anime/") {
            continue;
        }
        let Some(h) = href_re.captures(block) else { continue };
        let slug = h.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        let title = h3_re
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .filter(|s| !s.is_empty())
            .or_else(|| alt_re.captures(block).and_then(|c| c.get(1)).map(|m| unescape_html(m.as_str())))
            .unwrap_or_else(|| slug.replace('-', " "));
        let kind = b_re
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|m| text_of(m.as_str()))
            .unwrap_or_default();
        out.push(Candidate { slug, title, kind });
    }
    out
}

fn pick(cands: &[Candidate], titles: &[String], is_series: bool, season: u32) -> Option<usize> {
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
            if ct == nt {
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
        let slug_l = c.slug.to_lowercase();
        if slug_l.contains("latino") {
            score += 5;
        } else if slug_l.contains("castellano") {
            score += 3;
        }
        if is_series && season == 1 && !slug_l.contains("-hen") && !slug_l.contains("-arc") {
            score += 2;
        }
        if score >= 40 && best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, i));
        }
    }
    best.map(|(_, i)| i)
}

fn hex2a(hex: &str) -> Option<String> {
    let b = hex.as_bytes();
    if b.len() % 2 != 0 || b.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for pair in b.chunks(2) {
        let s = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    String::from_utf8(out).ok()
}

/// Extracts embed URLs from the `/hj` response (`<li encrypt="<hex url>">`).
fn parse_hj_servers(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(re) = Regex::new(r##"(?is)<li[^>]*encrypt="([0-9a-fA-F]+)""##) else { return out };
    for c in re.captures_iter(html) {
        let hex = c.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(url) = hex2a(hex) {
            let url = url.trim().replace("mega.nz/embed#!", "mega.nz/embed/");
            if url.starts_with("http") && seen.insert(url.clone()) {
                out.push(url);
            }
        }
    }
    out
}

fn parse_downloads(html: &str) -> Vec<String> {
    let Ok(re) = Regex::new(r##"(?is)data-dwn="([^"]*)""##) else { return Vec::new() };
    let Some(c) = re.captures(html) else { return Vec::new() };
    let raw = unescape_html(c.get(1).map(|m| m.as_str()).unwrap_or(""));
    let Ok(v) = serde_json::from_str::<Value>(&raw) else { return Vec::new() };
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .filter(|s| s.starts_with("http"))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn label_for_slug(slug: &str) -> String {
    let l = slug.to_lowercase();
    if l.contains("latino") {
        "Latino".to_string()
    } else if l.contains("castellano") {
        "Spanish".to_string()
    } else {
        "Spanish sub".to_string()
    }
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
        .header("Accept", "*/*")
        .header("Accept-Language", "es-MX,es;q=0.9,en;q=0.8")
        .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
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
    let s = season.unwrap_or(1);

    let mut slug: Option<String> = None;
    for t in &titles {
        let url = format!("{HOST}/animes?buscar={}", urlencode(t).replace("%20", "+"));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        let cands = parse_search(&res.text);
        if let Some(i) = pick(&cands, &titles, meta.is_series(), s) {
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

    let mut embeds: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let encrypt = Regex::new(r##"(?is)data-encrypt="([^"]+)""##)
        .ok()
        .and_then(|re| re.captures(&html).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()));
    if let Some(enc) = encrypt {
        if !enc.is_empty() {
            let body = format!("acc=opt&i={enc}");
            if let Some(res) = post_form(client, &format!("{HOST}/hj"), &page_url, body, 5000).await {
                if res.status >= 200 && res.status < 300 {
                    for u in parse_hj_servers(&res.text) {
                        if seen.insert(u.clone()) {
                            embeds.push(u);
                        }
                    }
                }
            }
        }
    }
    for u in parse_downloads(&html) {
        if seen.insert(u.clone()) {
            embeds.push(u);
        }
    }
    embeds.retain(|u| !u.contains("mega.nz") && !u.contains("mega.co") && !u.contains("1fichier"));
    embeds.truncate(6);

    let label = label_for_slug(&slug);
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
        let q = quality_from_str(&embed_url).or_else(|| quality_from_str(&html));
        out.push(resolved_from_direct("Henaojara", direct, &label, q, 74));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_fixture() {
        let html = r##"<div id="m"><section><div>
            <article class="li"><figure class="i"><a href="./anime/naruto-latino"><img alt="Naruto Latino"><b class="t">Anime</b></a></figure><h3 class="h"><a href="./anime/naruto-latino">Naruto Latino</a></h3></article>
            <article class="li"><figure class="i"><a href="./anime/otro-anime"><img alt="Otro"><b class="t">Anime</b></a></figure><h3 class="h"><a href="./anime/otro-anime">Otro Anime</a></h3></article>
        </div></section></div>"##;
        let c = parse_search(html);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].slug, "naruto-latino");
        assert_eq!(c[0].title, "Naruto Latino");
        let i = pick(&c, &["Naruto".to_string()], true, 1).unwrap();
        assert_eq!(c[i].slug, "naruto-latino");
        assert_eq!(label_for_slug("naruto-latino"), "Latino");
        assert_eq!(label_for_slug("naruto-castellano"), "Spanish");
        assert_eq!(label_for_slug("naruto"), "Spanish sub");
    }

    #[test]
    fn parse_hj_and_hex_fixture() {
        let html = r##"<li encrypt="68747470733a2f2f75716c6f61642e69732f656d6265642d6d363730347a7433763868732e68746d6c" title="uqload"></li>"##;
        let urls = parse_hj_servers(html);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://uqload.is/embed-m6704zt3v8hs.html");
        assert_eq!(hex2a("68747470").unwrap(), "http");
    }

    #[test]
    fn parse_downloads_fixture() {
        let html = r##"<div class="dwn" data-dwn="[&quot;https:\/\/www.mp4upload.com\/abc&quot;]"></div>"##;
        let d = parse_downloads(html);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0], "https://www.mp4upload.com/abc");
    }
}
