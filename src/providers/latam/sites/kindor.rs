//! Kindor (kindor.pro) scraper.
//! Ported from live probing 2026-12-28 (site is a custom PHP app with a JS player blob).
//!
//! search  GET /buscar/<query>/          -> h3.pogd_tit > a[href="/pelicula|serie/<slug>/"]
//! page    <script> fuaa = { ..., fom:{...}, hash:'<h>' } </script>
//!   movie : fom = { "<lang>": { "0": b64(nupload watch), "1": b64(nupload iframe?url=<embed>) } }
//!   serie : fom = { "<season>": { "<episode>": { "all": { "<lang>": { "0": b64, "1": b64 } } } } }
//!   lang   : 0 = Latino, 1 = Español (Castellano), 2 = Subtitulado
//! The b64 decodes to a nupload.my wrapper; the `/iframe/?url=` variant carries the real embed
//! (e.g. https://voe.sx/e/<id>) in its `url` query param -> shared embed resolver.

use super::super::embeds::resolve_embed;
use super::super::http::{
    b64_decode_str, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;

const HOST: &str = "https://kindor.pro";

struct Hit {
    path: String,
    title: String,
    is_tv: bool,
}

/// Percent-encodes a search term for a path segment (spaces as %20, not '+').
fn encode_path(s: &str) -> String {
    let raw: String = url::form_urlencoded::byte_serialize(s.as_bytes()).collect();
    raw.replace('+', "%20")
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
    let re = Regex::new(r##"(?s)class="pogd_tit"><a href="(/[^"]+)"[^>]*>([^<]*)</a>"##).unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in re.captures_iter(html) {
        let path = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let title = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or("").trim());
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        let is_tv = path.starts_with("/serie/");
        out.push(Hit { path, title, is_tv });
    }
    out
}

fn pick_best(hits: Vec<Hit>, titles: &[String], is_tv: bool) -> Option<Hit> {
    let mut typed: Vec<(u32, Hit)> = hits
        .into_iter()
        .filter(|h| h.is_tv == is_tv)
        .map(|h| {
            let sc = titles
                .iter()
                .map(|t| title_score(&h.title, t))
                .max()
                .unwrap_or(0);
            (sc, h)
        })
        .collect();
    if typed.is_empty() {
        return None;
    }
    typed.sort_by(|a, b| b.0.cmp(&a.0));
    let (score, best) = typed.remove(0);
    if score == 0 {
        return None;
    }
    Some(best)
}

