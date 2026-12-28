//! SeriesKao (serieskao.top) scraper.
//! Ported from alfa-addon `channels/serieskao.py`, yuzono/anime-extensions
//! `Serieskao.kt` (rewrite for the 2026-12 redesign) and xuper-plugin/kino-plugin-serieskao.
//! Selectors verified live 2026-12-28.
//!
//! search   GET /search?s=<q>            -> article.card > a.card__link[href=/pelicula|serie|anime/<slug>],
//!                                          .card__title (fallback img alt)
//! movie    GET /pelicula/<slug>         -> button.server-btn[data-url]
//! series   GET /api/episodio/<tipo>/<slug>/<S>/<E>  -> JSON {html:"..."} with button.server-btn[data-url]
//! player   GET /vidurl/<id>/ (same origin) -> `let dataLink = [...]` with AES-256-CBC links
//!              key = sha256(LINK_CHALLENGE + LINK_SALT); link = b64(iv || ciphertext)
//!          older pages -> .OptionsLangDisp li[data-url]
//! + language map: LAT->Latino, ESP->Spanish, SUB/VOSE/JAP/KOR->Spanish sub
//! + external hosts (embed69.org/uqlink.php, etc.) go straight to the shared embed resolver

use super::super::embeds::resolve_embed;
use super::super::http::{
    b64_decode, fetch as http_get, first_capture, norm_title, quality_from_str, unescape_html,
};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use aes::Aes256;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

type Aes256CbcDec = cbc::Decryptor<Aes256>;

const HOST: &str = "https://serieskao.top";

