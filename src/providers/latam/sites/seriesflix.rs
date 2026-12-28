//! SeriesFlix / PelisFlixHD scraper.
//! Ported from latinuvio-V2 `providers/seriesflix.js` (layout verified live 2026-12-27; the old
//! `pelisflixhd1.online` domain now redirects to `pelisflixhd.love`, reqwest follows it).
//!
//! lookup   probe /episodio/<slug>-<S>x<E>[/] (tv) or /pelicula/<slug>[/] (movie), plus -<year> variants
//! page     <li class="tab-video-item"> ... alt="audio Latino|Español Castellano|Subtitulado"
//!              <li data-server="<base64(embed url)>">
//! embeds   base64 -> https://nupload.my/watch/<id>   (obfuscated player, resolved inline)
//!                  -> https://nupload.my/iframe/?url=<embed>  (inner embed goes to the shared resolver)

use super::super::embeds::{resolve_embed, DirectLink};
use super::super::http::{all_captures, b64_decode_str, fetch as http_get, first_capture, quality_from_str, slugify, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://pelisflixhd1.online";

fn slug_of(title: &str) -> String {
    slugify(&title.replace('&', " y "))
}

fn lang_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("español") || l.contains("espanol") {
        "Spanish".to_string()
    } else if l.contains("sub") {
        "Spanish sub".to_string()
    } else {
        "Latino".to_string()
    }
}

fn candidate_urls(titles: &[String], year: Option<u16>, is_tv: bool, season: u32, episode: u32) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in titles.iter().take(2) {
        let v = slug_of(t);
        if v.is_empty() {
            continue;
        }
        let (a, b) = if is_tv {
            (format!("{HOST}/episodio/{v}-{season}x{episode}/"), year.map(|y| format!("{HOST}/episodio/{v}-{y}-{season}x{episode}/")))
        } else {
            (format!("{HOST}/pelicula/{v}/"), year.map(|y| format!("{HOST}/pelicula/{v}-{y}/")))
        };
        if !out.contains(&a) {
            out.push(a);
        }
        if let Some(b) = b {
            if !out.contains(&b) {
                out.push(b);
            }
        }
    }
    out
}

