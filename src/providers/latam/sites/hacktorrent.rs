//! HackTorrent (hacktorrent.cc) — torrent-only channel (magnets).
//!
//! WordPress "wpreact" JSON API (verified live 2026-12-28), all GET with a browser UA:
//!   /wp-json/wpreact/v1/search?query=<q>&posts_per_page=36&page=1
//!       -> {"results":[{id, slug, title, original_title, year, type:"pelicula"|"serie"|"anime",
//!                       language:"Latino"|"Castellano", ...}]}
//!   /wp-json/wpreact/v1/movie/<slug>
//!       -> {..., "downloads":[{"quality":"web-dl 1080p","size":"9.06 GB",
//!                              "language":"latino/inglés","download_type":"link"|"dual",
//!                              "download_link":"magnet:?xt=urn:btih:..."}]}
//!   /wp-json/wpreact/v1/serie/<slug>/related/
//!       -> {"downloads":[{"season":1,"episode":1,"quality":"web-dl 1080p","size":"2.68 GB",
//!                          "language":"Latino","download_link":"..."}], "embeds":[...]}
//!
//! Movies expose direct magnets. Series episodes currently point at `acortalink.net` short
//! links (encrypted, ad-gated) instead of magnets, so they are filtered out until the site
//! switches those rows back to `magnet:`; the parser already accepts magnets for series so
//! nothing else needs to change when that happens. Ported from alfa-addon
//! `channels/hacktorrent.py` + live API probing.

use super::super::http::{fetch_json, norm_title, quality_from_str, unescape_html};
use super::super::LatamMeta;
use crate::cache::ResolvedStream;
use crate::torrent::is_magnet_url;
use regex::Regex;

const HOST: &str = "https://hacktorrent.cc";
const SEARCH_LIMIT: usize = 10;

#[derive(Debug, Clone)]
struct Post {
    slug: String,
    title: String,
    original_title: String,
    year: i64,
    kind: String,
    language: String,
}