struct Hit {
    path: String,
    title: String,
    is_tv: bool,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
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
    let re = Regex::new(
        r##"(?s)<article class="card">\s*<a href="(/[^"]+)" class="card__link">[\s\S]{0,3000}?(?:class="card__title"[^>]*>([^<]*)|alt="([^"]*)")"##,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in re.captures_iter(html) {
        let path = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let title = caps
            .get(2)
            .or_else(|| caps.get(3))
            .map(|m| unescape_html(m.as_str()).trim().to_string())
            .unwrap_or_default();
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        let is_tv = path.starts_with("/serie/") || path.starts_with("/anime/");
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

/// `button.server-btn[data-url]` values of a movie page or episode html fragment.
fn server_urls(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let Ok(tag_re) = Regex::new(r##"(?s)<button[^>]*>"##) else {
        return out;
    };
    let url_re = Regex::new(r##"(?i)data-url="([^"]+)""##).unwrap();
    for m in tag_re.find_iter(html) {
        let tag = m.as_str();
        if !tag.contains("server-btn") {
            continue;
        }
        if let Some(c) = url_re.captures(tag) {
            let u = unescape_html(&c[1]).trim().to_string();
            if !u.is_empty() && seen.insert(u.clone()) {
                out.push(u);
            }
        }
    }
    out
}

fn lang_label(raw: &str) -> String {
    let l = raw.trim().to_uppercase();
    if l == "LAT" || l == "0" || l.contains("LATINO") {
        "Latino".to_string()
    } else if l == "ESP"
        || l == "CAST"
        || l == "1"
        || l.contains("CASTELLANO")
        || l.contains("ESPAÑOL")
    {
        "Spanish".to_string()
    } else if l == "SUB" || l == "VOSE" || l == "2" || l == "JAP" || l == "KOR" || l.contains("SUB")
    {
        "Spanish sub".to_string()
    } else {
        "Latino".to_string()
    }
}

fn decrypt_link(link: &str, key: &[u8; 32]) -> Option<String> {
    let raw = b64_decode(link.trim())?;
    if raw.len() <= 16 || (raw.len() - 16) % 16 != 0 {
        return None;
    }
    let (iv, ct) = raw.split_at(16);
    let dec = Aes256CbcDec::new_from_slices(key, iv).ok()?;
    let mut buf = ct.to_vec();
    let pt = dec.decrypt_padded_mut::<Pkcs7>(&mut buf).ok()?;
    String::from_utf8(pt.to_vec()).ok()
}

fn link_key(challenge: &str, salt: &str) -> [u8; 32] {
    let digest = Sha256::digest(format!("{challenge}{salt}").as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

fn push_unique(
    out: &mut Vec<(String, String)>,
    seen: &mut std::collections::HashSet<String>,
    label: String,
    url: String,
) {
    if url.starts_with("http") && seen.insert(url.clone()) {
        out.push((label, url));
    }
}

/// Parses a `/vidurl/...` player page: encrypted `let dataLink` list, with the older
/// `.OptionsLangDisp li[data-url]` markup as fallback. Returns `(label, embed_url)`.
fn parse_player_page(html: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 1) Encrypted list: let dataLink = [{"video_language":"LAT","sortedEmbeds":[{"link":"..."}]}];
    if let Some(raw) = first_capture(r##"(?s)let\s+dataLink\s*=\s*(\[.*?\])\s*;"##, html) {
        if let Ok(arr) = serde_json::from_str::<Value>(&raw) {
            let challenge =
                first_capture(r##"LINK_CHALLENGE\s*=\s*'([^']+)'"##, html).unwrap_or_default();
            let salt = first_capture(r##"LINK_SALT\s*=\s*'([^']+)'"##, html).unwrap_or_default();
            let key = if !challenge.is_empty() && !salt.is_empty() {
                Some(link_key(&challenge, &salt))
            } else {
                None
            };
            if let Some(files) = arr.as_array() {
                for file in files {
                    let label = lang_label(
                        file.get("video_language")
                            .and_then(|v| v.as_str())
                            .unwrap_or("LAT"),
                    );
                    let embeds = file
                        .get("sortedEmbeds")
                        .and_then(|v| v.as_array())
                        .or_else(|| file.get("embeds").and_then(|v| v.as_array()));
                    let Some(embeds) = embeds else { continue };
                    for e in embeds {
                        let server = e
                            .get("servername")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        if server == "download" {
                            continue;
                        }
                        let Some(link) = e.get("link").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let decoded = if link.starts_with("http") {
                            Some(link.to_string())
                        } else {
                            key.as_ref().and_then(|k| decrypt_link(link, k))
                        };
                        if let Some(u) = decoded {
                            push_unique(&mut out, &mut seen, label.clone(), u.trim().to_string());
                        }
                    }
                }
            }
        }
    }

    // 2) Older/plain player: .OptionsLangDisp li[data-lang][data-url] with <span>server</span>
    if out.is_empty() {
        if let Ok(re) =
            Regex::new(r##"(?s)<li([^>]*)data-url="([^"]+)"([^>]*)>([\s\S]{0,400}?)</li>"##)
        {
            for caps in re.captures_iter(html) {
                let attrs = format!(
                    "{} {}",
                    caps.get(1).map(|m| m.as_str()).unwrap_or(""),
                    caps.get(3).map(|m| m.as_str()).unwrap_or("")
                );
                if attrs.to_lowercase().contains("data-download") {
                    continue;
                }
                let lang =
                    first_capture(r##"(?i)data-lang="([^"]*)""##, &attrs).unwrap_or_default();
                let url = unescape_html(caps.get(2).map(|m| m.as_str()).unwrap_or(""))
                    .trim()
                    .to_string();
                push_unique(&mut out, &mut seen, lang_label(&lang), url);
            }
        }
    }
    out
}

async fn resolve_vidurl(client: &reqwest::Client, url: &str, referer: &str) -> Vec<ResolvedStream> {
    let Some(page) = http_get(&client, url, Some(referer), 5000).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let entries = parse_player_page(&page.text);
    let tasks = entries.into_iter().take(8).map(|(label, embed)| {
        let client = client.clone();
        let page_url = url.to_string();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or(Some(720));
            Some(resolved_from_direct("SeriesKao", direct, &label, q, 76))
        }
    });
    futures_util::future::join_all(tasks)
        .await
        .into_iter()
        .flatten()
        .collect()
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
        let url = format!("{HOST}/search?s={}", urlencode(t));
        let Some(res) = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await else {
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

    // Collect server button URLs: movie pages have them inline, series come from the episode API.
    let servers: Vec<String> = if meta.is_series() {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let api = format!("{HOST}/api/episodio{}/{s}/{e}", best.path);
        let Some(res) = http_get(&client, &api, Some(&format!("{HOST}{}", best.path)), 5000).await
        else {
            return Vec::new();
        };
        if res.status != 200 {
            return Vec::new();
        }
        let html = serde_json::from_str::<Value>(&res.text)
            .ok()
            .and_then(|v| {
                v.get("html")
                    .and_then(|h| h.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or(res.text.clone());
        server_urls(&html)
    } else {
        let page_url = format!("{HOST}{}", best.path);
        let Some(page) = http_get(&client, &page_url, Some(&format!("{HOST}/")), 5000).await else {
            return Vec::new();
        };
        if page.status != 200 {
            return Vec::new();
        }
        server_urls(&page.text)
    };
    if servers.is_empty() {
        return Vec::new();
    }

    let page_ref = format!("{HOST}{}", best.path);
    let mut tasks = Vec::new();
    for srv in servers.into_iter().take(5) {
        let client = client.clone();
        let page_ref = page_ref.clone();
        tasks.push(async move {
            let abs = if srv.starts_with("http") {
                srv.clone()
            } else {
                format!("{HOST}{srv}")
            };
            if srv.contains("/vidurl/") {
                return resolve_vidurl(&client, &abs, &page_ref).await;
            }
            match resolve_embed(&client, &abs, Some(&page_ref)).await {
                Some(direct) => {
                    let q = quality_from_str(&abs).or(Some(720));
                    vec![resolved_from_direct("SeriesKao", direct, "Latino", q, 76)]
                }
                None => Vec::new(),
            }
        });
    }
    let results = futures_util::future::join_all(tasks).await;
    results.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_HTML: &str = r##"<div class="grid">
    <article class="card">    <a href="/pelicula/matrix" class="card__link">       <figure class="card__poster">                    <img src="https://image.tmdb.org/t/p/w200/x.jpg" alt="Matrix" />          <div class="card__overlay"></div>          <span class="card__rating">8</span></figure>
        <h3 class="card__title">Matrix</h3>    </a></article>
    <article class="card">    <a href="/serie/breaking-bad" class="card__link">       <figure class="card__poster"><img src="x.jpg" alt="Breaking Bad" /></figure>
        <h3 class="card__title">Breaking Bad</h3>    </a></article></div>"##;

    // AES-256-CBC (key = sha256(challenge+salt), blob = iv||ct) of "https://voe.sx/e/abc123"
    const ENC_LINK: &str = "ABEiM0RVZneImaq7zN3u/xkPKWIbfrXY7AYuUiGFYM1hfUxXn4rvIcrVl+uqkfD1";
    const CHALLENGE: &str = "0268d6ba17a48bec4d974562502b03a6";
    const SALT: &str = "6d07665b9850a0db";

    #[test]
    fn search_cards() {
        let h = search_hits(SEARCH_HTML);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].path, "/pelicula/matrix");
        assert_eq!(h[0].title, "Matrix");
        assert!(!h[0].is_tv);
        assert!(h[1].is_tv);
        let best = pick_best(h, &["breaking bad".to_string()], true).unwrap();
        assert_eq!(best.path, "/serie/breaking-bad");
        assert!(pick_best(search_hits(SEARCH_HTML), &["no existe".to_string()], false).is_none());
    }

    #[test]
    fn server_buttons_and_labels() {
        let html = r##"<div class="player-box__servers"><button class="server-btn active" data-url="/vidurl/tt0133093/" type="button">Embed69</button>
        <button class="server-btn " data-url="https://embed69.org/uqlink.php?id=u7esvnw8mcra" type="button">Embed69</button></div>"##;
        let urls = server_urls(html);
        assert_eq!(
            urls,
            vec![
                "/vidurl/tt0133093/",
                "https://embed69.org/uqlink.php?id=u7esvnw8mcra"
            ]
        );
        assert_eq!(lang_label("LAT"), "Latino");
        assert_eq!(lang_label("ESP"), "Spanish");
        assert_eq!(lang_label("SUB"), "Spanish sub");
        assert_eq!(lang_label("JAP"), "Spanish sub");
    }

    #[test]
    fn decrypt_data_link() {
        let key = link_key(CHALLENGE, SALT);
        assert_eq!(
            hex::encode(key),
            "54d824878a76f1f37d15b39145285dff98ac067420979ac0e53b7abf48ad1c70"
        );
        assert_eq!(
            decrypt_link(ENC_LINK, &key).as_deref(),
            Some("https://voe.sx/e/abc123")
        );

        let html = format!(
            r##"<script>let dataLink = [{{"file_id":1,"video_language":"LAT","sortedEmbeds":[{{"servername":"vidhigh","link":"{ENC_LINK}","type":"video"}},{{"servername":"voe","link":"https://voe.sx/e/direct1","type":"video"}}],"downloadEmbeds":[{{"servername":"voe","link":"X"}}]}},{{"file_id":2,"video_language":"ESP","sortedEmbeds":[{{"servername":"streamwish","link":"{ENC_LINK}"}}]}}];
            const LINK_CHALLENGE = '{CHALLENGE}'; const LINK_SALT = '{SALT}';</script>"##
        );
        let entries = parse_player_page(&html);
        // The ESP entry resolves to the same URL as the LAT entry, so URL-dedupe keeps only one.
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "Latino");
        assert_eq!(entries[0].1, "https://voe.sx/e/abc123");
        assert_eq!(entries[1].1, "https://voe.sx/e/direct1");
    }

    #[test]
    fn plain_player_hosters() {
        let html = r##"<div class="OptionsLangDisp">
          <ul><li data-lang="LAT" data-url="https://vidhide.com/embed/abc"><span>VidHide</span></li>
          <li data-lang="ESP" data-url="https://voe.sx/e/zzz" data-download="1"><span>VOE</span></li>
          <li data-lang="SUB" data-url="https://streamwish.to/e/qqq"><span>StreamWish</span></li></ul></div>"##;
        let e = parse_player_page(html);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].0, "Latino");
        assert_eq!(e[0].1, "https://vidhide.com/embed/abc");
        assert_eq!(e[1].0, "Spanish sub");
    }
}