/// Reads a balanced `{...}` literal starting at `start`.
fn read_braces(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    if start >= bytes.len() || bytes[start] != b'{' {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        let ch = b as char;
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn lang_label(key: &str) -> String {
    match key {
        "0" => "Latino".to_string(),
        "1" => "Spanish".to_string(),
        "2" => "Spanish sub".to_string(),
        _ => "Latino".to_string(),
    }
}

/// `(label, embed_url)` entries of a movie page (`is_series == false`) or a season/episode.
fn links_from_fuaa(
    html: &str,
    is_series: bool,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<(String, String)> {
    let Some(pos) = html.find("fom:") else {
        return Vec::new();
    };
    let rest = &html[pos + 4..];
    let Some(brace) = rest.find('{') else {
        return Vec::new();
    };
    let Some(raw) = read_braces(rest, brace) else {
        return Vec::new();
    };
    let cleaned = raw.replace("\\/", "/");
    let Ok(fom) = serde_json::from_str::<Value>(&cleaned) else {
        return Vec::new();
    };

    // Collect the map lang -> {index -> b64}
    let mut lang_maps: Vec<(String, Value)> = Vec::new();
    if is_series {
        let s = season.unwrap_or(1).to_string();
        let e = episode.unwrap_or(1).to_string();
        if let Some(ep) = fom.get(s.as_str()).and_then(|v| v.get(e.as_str())) {
            if let Some(all) = ep.get("all") {
                if let Some(obj) = all.as_object() {
                    for (k, v) in obj {
                        lang_maps.push((k.clone(), v.clone()));
                    }
                }
            } else if ep.is_object() && ep.get("0").is_some() {
                // Some episodes omit the "all" wrapper.
                lang_maps.push((s.clone(), ep.clone()));
            }
        }
    } else if let Some(obj) = fom.as_object() {
        for (k, v) in obj {
            lang_maps.push((k.clone(), v.clone()));
        }
    }

    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (lang_key, map) in lang_maps {
        let label = lang_label(&lang_key);
        let Some(files) = map.as_object() else {
            continue;
        };
        // Prefer the "1" entry (nupload /iframe/?url=<embed>), fall back to any entry carrying an embed.
        let mut ordered: Vec<&Value> = Vec::new();
        if let Some(v) = files.get("1") {
            ordered.push(v);
        }
        for (k, v) in files {
            if k != "1" {
                ordered.push(v);
            }
        }
        for v in ordered {
            let Some(b64) = v.as_str() else { continue };
            let Some(decoded) = b64_decode_str(b64) else {
                continue;
            };
            let Some(embed) = embed_from_wrapper(&decoded) else {
                continue;
            };
            if seen.insert(embed.clone()) {
                out.push((label.clone(), embed));
            }
        }
    }
    out
}

/// Extracts the real embed URL from a nupload.my wrapper (`.../iframe/?url=<encoded>`).
fn embed_from_wrapper(decoded: &str) -> Option<String> {
    if !decoded.starts_with("http") {
        return None;
    }
    if decoded.contains("iframe") && decoded.contains("url=") {
        if let Some(q) = decoded.split_once('?').map(|(_, q)| q) {
            if let Some((_, v)) =
                url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "url")
            {
                if v.starts_with("http") {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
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
    let mut hits: Vec<Hit> = Vec::new();
    for t in &titles {
        if t.trim().is_empty() {
            continue;
        }
        let url = format!("{HOST}/buscar/{}/", encode_path(t));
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
    let Some(best) = pick_best(hits, &titles, meta.is_series()) else {
        return Vec::new();
    };
    let page_url = format!("{HOST}{}", best.path);
    let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 5500).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let entries = links_from_fuaa(&page.text, meta.is_series(), season, episode);
    if entries.is_empty() {
        return Vec::new();
    }
    let _hash = first_capture(r##"(?i)hash:'([^']+)'"##, &page.text);
    let tasks = entries.into_iter().take(6).map(|(label, embed)| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or(Some(720));
            Some(resolved_from_direct("Kindor", direct, &label, q, 73))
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

    const SEARCH_HTML: &str = r##"<div class="lagz">
      <div class="pogd"><div class="gds"><h3 class="pogd_tit"><a href="/pelicula/the-matrix-zgdg/">The Matrix</a></h3></div></div>
      <div class="pogd"><div class="gds"><h3 class="pogd_tit"><a href="/serie/the-great-north-zhzv/">The Great North</a></h3></div></div>
    </div>"##;

    // b64("https://nupload.my/iframe/?url=https%3A%2F%2Fvoe.sx%2Fe%2Fxmxcl3pcmctt")
    const IFrame_B64: &str = "aHR0cHM6Ly9udXBsb2FkLm15L2lmcmFtZS8/dXJsPWh0dHBzJTNBJTJGJTJGdm9lLnN4JTJGZSUyRnhteGNsM3BjbWN0dA==";
    // b64("https://nupload.my/watch/MBUUtnjkOIzrtMhchRZrptVVZmxVmEK4Brn5jGeOU")
    const WATCH_B64: &str =
        "aHR0cHM6Ly9udXBsb2FkLm15L3dhdGNoL01CVVV0bmprT0l6cnRNaGNoUlpycHRWVlpteFZtRUs0QnJuNWpHZU9V";

    #[test]
    fn search_cards() {
        let h = search_hits(SEARCH_HTML);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].path, "/pelicula/the-matrix-zgdg/");
        assert!(!h[0].is_tv);
        assert!(h[1].is_tv);
        let best = pick_best(h, &["the great north".to_string()], true).unwrap();
        assert_eq!(best.path, "/serie/the-great-north-zhzv/");
        assert_eq!(encode_path("matrix reloaded"), "matrix%20reloaded");
    }

    #[test]
    fn movie_fuaa_links() {
        let fom = serde_json::json!({
            "0": {"0": WATCH_B64, "1": IFrame_B64},
            "2": {"0": "aHR0cHM6Ly9udXBsb2FkLm15L2lmcmFtZS8/dXJsPWh0dHBzJTNBJTJGJTJGdm9lLnN4JTJGZSUyRnNlZ3VuZG8=", "1": "aHR0cHM6Ly9udXBsb2FkLm15L2lmcmFtZS8/dXJsPWh0dHBzJTNBJTJGJTJGdm9lLnN4JTJGZSUyRnNlZ3VuZG8="}
        });
        let html = format!(
            r##"<script>fuaa = {{ur: "x", vids: {{"0": "n70g3kzkRJE"}}, fom: {fom}, hash: 'SlI7lCsdWbbt'}};</script>"##
        );
        let e = links_from_fuaa(&html, false, None, None);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].0, "Latino");
        assert_eq!(e[0].1, "https://voe.sx/e/xmxcl3pcmctt");
        assert_eq!(e[1].0, "Spanish sub");
        assert_eq!(e[1].1, "https://voe.sx/e/segundo");
        assert!(embed_from_wrapper("https://nupload.my/watch/ABC").is_none());
        assert_eq!(
            embed_from_wrapper("https://nupload.my/iframe/?url=https%3A%2F%2Fvoe.sx%2Fe%2Fabc")
                .as_deref(),
            Some("https://voe.sx/e/abc")
        );
    }

    #[test]
    fn series_fuaa_links() {
        let fom = serde_json::json!({
            "1": {
                "1": {"all": {"0": {"1": IFrame_B64}, "1": {"1": IFrame_B64}}, "img": "/i.webp"},
                "6": {"all": {"2": {"1": IFrame_B64}}}
            }
        });
        let html = format!(r##"<script>fuaa = {{ur: "x", fom: {fom}, hash: 'abc'}};</script>"##);
        let e = links_from_fuaa(&html, true, Some(1), Some(1));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].0, "Latino");
        assert_eq!(e[0].1, "https://voe.sx/e/xmxcl3pcmctt");
        let e6 = links_from_fuaa(&html, true, Some(1), Some(6));
        assert_eq!(e6.len(), 1);
        assert_eq!(e6[0].0, "Spanish sub");
        assert!(links_from_fuaa(&html, true, Some(9), Some(9)).is_empty());
    }

    #[test]
    fn lang_map() {
        assert_eq!(lang_label("0"), "Latino");
        assert_eq!(lang_label("1"), "Spanish");
        assert_eq!(lang_label("2"), "Spanish sub");
    }
}