impl Post {
    fn is_series(&self) -> bool {
        let k = self.kind.to_ascii_lowercase();
        k == "serie" || k == "series" || k == "anime" || k == "tvshow"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Download {
    quality: String,
    size: String,
    language: String,
    download_type: String,
    season: Option<u32>,
    episode: Option<u32>,
    link: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn jstr(v: &serde_json::Value, key: &str) -> String {
    match v.get(key) {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn jnum(v: Option<&serde_json::Value>) -> Option<u32> {
    match v? {
        serde_json::Value::Number(n) => n.as_u64().map(|x| x as u32),
        serde_json::Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn parse_search(json: &serde_json::Value) -> Vec<Post> {
    let Some(results) = json.get("results").and_then(|r| r.as_array()) else {
        return Vec::new();
    };
    results
        .iter()
        .filter_map(|r| {
            let slug = jstr(r, "slug");
            let title = jstr(r, "title");
            if slug.is_empty() || title.is_empty() {
                return None;
            }
            let year = jstr(r, "year").parse::<i64>().ok().unwrap_or(0);
            Some(Post {
                slug,
                title,
                original_title: jstr(r, "original_title"),
                year,
                kind: jstr(r, "type"),
                language: jstr(r, "language"),
            })
        })
        .collect()
}

fn parse_downloads(
    json: &serde_json::Value,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<Download> {
    let Some(rows) = json.get("downloads").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|d| {
            let link = unescape_html(&jstr(d, "download_link"));
            if link.is_empty() {
                return None;
            }
            let dl_season = jnum(d.get("season"));
            let dl_episode = jnum(d.get("episode"));
            if let (Some(s), Some(e)) = (season, episode) {
                // Series rows carry season/episode; movie rows do not.
                if dl_season.is_some() || dl_episode.is_some() {
                    if dl_season != Some(s) || dl_episode != Some(e) {
                        return None;
                    }
                }
            } else if dl_season.is_some() || dl_episode.is_some() {
                // Series rows without an episode request are not usable.
                return None;
            }
            Some(Download {
                quality: jstr(d, "quality"),
                size: jstr(d, "size"),
                language: jstr(d, "language"),
                download_type: jstr(d, "download_type"),
                season: dl_season,
                episode: dl_episode,
                link,
            })
        })
        .collect()
}

fn score_post(post: &Post, titles_norm: &[String], wanted_series: bool, wanted_year: i64) -> i32 {
    if post.is_series() != wanted_series {
        return -1;
    }
    let title = norm_title(&post.title);
    let original = norm_title(&post.original_title);
    if title.is_empty() {
        return -1;
    }
    let exact = titles_norm
        .iter()
        .any(|t| !t.is_empty() && (*t == title || (!original.is_empty() && *t == original)));
    let loose = titles_norm.iter().any(|t| {
        t.len() >= 3
            && (title.contains(t.as_str())
                || t.contains(title.as_str())
                || (!original.is_empty()
                    && (original.contains(t.as_str()) || t.contains(original.as_str()))))
    });
    let mut score = 0;
    if exact {
        score += 100;
    } else if loose {
        score += 40;
    } else {
        return -1;
    }
    if post.is_series() == wanted_series {
        score += 20;
    }
    if post.year > 0 && wanted_year > 0 {
        let delta = (post.year - wanted_year).abs();
        if delta == 0 {
            score += 30;
        } else if delta <= 1 {
            score += 10;
        } else if delta > 2 {
            score -= 25;
        }
    }
    score
}

/// Parses sizes like "9.06 GB", "980 MB", "1,2 GB", "700 KB".
fn parse_size_bytes(raw: &str) -> Option<u64> {
    let cleaned = unescape_html(raw).replace(',', ".");
    let re = Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(tb|gb|mb|kb|b)\b").ok()?;
    let caps = re.captures(&cleaned)?;
    let value: f64 = caps.get(1)?.as_str().parse().ok()?;
    let unit = caps.get(2)?.as_str().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "mb" => 1024.0 * 1024.0,
        "kb" => 1024.0,
        _ => 1.0,
    };
    Some((value * mult) as u64)
}

fn language_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") || l.contains("latam") {
        "Latino".to_string()
    } else if l.contains("castellano")
        || l.contains("español")
        || l.contains("espanol")
        || l.contains("spanish")
    {
        "Spanish".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else if raw.trim().is_empty() {
        "Latino".to_string()
    } else {
        raw.trim().to_string()
    }
}

fn stream_from_download(dl: &Download, torrent_name_hint: Option<&str>) -> Option<ResolvedStream> {
    if !is_magnet_url(&dl.link) {
        return None;
    }
    let magnet = crate::torrent::MagnetLink::parse(&dl.link)?;
    let dn = magnet
        .display_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| torrent_name_hint.map(|s| s.to_string()));
    let haystack = format!(
        "{} {} {} {}",
        dn.clone().unwrap_or_default(),
        dl.quality,
        dl.language,
        dl.link
    )
    .to_ascii_lowercase();
    let height = quality_from_str(&format!(
        "{} {}",
        dl.quality,
        dn.clone().unwrap_or_default()
    ))
    .unwrap_or(1080);
    let lowercase_dn = dn.clone().unwrap_or_default().to_ascii_lowercase();
    let format = if lowercase_dn.contains(".mp4") {
        "MP4"
    } else {
        "MKV"
    };
    let codec = if haystack.contains("hevc")
        || haystack.contains("h265")
        || haystack.contains("h.265")
        || haystack.contains("x265")
        || haystack.contains("10bit")
    {
        "HEVC"
    } else {
        "H.264"
    };
    let audio_codec = if haystack.contains("truehd") {
        "TrueHD"
    } else if haystack.contains("dts") {
        "DTS"
    } else if haystack.contains("ac3") || haystack.contains("ac-3") {
        "AC3"
    } else {
        "AAC"
    };
    let lower_lang = dl.language.to_lowercase();
    let is_dual = dl.download_type.eq_ignore_ascii_case("dual")
        || lower_lang.contains("dual")
        || haystack.contains("dual")
        || (lower_lang.contains("latino") && lower_lang.contains("ingl"));
    let file_size = parse_size_bytes(&dl.size);
    Some(ResolvedStream {
        provider: "HackTorrent".to_string(),
        url: dl.link.clone(),
        format: format.to_string(),
        codec: codec.to_string(),
        audio_codec: audio_codec.to_string(),
        audio_language: language_label(&dl.language),
        is_hindi: false,
        is_dual_audio: is_dual,
        height,
        file_size,
        filename: dn,
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: None,
        is_dash: false,
        is_hls: false,
        is_torrent: true,
        cdn_rank: 70,
        known_size: file_size,
        extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            })
}

async fn search_posts(client: &reqwest::Client, query: &str) -> Vec<Post> {
    let url = format!(
        "{HOST}/wp-json/wpreact/v1/search?query={}&posts_per_page={SEARCH_LIMIT}&page=1",
        urlencode(query)
    );
    let headers = [
        ("Referer", "https://hacktorrent.cc/"),
        ("Accept", "application/json"),
    ];
    match fetch_json(client, &url, &headers, 5000).await {
        Some(json) => parse_search(&json),
        None => Vec::new(),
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
    let titles_norm: Vec<String> = titles
        .iter()
        .map(|t| norm_title(t))
        .filter(|t| !t.is_empty())
        .collect();
    if titles_norm.is_empty() {
        return Vec::new();
    }
    let wanted_series = meta.is_series();
    if wanted_series && (season.is_none() || episode.is_none()) {
        return Vec::new();
    }
    let wanted_year = meta.year.unwrap_or(0) as i64;

    let mut queries: Vec<String> = Vec::new();
    for t in &titles {
        let full = t.trim().to_string();
        if full.chars().count() >= 3 && !queries.contains(&full) {
            queries.push(full.clone());
        }
        let short = full
            .split_whitespace()
            .filter(|w| w.chars().count() > 1)
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        if short.chars().count() >= 3 && short != full && !queries.contains(&short) {
            queries.push(short);
        }
    }
    queries.truncate(4);
    if queries.is_empty() {
        return Vec::new();
    }

    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(Post, i32)> = Vec::new();
    for query in &queries {
        for post in search_posts(client, query).await {
            if !seen.insert(post.slug.clone()) {
                continue;
            }
            let score = score_post(&post, &titles_norm, wanted_series, wanted_year);
            if score > 0 {
                scored.push((post, score));
            }
        }
        if scored.iter().any(|(_, s)| *s >= 130) {
            break;
        }
    }
    scored.sort_by(|a, b| b.1.cmp(&a.1));
    let candidates: Vec<Post> = scored.into_iter().map(|(p, _)| p).collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let headers = [
        ("Referer", "https://hacktorrent.cc/"),
        ("Accept", "application/json"),
    ];
    let mut out: Vec<ResolvedStream> = Vec::new();
    for post in candidates.iter().take(2) {
        let url = if post.is_series() {
            format!("{HOST}/wp-json/wpreact/v1/serie/{}/related/", post.slug)
        } else {
            format!("{HOST}/wp-json/wpreact/v1/movie/{}", post.slug)
        };
        let Some(json) = fetch_json(client, &url, &headers, 6000).await else {
            continue;
        };
        let downloads = if post.is_series() {
            parse_downloads(&json, season, episode)
        } else {
            parse_downloads(&json, None, None)
        };
        for mut dl in downloads {
            if dl.language.trim().is_empty() {
                dl.language = post.language.clone();
            }
            if let Some(stream) = stream_from_download(&dl, Some(&post.title)) {
                out.push(stream);
            }
        }
        if !out.is_empty() {
            break;
        }
    }

    let mut seen_urls = std::collections::HashSet::new();
    out.retain(|s| seen_urls.insert(s.url.clone()));
    out.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then_with(|| b.file_size.unwrap_or(0).cmp(&a.file_size.unwrap_or(0)))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_FIXTURE: &str = r#"{"results":[
      {"id":5060,"slug":"matrix-revoluciones","title":"Matrix: Revoluciones","original_title":"The Matrix Revolutions","year":"2003","type":"pelicula","language":"Castellano"},
      {"id":917,"slug":"breaking-bad","title":"Breaking Bad","original_title":"Breaking Bad","year":"2008","type":"serie","language":"Latino"}
    ]}"#;

    const MOVIE_FIXTURE: &str = r#"{
      "id":5060,"slug":"matrix-revoluciones","title":"Matrix: Revoluciones","type":"pelicula",
      "downloads":[
        {"quality":"web-dl 1080p","size":"9.06 GB","language":"latino/inglés","download_type":"link",
         "download_link":"magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16&dn=Matrix.Revoluciones.2003.WEB-DL.1080p-Dual-Lat&tr=udp%3A%2F%2Ftracker.openbittorrent.com%3A80%2Fannounce"},
        {"quality":"dual 720p","size":"1.93 GB","language":"latino/inglés","download_type":"dual",
         "download_link":"magnet:?xt=urn:btih:1CD9344FCE611E5A42A763E7098ACCF7B1687DB5&dn=Matrix.Revoluciones.2003.720p-Dual-Lat"}
      ]
    }"#;

    const SERIES_FIXTURE: &str = r#"{
      "downloads":[
        {"season":1,"episode":1,"quality":"web-dl 1080p","size":"2.68 GB","language":"Latino","download_type":"link",
         "download_link":"https://acortalink.net/s.php?i=abc"},
        {"season":1,"episode":2,"quality":"web-dl 1080p","size":"1.96 GB","language":"Latino","download_type":"link",
         "download_link":"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Breaking.Bad.S01E02.mkv"}
      ]
    }"#;

    #[test]
    fn parses_search_and_scores_exact_title() {
        let json: serde_json::Value = serde_json::from_str(SEARCH_FIXTURE).unwrap();
        let posts = parse_search(&json);
        assert_eq!(posts.len(), 2);
        let titles = vec![norm_title("Matrix: Revoluciones")];
        assert!(score_post(&posts[0], &titles, false, 2003) >= 130);
        assert!(score_post(&posts[1], &titles, false, 2003) < 0);
        let series_titles = vec![norm_title("Breaking Bad")];
        assert!(score_post(&posts[1], &series_titles, true, 2008) >= 130);
        assert!(score_post(&posts[1], &series_titles, false, 2008) < 0);
    }

    #[test]
    fn movie_downloads_become_torrent_streams() {
        let json: serde_json::Value = serde_json::from_str(MOVIE_FIXTURE).unwrap();
        let downloads = parse_downloads(&json, None, None);
        assert_eq!(downloads.len(), 2);
        let streams: Vec<ResolvedStream> = downloads
            .iter()
            .filter_map(|d| stream_from_download(d, Some("Matrix: Revoluciones")))
            .collect();
        assert_eq!(streams.len(), 2);
        let s = &streams[0];
        assert_eq!(s.provider, "HackTorrent");
        assert!(s.is_torrent);
        assert!(!s.is_hls && !s.is_dash);
        assert_eq!(s.url, downloads[0].link);
        assert_eq!(s.height, 1080);
        assert_eq!(s.format, "MKV");
        assert_eq!(s.audio_language, "Latino");
        assert!(s.is_dual_audio);
        assert_eq!(
            s.filename.as_deref(),
            Some("Matrix.Revoluciones.2003.WEB-DL.1080p-Dual-Lat")
        );
        assert_eq!(s.file_size, Some((9.06 * 1024.0 * 1024.0 * 1024.0) as u64));
    }

    #[test]
    fn series_keeps_only_magnet_for_requested_episode() {
        let json: serde_json::Value = serde_json::from_str(SERIES_FIXTURE).unwrap();
        let downloads = parse_downloads(&json, Some(1), Some(2));
        assert_eq!(downloads.len(), 1);
        let streams: Vec<ResolvedStream> = downloads
            .iter()
            .filter_map(|d| stream_from_download(d, None))
            .collect();
        assert_eq!(streams.len(), 1);
        assert!(streams[0].url.starts_with("magnet:?xt=urn:btih:AAAA"));
        assert_eq!(streams[0].height, 1080);
        // Episode 1 is an acortalink short-link -> filtered out as not-a-magnet.
        let ep1 = parse_downloads(&json, Some(1), Some(1));
        assert_eq!(ep1.len(), 1);
        assert!(stream_from_download(&ep1[0], None).is_none());
        // No season/episode request yields no series rows.
        assert!(parse_downloads(&json, None, None).is_empty());
    }

    #[test]
    fn parses_human_sizes() {
        assert_eq!(
            parse_size_bytes("9.06 GB"),
            Some((9.06f64 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_size_bytes("980 MB"), Some(980 * 1024 * 1024));
        assert_eq!(
            parse_size_bytes("1,5 GB"),
            Some((1.5f64 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_size_bytes("n/a"), None);
    }

    #[test]
    fn language_labels_and_codec_hints() {
        assert_eq!(language_label("latino/inglés"), "Latino");
        assert_eq!(language_label("Castellano"), "Spanish");
        assert_eq!(language_label(""), "Latino");
        let dl = Download {
            quality: "bluray 2160p".into(),
            size: "20 GB".into(),
            language: "latino/inglés".into(),
            download_type: "dual".into(),
            season: None,
            episode: None,
            link: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Movie.2160p.HEVC.10bit.mkv".into(),
        };
        let s = stream_from_download(&dl, None).unwrap();
        assert_eq!(s.height, 2160);
        assert_eq!(s.codec, "HEVC");
        assert_eq!(s.format, "MKV");
        assert!(s.audio_language == "Latino");
    }
}
