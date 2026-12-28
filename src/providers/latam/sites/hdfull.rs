//! HDFull (hdfull.love) scraper.
//! Ported from latinuvio-V2 `providers/hdfull.js` (verified live 2026-12-27).
//!
//! Flow (cookie session):
//!   GET  /login                        -> PHPSESSID
//!   POST /a/login (username/password)  -> session
//!   POST /buscar (menu=search&query=)  -> CSRF token + results, retried with __csrf_magic
//!   results: div.view > h5.left > a[href][title]  (/pelicula/ or /serie/)
//!   series: /temporada-<S>/episodio-<E>
//! Servers live in `var ad = '<base64>'`; decoded JSON and de-obfuscated with
//! a character shift of 112 modulo 126. Provider ids map to embed host URLs.

use super::super::embeds::resolve_embed;
use super::super::http::{
    b64_decode_str, first_capture, norm_title, quality_from_str, slugify, unescape_html,
    BROWSER_UA,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use std::collections::HashMap;
use std::time::Duration;

const HOST: &str = "https://hdfull.love";
const HF_USER: &str = "yji0r4c6";
const HF_PASS: &str = "@1YU1kc1";

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn absorb_cookies(resp: &reqwest::Response, jar: &mut HashMap<String, String>) {
    for value in resp.headers().get_all(reqwest::header::SET_COOKIE).iter() {
        if let Ok(raw) = value.to_str() {
            let first = raw.split(';').next().unwrap_or("");
            if let Some((k, v)) = first.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    jar.insert(k.to_string(), v.trim().to_string());
                }
            }
        }
    }
}

