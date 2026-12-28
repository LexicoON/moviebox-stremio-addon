//! RepelisHD (cinehdplus.red / repelishd.city) scraper.
//! The site is a Next.js app that only embeds the network's own player
//! (`playlatinsrc.co/{movie|serial}/<imdb>`), which exposes a small JSON API.
//! Ported from live probing 2026-12-28 + alfa-addon `channels/repelishd.py`
//! (same network: cinehdplus.surf / repelishd.cam) + xuper-plugin/kino-plugin-cinehdplus.
//!
//! flow: GET https://playlatinsrc.co/movie/<imdb>?lang=latino   (or /serial/<imdb>)
//!          -> inline script has `token: "<b64>.<hmac>"` and `type: 'movie'|'tv'`
//!       POST https://playlatinsrc.co/api/embed-links  {"type","id","token"}
//!          -> movie: {sources:[{name,url,version,rank}]}
//!          -> tv:    {tv:{version,seasons:[{season_number,episodes:[{episode_number,sources:[...]}]}]}}
//!       each source url is an embed (dropload/doodstream/mxdrop/...) -> shared embed resolver

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, first_capture, quality_from_str};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use serde_json::Value;

const PLAYER: &str = "https://playlatinsrc.co";

fn version_label(v: &str) -> String {
    let l = v.to_lowercase();
    if l.contains("latino") || l.contains("lat") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("espa") || l.contains("cast") {
        "Spanish".to_string()
    } else if l.contains("sub") || l.contains("vose") {
        "Spanish sub".to_string()
    } else {
        "Latino".to_string()
    }
}

struct Token {
    token: String,
    kind: String,
}

