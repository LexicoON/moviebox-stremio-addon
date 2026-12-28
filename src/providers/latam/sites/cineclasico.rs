//! CineClasico (Multi Bridge channel id `okru`) — ok.ru video search scraper.
//! Multi Bridge serves this channel from ok.ru: its streams are ok.ru player links
//! (`⚡ Ok.ru · 1080p`, proxy user-agent only), so the lookup is an ok.ru public video search
//! followed by the shared ok.ru embed resolver (`https://ok.ru/videoembed/<id>`).
//!
//! search  GET https://ok.ru/video/search/<query>   (path form works anonymously; the
//!         `?st.query=` form returns only a generic feed)
//!         -> escaped JSON in `data-props`: "movie":{"href":"/video/<id>","provider":"...","title":"..."}
//! embed   GET https://ok.ru/videoembed/<id> -> hlsManifestUrl -> direct
//! Queries are run as "<title> <year>" (and plain "<title>"), because ok.ru titles are often
//! Russian/transliterated: "Matrisa/The Matrix (1999)" matches on tokens.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, norm_title, quality_from_str, unescape_html};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const OK_HOST: &str = "https://ok.ru";

#[derive(Clone)]
struct Hit {
    id: String,
    title: String,
    provider: String,
}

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
    let common = c.iter().filter(|t| q.contains(t)).count();
    let cover_q = common as f64 / q.len() as f64;
    let cover_c = common as f64 / c.len() as f64;
    if cover_q >= 0.99 && cover_c >= 0.5 {
        100
    } else if cover_q >= 0.75 && cover_c >= 0.4 {
        (70.0 + 30.0 * cover_q) as u32
    } else if cover_q >= 0.6 && cover_c >= 0.7 {
        (50.0 + 30.0 * cover_q) as u32
    } else {
        0
    }
}

fn decode_json_string(raw: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{raw}\"")).unwrap_or_else(|_| raw.to_string())
}

fn is_junk_title(title: &str) -> bool {
    let l = title.to_lowercase();
    [
        "soundtrack",
        "trailer",
        "making of",
        "featurette",
        "interview",
        "репортаж",
        "саундтрек",
        "трейлер",
    ]
    .iter()
    .any(|w| l.contains(w))
}

/// Video hits of an ok.ru `/video/search/<q>` page.
fn search_hits(html: &str) -> Vec<Hit> {
    let unescaped = unescape_html(html);
    let re = Regex::new(
        r##""movie":\{"href":"/video/(\d+)","id":"\d+","provider":"([^"]*)","title":"((?:[^"\\]|\\.)*)""##,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for caps in re.captures_iter(&unescaped) {
        let id = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let provider = caps
            .get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let title = decode_json_string(caps.get(3).map(|m| m.as_str()).unwrap_or(""));
        if id.is_empty() || !seen.insert(id.clone()) || is_junk_title(&title) {
            continue;
        }
        out.push(Hit {
            id,
            title,
            provider,
        });
    }
    out
}

fn pick_best(hits: Vec<Hit>, queries: &[String]) -> Option<Hit> {
    let mut ranked: Vec<(u32, u32, Hit)> = hits
        .into_iter()
        .map(|h| {
            let sc = queries
                .iter()
                .map(|q| title_score(&h.title, q))
                .max()
                .unwrap_or(0);
            // Movie uploads (Partner/Odkl) beat re-hosted YouTube clips on ties.
            let prov_rank = if h.provider.eq_ignore_ascii_case("YoutubeUser") {
                0
            } else {
                1
            };
            (sc, prov_rank, h)
        })
        .filter(|(sc, _, _)| *sc > 0)
        .collect();
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let (_, _, best) = ranked.remove(0);
    Some(best)
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    _season: Option<u32>,
    _episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let mut queries: Vec<String> = Vec::new();
    for t in &titles {
        if t.trim().is_empty() {
            continue;
        }
        if let Some(y) = meta.year {
            queries.push(format!("{} {}", t.trim(), y));
        }
        queries.push(t.trim().to_string());
    }
    if queries.is_empty() {
        return Vec::new();
    }

    let mut hits: Vec<Hit> = Vec::new();
    for q in &queries {
        let url = format!("{OK_HOST}/video/search/{}", encode_path(q));
        let Some(res) = http_get(&client, &url, Some(&format!("{OK_HOST}/")), 5500).await else {
            continue;
        };
        if res.status != 200 {
            continue;
        }
        hits = search_hits(&res.text);
        if pick_best(hits.clone(), &queries).is_some() {
            break;
        }
    }
    let Some(best) = pick_best(hits, &queries) else {
        return Vec::new();
    };

    let embed = format!("{OK_HOST}/videoembed/{}", best.id);
    let Some(direct) = resolve_embed(&client, &embed, Some(&format!("{OK_HOST}/"))).await else {
        return Vec::new();
    };
    let q = quality_from_str(&best.title).or(Some(720));
    vec![resolved_from_direct("CineClasico", direct, "Latino", q, 70)]
}

#[cfg(test)]
mod tests {
    use super::*;

    // `data-props` is HTML-escaped in the real page; unescape_html turns &quot; back into quotes.
    fn fixture() -> String {
        let props = r#"{"videos":{"list":[
          {"name":"Matrix 1999 Soundtrack","openMovieLink":"/video/1?st._aid=x","movie":{"href":"/video/1","id":"1","provider":"UploadedODKL","title":"Matrix 1999 Soundtrack"}},
          {"name":"Matrisa/The Matrix (1999)","openMovieLink":"/video/16305047276216?st._aid=x","movie":{"href":"/video/16305047276216","id":"16305047276216","provider":"UploadedODKL","title":"Matrisa/The Matrix (1999)"}},
          {"name":"Another Matrix movie","openMovieLink":"/video/2?st._aid=x","movie":{"href":"/video/2","id":"2","provider":"YoutubeUser","title":"Another Matrix movie"}}
        ]}}"#;
        props.replace('"', "&quot;")
    }

    #[test]
    fn parses_escaped_video_list() {
        let html = format!(
            r#"<video-search-result data-props="{}"></video-search-result>"#,
            fixture()
        );
        let hits = search_hits(&html);
        assert_eq!(hits.len(), 2); // soundtrack entry dropped
        assert_eq!(hits[0].id, "16305047276216");
        assert_eq!(hits[0].title, "Matrisa/The Matrix (1999)");
        assert_eq!(hits[1].provider, "YoutubeUser");
    }

    #[test]
    fn picks_title_with_year() {
        let html = format!(r#"<div data-props="{}"></div>"#, fixture());
        let hits = search_hits(&html);
        let queries = vec!["Matrix 1999".to_string()];
        let best = pick_best(hits.clone(), &queries).unwrap();
        assert_eq!(best.id, "16305047276216"); // exact cover beats the partial "Another Matrix movie"
        assert!(pick_best(
            search_hits(&format!(r#"<div data-props="{}"></div>"#, fixture())),
            &["Interestelar".to_string()]
        )
        .is_none());
        assert_eq!(encode_path("matrix 1999"), "matrix%201999");
        assert_eq!(title_score("Matrisa/The Matrix (1999)", "Matrix 1999"), 100);
    }
}