fn cookie_header(jar: &HashMap<String, String>) -> String {
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

async fn hf_get(
    client: &reqwest::Client,
    url: &str,
    jar: &mut HashMap<String, String>,
) -> Option<(u16, String)> {
    let cookie = cookie_header(jar);
    let mut req = client
        .get(url)
        .timeout(Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Referer", format!("{HOST}/"));
    if !cookie.is_empty() {
        req = req.header("Cookie", cookie);
    }
    let resp = req.send().await.ok()?;
    absorb_cookies(&resp, jar);
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some((status, text))
}

async fn hf_post(
    client: &reqwest::Client,
    url: &str,
    body: String,
    referer: &str,
    jar: &mut HashMap<String, String>,
) -> Option<(u16, String)> {
    let cookie = cookie_header(jar);
    let mut req = client
        .post(url)
        .timeout(Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Referer", referer)
        .body(body);
    if !cookie.is_empty() {
        req = req.header("Cookie", cookie);
    }
    let resp = req.send().await.ok()?;
    absorb_cookies(&resp, jar);
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Some((status, text))
}

async fn login(client: &reqwest::Client, jar: &mut HashMap<String, String>) {
    let _ = hf_get(client, &format!("{HOST}/login"), jar).await;
    let body = format!(
        "username={}&password={}",
        urlencode(HF_USER),
        urlencode(HF_PASS)
    );
    let _ = hf_post(client, &format!("{HOST}/a/login"), body, &format!("{HOST}/"), jar).await;
}

async fn search_page(
    client: &reqwest::Client,
    query: &str,
    jar: &mut HashMap<String, String>,
) -> String {
    let referer = format!("{HOST}/buscar");
    let body = format!("menu=search&query={}", urlencode(query));
    let first = hf_post(client, &format!("{HOST}/buscar"), body, &referer, jar)
        .await
        .map(|(_, t)| t)
        .unwrap_or_default();
    if let Some(csrf) = first_capture(
        r##"name=['"]__csrf_magic['"][^>]*value=['"]([^'"]+)['"]"##,
        &first,
    ) {
        let body = format!(
            "__csrf_magic={}&menu=search&query={}",
            urlencode(&csrf),
            urlencode(query)
        );
        if let Some((_, html)) = hf_post(client, &format!("{HOST}/buscar"), body, &referer, jar).await
        {
            return html;
        }
    }
    first
}

fn parse_results(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(split_re) = Regex::new(r##"(?i)<div class="[^"]*\bview\b[^"]*">"##) else {
        return out;
    };
    let Ok(h5_re) =
        Regex::new(r##"(?is)<h5[^>]*class="[^"]*left[^"]*"[^>]*>([\s\S]*?)</h5>"##)
    else {
        return out;
    };
    let Ok(a_re) = Regex::new(r##"(?i)<a[^>]+href="([^"]+)"[^>]*title="([^"]*)""##) else {
        return out;
    };
    for block in split_re.split(html).skip(1) {
        let Some(h5) = h5_re.captures(block) else {
            continue;
        };
        let inner = h5.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(a) = a_re.captures(inner) else {
            continue;
        };
        let href_raw = a.get(1).map(|m| m.as_str()).unwrap_or("");
        let title = unescape_html(a.get(2).map(|m| m.as_str()).unwrap_or(""));
        if href_raw.is_empty() {
            continue;
        }
        let href = if href_raw.starts_with("http") {
            href_raw.to_string()
        } else {
            format!("{HOST}{}", if href_raw.starts_with('/') { href_raw.to_string() } else { format!("/{href_raw}") })
        };
        let hl = href.to_lowercase();
        if !hl.contains("/pelicula/") && !hl.contains("/serie/") {
            continue;
        }
        out.push((href, title));
    }
    out
}

fn page_year(html: &str) -> Option<String> {
    first_capture(r##"(?i)/buscar/year/(\d{4})"##, html).or_else(|| {
        first_capture(r##"(?i)(?:A&ntilde;o|Año)\s*:\s*(?:</span>)?\s*(\d{4})"##, html)
    })
}

fn overlap(a: &str, b: &str) -> usize {
    let bwords: Vec<&str> = b.split(' ').collect();
    a.split(' ')
        .filter(|w| w.chars().count() > 2)
        .filter(|w| bwords.iter().any(|x| x == w))
        .count()
}

fn pick_result(
    items: &[(String, String)],
    title: &str,
    is_series: bool,
) -> Option<(String, String)> {
    let want = if is_series { "/serie/" } else { "/pelicula/" };
    let want_slug = slugify(title);
    let want_norm = norm_title(title);
    let mut best: Option<(String, String, usize)> = None;
    for (href, t) in items {
        if !href.to_lowercase().contains(want) {
            continue;
        }
        let seg = href.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if !want_slug.is_empty() && seg == want_slug {
            return Some((href.clone(), t.clone()));
        }
        let tn = norm_title(t);
        if !want_norm.is_empty() && (tn == want_norm || tn.contains(want_norm.as_str())) {
            return Some((href.clone(), t.clone()));
        }
        let score = overlap(&want_norm, &tn).max(overlap(&tn, &want_norm));
        if score > 0 && best.as_ref().map(|b| score > b.2).unwrap_or(true) {
            best = Some((href.clone(), t.clone(), score));
        }
    }
    best.map(|(h, t, _)| (h, t))
}

async fn find_page(
    client: &reqwest::Client,
    meta: &LatamMeta,
    jar: &mut HashMap<String, String>,
) -> Option<(String, String)> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    for title in titles.iter().take(2) {
        if title.trim().is_empty() {
            continue;
        }
        let html = search_page(client, title, jar).await;
        let items = parse_results(&html);
        let Some((href, _)) = pick_result(&items, title, meta.is_series()) else {
            continue;
        };
        let Some((status, page)) = hf_get(client, &href, jar).await else {
            continue;
        };
        if status != 200 || page.is_empty() {
            continue;
        }
        if let (Some(found), Some(wanted)) = (page_year(&page), meta.year) {
            if let Ok(f) = found.parse::<i32>() {
                if (f - wanted as i32).abs() > 1 {
                    continue;
                }
            }
        }
        return Some((href, page));
    }
    None
}

#[derive(Debug, Clone)]
struct Ad {
    provider: String,
    code: String,
    lang: String,
    quality: String,
}

fn hf_obfs(texto: &str, clave: u32, n: u32) -> String {
    if n == 0 {
        return texto.to_string();
    }
    texto
        .chars()
        .map(|ch| {
            let c = ch as u32;
            if c <= n {
                char::from_u32((c + clave) % n).unwrap_or(ch)
            } else {
                ch
            }
        })
        .collect()
}

fn parse_ads(html: &str) -> Vec<Ad> {
    let Some(encoded) = first_capture(r##"var ad\s*=\s*'([^']+)'"##, html) else {
        return Vec::new();
    };
    let Some(raw) = b64_decode_str(&encoded) else {
        return Vec::new();
    };
    let clear = hf_obfs(&raw, 112, 126);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&clear) else {
        return Vec::new();
    };
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let provider = match item.get("provider") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Number(n)) => n.to_string(),
                _ => return None,
            };
            let code = item
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if code.is_empty() {
                return None;
            }
            Some(Ad {
                provider,
                code,
                lang: item
                    .get("lang")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                quality: item
                    .get("quality")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .collect()
}

fn server_url(provider: &str, code: &str) -> Option<String> {
    let url = match provider {
        "6" => format!("https://streamtape.to/v/{code}"),
        "7" => format!("https://voe.sx/e/{code}"),
        "8" => format!("https://mixdrop.bz/f/{code}"),
        "13" => format!("https://filemoon.sx/e/{code}"),
        "14" => format!("https://streamwish.to/e/{code}"),
        "15" => format!("https://mixdrop.bz/f/{code}"),
        "20" => format!("https://ok.ru/video/{code}"),
        "31" => format!("https://vidoza.net/{code}"),
        "40" => format!("https://vidmoly.me/v/{code}"),
        "41" => format!("https://vidmoly.me/v/{code}"),
        "45" => format!("https://waaw.tv/f/{code}"),
        _ => return None,
    };
    Some(url)
}

fn audio_label(lang: &str) -> Option<&'static str> {
    match lang.to_ascii_uppercase().as_str() {
        "LAT" => Some("Latino"),
        "ESP" => Some("Spanish"),
        "ESPSUB" | "SUB" => Some("Spanish sub"),
        "ENG" => Some("English"),
        _ => None,
    }
}

fn audio_weight(label: &str) -> i32 {
    match label {
        "Latino" => 3,
        "Spanish" => 2,
        "English" => 1,
        "Spanish sub" => 0,
        _ => 0,
    }
}

fn hf_quality(quality: &str) -> Option<u32> {
    if let Some(digits) = first_capture(r"(\d{3,4})", quality) {
        if let Ok(n) = digits.parse::<u32>() {
            if (240..=2160).contains(&n) {
                return Some(n);
            }
        }
    }
    if quality.to_lowercase().contains("4k") {
        return Some(2160);
    }
    None
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default()
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let mut jar = HashMap::new();
    login(client, &mut jar).await;
    if jar.is_empty() {
        return Vec::new();
    }
    let Some((page_url, page_html)) = find_page(client, meta, &mut jar).await else {
        return Vec::new();
    };
    let mut html = page_html;
    if meta.is_series() {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let ep_url = format!(
            "{}/temporada-{}/episodio-{}",
            page_url.trim_end_matches('/'),
            s,
            e
        );
        let Some((status, ep_html)) = hf_get(client, &ep_url, &mut jar).await else {
            return Vec::new();
        };
        if status != 200 || ep_html.is_empty() {
            return Vec::new();
        }
        html = ep_html;
    }
    let ads = parse_ads(&html);

    #[derive(Clone)]
    struct Candidate {
        url: String,
        label: String,
        quality: Option<u32>,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for ad in ads {
        let Some(url) = server_url(&ad.provider, &ad.code) else {
            continue;
        };
        let Some(label) = audio_label(&ad.lang) else {
            continue;
        };
        let q = hf_quality(&ad.quality).or_else(|| quality_from_str(&url));
        candidates.push(Candidate {
            url,
            label: label.to_string(),
            quality: q,
        });
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_by(|a, b| {
        audio_weight(&b.label)
            .cmp(&audio_weight(&a.label))
            .then(b.quality.unwrap_or(0).cmp(&a.quality.unwrap_or(0)))
    });
    let mut per_key: HashMap<String, usize> = HashMap::new();
    let mut chosen = Vec::new();
    for c in candidates {
        let key = format!(
            "{}|{}|{}",
            host_of(&c.url),
            c.label,
            c.quality.unwrap_or(0)
        );
        let count = per_key.entry(key).or_insert(0);
        if *count >= 2 {
            continue;
        }
        *count += 1;
        chosen.push(c);
        if chosen.len() >= 10 {
            break;
        }
    }
    let mut out = Vec::new();
    for c in chosen.into_iter().take(5) {
        if let Some(direct) = resolve_embed(&client, &c.url, Some(&format!("{HOST}/"))).await {
            out.push(resolved_from_direct("HDFull", direct, &c.label, c.quality, 76));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn parses_obfuscated_ad_list() {
        let clear = r#"[{"id":"1","provider":"7","code":"abc123","lang":"LAT","quality":"hd1080"},{"id":"2","provider":"1","code":"skipme","lang":"ESP","quality":"hd720"},{"id":"3","provider":"6","code":"tape","lang":"SUBTITULADO","quality":"hd"}]"#;
        let obf = hf_obfs(clear, 14, 126); // site encodes with +14; parse_ads decodes with 126-14 = 112
        let b64 = base64::engine::general_purpose::STANDARD.encode(obf.as_bytes());
        let html = format!("<script>var ad = '{b64}';</script>");
        let ads = parse_ads(&html);
        assert_eq!(ads.len(), 3);
        assert_eq!(ads[0].code, "abc123");
        assert_eq!(server_url(&ads[0].provider, &ads[0].code).as_deref(), Some("https://voe.sx/e/abc123"));
        assert_eq!(audio_label(&ads[0].lang), Some("Latino"));
        assert_eq!(audio_label("ESP"), Some("Spanish"));
        assert_eq!(audio_label("SUB"), Some("Spanish sub"));
        assert_eq!(hf_quality("hd1080"), Some(1080));
        assert!(server_url("1", "x").is_none());
    }

    #[test]
    fn parses_search_results_and_picks() {
        let html = r##"<div class="span-6 inner-6 tt  view"><h5 class="left"><div class="title-overflow"><a class="link" href="/pelicula/avatar" title="Avatar">Avatar</a></div></h5></div>
        <div class="span-6 inner-6 tt  view"><h5 class="left"><div class="title-overflow"><a class="link" href="/serie/avatar-the-last-airbender" title="Avatar: La leyenda de Aang">Avatar: La leyenda...</a></div></h5></div>"##;
        let items = parse_results(html);
        assert_eq!(items.len(), 2);
        assert!(items[0].0.starts_with(HOST));
        let picked = pick_result(&items, "Avatar", false).unwrap();
        assert!(picked.0.ends_with("/pelicula/avatar"));
        let picked_tv = pick_result(&items, "Avatar: La leyenda de Aang", true).unwrap();
        assert!(picked_tv.0.contains("/serie/"));
        assert_eq!(page_year("<a href='/buscar/year/2009'>"), Some("2009".to_string()));
    }
}