fn parse_token(html: &str) -> Option<Token> {
    let token = first_capture(r##"(?i)token:\s*["']([^"']+)["']"##, html)?;
    let kind = first_capture(r##"(?i)type:\s*['"]([a-z]+)['"]"##, html)
        .unwrap_or_else(|| "movie".to_string());
    Some(Token { token, kind })
}

fn push_link(
    out: &mut Vec<(String, String)>,
    seen: &mut std::collections::HashSet<String>,
    label: String,
    url: String,
) {
    if url.starts_with("http") && seen.insert(url.clone()) {
        out.push((label, url));
    }
}

/// `(label, embed_url)` from the `/api/embed-links` JSON payload.
fn parse_links(
    payload: &Value,
    is_series: bool,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if payload.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return out;
    }
    if is_series {
        let Some(tv) = payload.get("tv") else {
            return out;
        };
        let label = version_label(
            tv.get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("latino"),
        );
        let want_s = season.unwrap_or(1);
        let want_e = episode.unwrap_or(1);
        let Some(seasons) = tv.get("seasons").and_then(|v| v.as_array()) else {
            return out;
        };
        for s in seasons {
            let sn = s.get("season_number").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if sn != want_s {
                continue;
            }
            let Some(eps) = s.get("episodes").and_then(|v| v.as_array()) else {
                continue;
            };
            for ep in eps {
                let en = ep
                    .get("episode_number")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if en != want_e {
                    continue;
                }
                if let Some(srcs) = ep.get("sources").and_then(|v| v.as_array()) {
                    for src in srcs {
                        let url = src
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        push_link(&mut out, &mut seen, label.clone(), url);
                    }
                }
            }
        }
    } else if let Some(srcs) = payload.get("sources").and_then(|v| v.as_array()) {
        for src in srcs {
            let url = src
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let ver = src
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("latino");
            push_link(&mut out, &mut seen, version_label(ver), url);
        }
    }
    out
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let imdb = meta.imdb_id.trim().to_string();
    if !imdb.starts_with("tt") || imdb.len() < 5 {
        return Vec::new();
    }
    let path = if meta.is_series() {
        format!("/serial/{imdb}")
    } else {
        format!("/movie/{imdb}")
    };
    let page_url = format!("{PLAYER}{path}?lang=latino");
    let Some(page) = http_get(&client, &page_url, Some(&format!("{PLAYER}/")), 5500).await else {
        return Vec::new();
    };
    if page.status != 200 {
        return Vec::new();
    }
    let Some(tk) = parse_token(&page.text) else {
        return Vec::new();
    };
    let kind = if tk.kind == "tv" || meta.is_series() {
        "tv"
    } else {
        "movie"
    };

    let payload = client
        .post(format!("{PLAYER}/api/embed-links"))
        .timeout(std::time::Duration::from_millis(5500))
        .header("User-Agent", super::super::http::BROWSER_UA)
        .header("Accept", "application/json")
        .header("Origin", PLAYER)
        .header("Referer", page_url.as_str())
        .json(&serde_json::json!({ "type": kind, "id": imdb, "token": tk.token }))
        .send()
        .await
        .ok()
        .and_then(|r| {
            if r.status().is_success() {
                Some(r)
            } else {
                None
            }
        });
    let Some(resp) = payload else {
        return Vec::new();
    };
    let Ok(json) = resp.json::<Value>().await else {
        return Vec::new();
    };

    let entries = parse_links(&json, kind == "tv", season, episode);
    if entries.is_empty() {
        return Vec::new();
    }
    let tasks = entries.into_iter().take(8).map(|(label, embed)| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or(Some(720));
            Some(resolved_from_direct("RepelisHD", direct, &label, q, 74))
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

    const PAGE_HTML: &str = r##"<script>
      fetch('/api/embed-links', { method: 'POST', body: JSON.stringify({ type: 'movie', id: "tt0133093", token: "bW92aWV8dHQwMTMzMDkzfDB8MHwxNzk4NDM0MjIw.da777040de1d28b3b7cc48582585700cd7c890d896566d8c4aec55fd7cb5e3c7" }) })
    </script>"##;

    const MOVIE_JSON: &str = r##"{"ok":true,"type":"movie","sources":[
      {"id":"dropload-io-15-latino","name":"dropload.io","url":"https://dr0pstream.com/e/b3ldp7j7c4b8","version":"latino","rank":1},
      {"id":"doodstream-com-6-castellano","name":"doodstream.com","url":"https://doodstream.com/e/xyz","version":"castellano","rank":2},
      {"id":"voe-1-sub","name":"voe","url":"https://voe.sx/e/sub1","version":"subtitulo","rank":3}
    ]}"##;

    const TV_JSON: &str = r##"{"ok":true,"type":"tv","tv":{"title":"Seinfeld","version":"latino","seasons":[
      {"season_number":1,"episodes":[
        {"episode_number":1,"title":"Piloto","sources":[{"id":"dropload","name":"dropload.io","url":"https://dr0pstream.com/e/55sz376e7f3p","rank":1}]},
        {"episode_number":2,"title":"Dos","sources":[{"id":"dood","name":"doodstream.com","url":"https://doodstream.com/e/ep2","rank":1}]}
      ]},
      {"season_number":2,"episodes":[{"episode_number":1,"sources":[{"url":"https://doodstream.com/e/s2e1"}]}]}
    ]}}"##;

    #[test]
    fn token_from_player_page() {
        let tk = parse_token(PAGE_HTML).unwrap();
        assert_eq!(tk.kind, "movie");
        assert!(tk.token.starts_with("bW92aWV8dHQwMTMzMDkz"));
        assert!(parse_token("<html>nothing</html>").is_none());
    }

    #[test]
    fn movie_and_tv_links() {
        let m: Value = serde_json::from_str(MOVIE_JSON).unwrap();
        let e = parse_links(&m, false, None, None);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].0, "Latino");
        assert_eq!(e[0].1, "https://dr0pstream.com/e/b3ldp7j7c4b8");
        assert_eq!(e[1].0, "Spanish");
        assert_eq!(e[2].0, "Spanish sub");

        let tv: Value = serde_json::from_str(TV_JSON).unwrap();
        let e1 = parse_links(&tv, true, Some(1), Some(2));
        assert_eq!(e1.len(), 1);
        assert_eq!(e1[0].0, "Latino");
        assert_eq!(e1[0].1, "https://doodstream.com/e/ep2");
        let e2 = parse_links(&tv, true, Some(2), Some(1));
        assert_eq!(e2.len(), 1);
        assert_eq!(e2[0].1, "https://doodstream.com/e/s2e1");
        assert!(parse_links(&tv, true, Some(3), Some(1)).is_empty());
    }

    #[test]
    fn version_labels() {
        assert_eq!(version_label("latino"), "Latino");
        assert_eq!(version_label("castellano"), "Spanish");
        assert_eq!(version_label("subtitulado"), "Spanish sub");
    }
}