/// (language label, base64 server list) per `tab-video-item` block.
fn parse_blocks(html: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let re = Regex::new(r##"(?is)<li class="tab-video-item">([\s\S]*?)</ul>\s*</li>"##).unwrap();
    for caps in re.captures_iter(html) {
        let block = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let label = first_capture(r##"(?i)alt="audio ([^"]+)""##, block)
            .map(|l| lang_label(&l))
            .unwrap_or_else(|| "Latino".to_string());
        let servers: Vec<String> = all_captures(r##"(?i)data-server="([^"]+)""##, block)
            .iter()
            .filter_map(|c| c.get(1).cloned())
            .collect();
        if !servers.is_empty() {
            out.push((label, servers));
        }
    }
    out
}

/// base64 -> embed URL list.
fn decode_servers(servers: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for s in servers {
        if let Some(url) = b64_decode_str(s) {
            let url = unescape_html(url.trim());
            if url.starts_with("http") && !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

/// nupload.my wraps the real player as `/iframe/?url=<embed>`.
fn unwrap_nupload_iframe(url: &str) -> Option<String> {
    if !url.contains("nupload.my/iframe") {
        return None;
    }
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    let (_, inner) = url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "url")?;
    let inner = inner.into_owned();
    if inner.starts_with("http") {
        Some(inner)
    } else {
        None
    }
}

/// Port of `resolveNupload`: the watch page hides the final URL as a per-char offset array + `sesz` token.
async fn resolve_nupload(client: &reqwest::Client, embed: &str) -> Option<DirectLink> {
    let res = http_get(&client, embed, Some("https://nupload.my/"), 6000).await?;
    if res.status != 200 {
        return None;
    }
    let html = res.text;
    let var = first_capture(r##"([A-Za-z]+)\.forEach\s*\(function\s+\w+\s*\(value\)\s*\{[^}]+atob"##, &html)?;
    let offset = first_capture(&format!(r##"{var}\.forEach[^-]+-\s*(\d+)"##), &html)?.parse::<i64>().ok()?;
    let arr = first_capture(&format!(r##"var\s+{var}\s*=\s*(\[[^\]]+\])"##), &html)?;
    let values: Vec<String> = serde_json::from_str(&arr).ok()?;
    let mut file_url = String::new();
    for v in values {
        let decoded = b64_decode_str(&v)?;
        let digits: String = decoded.chars().filter(|c| c.is_ascii_digit()).collect();
        let code = digits.parse::<i64>().ok()? - offset;
        file_url.push(char::from_u32(code as u32)?);
    }
    let sesz = first_capture(r##"var sesz\s*=\s*"([^"]+)""##, &html)?;
    if !file_url.starts_with("http") {
        return None;
    }
    let final_url = format!("{file_url}?s={sesz}");
    let follow = http_get(&client, &final_url, Some("https://nupload.my/"), 6000).await?;
    if follow.status < 200 || follow.status >= 400 {
        return None;
    }
    let url = follow.url;
    let is_hls = url.to_ascii_lowercase().contains(".m3u8");
    Some(DirectLink { url, is_hls, referer: Some("https://nupload.my/".to_string()), user_agent: None, cookie: None , extra_headers: vec![], })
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
    let urls = candidate_urls(&titles, meta.year, meta.is_series(), season.unwrap_or(1), episode.unwrap_or(1));
    if urls.is_empty() {
        return Vec::new();
    }
    let probes: Vec<_> = urls
        .into_iter()
        .map(|url| {
            let client = client.clone();
            async move {
                let res = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await?;
                if res.status == 200 && res.text.contains("data-server") {
                    Some((url, res.text))
                } else {
                    None
                }
            }
        })
        .collect();
    let Some((page_url, html)) = futures_util::future::join_all(probes).await.into_iter().flatten().next() else {
        return Vec::new();
    };

    let blocks = parse_blocks(&html);
    let mut out = Vec::new();
    // Latino first, then Castellano / Sub — stop as soon as one language resolves (same as the JS provider).
    for (label, servers) in blocks.into_iter().take(3) {
        let mut got: Vec<ResolvedStream> = Vec::new();
        for embed in decode_servers(&servers).into_iter().take(4) {
            let direct = match resolve_nupload(client, &embed).await {
                Some(d) => Some(d),
                None => {
                    if let Some(inner) = unwrap_nupload_iframe(&embed) {
                        resolve_embed(&client, &inner, Some(&page_url)).await
                    } else {
                        resolve_embed(&client, &embed, Some(&page_url)).await
                    }
                }
            };
            if let Some(direct) = direct {
                let q = quality_from_str(&direct.url).or_else(|| quality_from_str(&embed));
                got.push(resolved_from_direct("SeriesFlix", direct, &label, q, 76));
            }
        }
        if !got.is_empty() {
            out.extend(got);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_and_base64_servers() {
        let html = r##"<li class="tab-video-item"><div><img alt="audio Latino"><div class="tab-item-name">Latino</div></div>
            <ul><li data-server="aHR0cHM6Ly9udXBsb2FkLm15L3dhdGNoLzdLYWJj"><span>Opción 1</span></li></ul></li>
          <li class="tab-video-item"><div><img alt="audio Español Castellano"></div>
            <ul><li data-server="aHR0cHM6Ly9udXBsb2FkLm15L2lmcmFtZS8/dXJsPWh0dHBzJTNBJTJGJTJGdm9lLnN4JTJGZSUyRnR1Z3o="></li></ul></li>"##;
        let b = parse_blocks(html);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].0, "Latino");
        assert_eq!(b[1].0, "Spanish");
        let d = decode_servers(&b[0].1);
        assert_eq!(d, vec!["https://nupload.my/watch/7Kabc".to_string()]);
        let d2 = decode_servers(&b[1].1);
        assert_eq!(unwrap_nupload_iframe(&d2[0]).unwrap(), "https://voe.sx/e/tugz");
    }

    #[test]
    fn candidate_urls_by_type() {
        let tv = candidate_urls(&["Breaking Bad".to_string()], Some(2008), true, 1, 1);
        assert_eq!(tv[0], "https://pelisflixhd1.online/episodio/breaking-bad-1x1/");
        assert!(tv.contains(&"https://pelisflixhd1.online/episodio/breaking-bad-2008-1x1/".to_string()));
        let mv = candidate_urls(&["Rápidos y Furiosos & CIA".to_string()], None, false, 0, 0);
        assert_eq!(mv, vec!["https://pelisflixhd1.online/pelicula/rapidos-y-furiosos-y-cia/".to_string()]);
        assert_eq!(lang_label("audio Subtitulado"), "Spanish sub");
    }
}
