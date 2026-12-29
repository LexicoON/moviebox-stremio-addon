//! Torrentio (public torrent indexer) → magnets that the embedded librqbit engine streams on the
//! A25. Mirrors the AIOStreams Torrentio preset config the user already trusts (Spanish/Latino
//! first, no Dolby Vision / 3D), so every Torrentio result becomes a plain HTTP `/play/<token>`
//! stream that any client (Tizen Nuvio, S24, Stremio) can play without a client-side torrent engine.

use crate::cache::ResolvedStream;
use crate::providers::cinemeta::StremioContentId;
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use std::sync::OnceLock;
use tracing::{debug, info};

const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
/// Same filter string the user's NovaStream Torrentio preset uses.
const TORRENTIO_CONFIG: &str = "language=spanish,latino|qualityfilter=dolbyvision,threed";
const MAX_RESULTS: usize = 10;

/// Public trackers appended to every generated magnet (DHT alone can be slow to find peers).
pub const TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.moeking.me:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://tracker.dler.org:6969/announce",
    "udp://tracker.tiny-vps.com:6969/announce",
];

#[derive(Clone)]
pub struct TorrentioClient {
    client: Client,
    base: String,
}

impl TorrentioClient {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            base: TORRENTIO_BASE.to_string(),
        }
    }

    pub async fn fetch_streams(&self, content: &StremioContentId) -> Vec<ResolvedStream> {
        if !content.imdb_id.starts_with("tt") {
            return Vec::new();
        }
        let media = if content.media_type == "series" { "series" } else { "movie" };
        let id = match (media, content.season, content.episode) {
            ("series", Some(s), Some(e)) => format!("{}:{s}:{e}", content.imdb_id),
            _ => content.imdb_id.clone(),
        };
        let url = format!(
            "{}/{}/stream/{media}/{id}.json",
            self.base.trim_end_matches('/'),
            TORRENTIO_CONFIG
        );
        let resp = match self
            .client
            .get(&url)
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                debug!("torrentio request failed for {id}: {e}");
                return Vec::new();
            }
        };
        if !resp.status().is_success() {
            debug!("torrentio HTTP {} for {id}", resp.status());
            return Vec::new();
        }
        let json: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                debug!("torrentio invalid JSON for {id}: {e}");
                return Vec::new();
            }
        };
        let Some(items) = json.get("streams").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let parsed: Vec<(u32, ResolvedStream)> = items.iter().filter_map(stream_from_json).collect();
        // Prefer Spanish/Latino releases (the user's audio preference): if any exist, drop the
        // rest. Within them rank Latino first, then Spanish, then by seeders.
        let has_preferred = parsed
            .iter()
            .any(|(_, s)| matches!(s.audio_language.as_str(), "Latino" | "Spanish"));
        let mut selected: Vec<(u8, u32, ResolvedStream)> = parsed
            .into_iter()
            .filter(|(_, s)| {
                !has_preferred || matches!(s.audio_language.as_str(), "Latino" | "Spanish")
            })
            .map(|(seeders, s)| {
                let rank = match s.audio_language.as_str() {
                    "Latino" => 3,
                    "Spanish" => 2,
                    _ => 1,
                };
                (rank, seeders, s)
            })
            .collect();
        selected.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut out: Vec<ResolvedStream> = selected.into_iter().map(|(_, _, s)| s).collect();
        out.truncate(MAX_RESULTS);
        if !out.is_empty() {
            info!("torrentio returned {} streams for {id}", out.len());
        }
        out
    }
}

/// Converts one Torrentio stream item into a magnet-backed `ResolvedStream` (with parsed seeders).
pub fn stream_from_json(item: &Value) -> Option<(u32, ResolvedStream)> {
    let hash = item
        .get("infoHash")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if hash.len() != 40 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let bh = item.get("behaviorHints");
    let filename = bh
        .and_then(|b| b.get("filename"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            // Torrentio puts the release name on the first line of `title` when it has no filename.
            let first = title.lines().next().unwrap_or("").trim();
            if first.len() > 3 && !first.chars().any(|c| c == '👤' || c == '💾') {
                Some(first.to_string())
            } else {
                None
            }
        });
    let video_size = bh.and_then(|b| b.get("videoSize")).and_then(|v| v.as_u64());
    let file_idx = item.get("fileIdx").and_then(|v| v.as_u64()).map(|v| v as usize);

    let hay = format!("{name}\n{title}\n{}", filename.clone().unwrap_or_default());
    let lower = hay.to_ascii_lowercase();
    let height = detect_height(&lower).unwrap_or(0);
    let seeders = parse_seeders(title).or_else(|| parse_seeders(name)).unwrap_or(0);
    if seeders == 0 {
        // Torrentio lists dead swarms too; don't offer them (would just hang then 504).
        return None;
    }
    let size = video_size.or_else(|| parse_size(title)).or_else(|| parse_size(name));

    let ext = filename
        .as_deref()
        .and_then(|f| f.rsplit('.').next())
        .map(|e| e.to_ascii_uppercase())
        .filter(|e| matches!(e.as_str(), "MKV" | "MP4" | "AVI" | "TS" | "WEBM" | "MOV" | "M4V"))
        .unwrap_or_else(|| "MKV".to_string());
    // Unsupported containers/codecs are what ExoPlayer reports as "unrecognized file format"
    // (AVI/MPG with XviD/DivX/VC-1): don't offer streams that cannot play on the client.
    if !matches!(ext.as_str(), "MKV" | "MP4") {
        return None;
    }
    if lower.contains("vc-1") || lower.contains("vc1") || lower.contains("xvid") || lower.contains("divx") || lower.contains("mpeg2") || lower.contains("mpeg-2") {
        return None;
    }
    let codec = if lower.contains("hevc") || lower.contains("x265") || lower.contains("h.265") || lower.contains("h265") {
        "HEVC"
    } else if lower.contains("av1") {
        "AV1"
    } else {
        "H.264"
    }
    .to_string();
    let audio_codec = if lower.contains("dts") {
        "DTS"
    } else if lower.contains("ac3") || lower.contains("dd5") || lower.contains("dd+") {
        "AC3"
    } else {
        "AAC"
    }
    .to_string();
    let latino = is_latino(&lower);
    let spanish = is_spanish(&lower);
    let (audio_language, is_dual_audio) = if latino {
        (
            "Latino".to_string(),
            lower.contains("dual") || lower.contains("english") || lower.contains("ingles"),
        )
    } else if spanish {
        (
            "Spanish".to_string(),
            lower.contains("dual") || lower.contains("english"),
        )
    } else {
        ("English".to_string(), false)
    };

    let dn = filename
        .clone()
        .unwrap_or_else(|| format!("{}.{}", &hash[..12], ext.to_ascii_lowercase()));
    let enc_dn: String = url::form_urlencoded::byte_serialize(dn.as_bytes()).collect();
    let mut magnet = format!("magnet:?xt=urn:btih:{hash}&dn={enc_dn}");
    for tr in TRACKERS {
        let enc: String = url::form_urlencoded::byte_serialize(tr.as_bytes()).collect();
        magnet.push_str("&tr=");
        magnet.push_str(&enc);
    }

    let stream = ResolvedStream {
        provider: "Torrentio".to_string(),
        url: magnet,
        format: ext,
        codec,
        audio_codec,
        audio_language,
        is_hindi: false,
        is_dual_audio,
        height,
        file_size: size,
        filename,
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: file_idx.map(|i| i.to_string()),
        is_dash: false,
        is_hls: false,
        is_torrent: true,
        cdn_rank: 0,
        known_size: size,
        extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };
    Some((seeders, stream))
}

fn is_latino(lower: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"latino|latam|\[lat\]|\.lat\.").unwrap())
        .is_match(lower)
}

fn is_spanish(lower: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"spanish|castellano|espanol|español|(?:^|[^a-z])(?:spa|esp|es)(?:[^a-z]|$)").unwrap()
    })
    .is_match(lower)
}

fn detect_height(lower: &str) -> Option<u32> {
    for (tag, h) in [
        ("2160p", 2160u32),
        ("4k", 2160),
        ("1440p", 1440),
        ("1080p", 1080),
        ("720p", 720),
        ("576p", 576),
        ("480p", 480),
        ("360p", 360),
    ] {
        if lower.contains(tag) {
            return Some(h);
        }
    }
    None
}

/// Torrentio's title starts with "👤 <seeders> 💾 <size> ...".
fn parse_seeders(text: &str) -> Option<u32> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '👤' || c == '👥' {
            let mut digits = String::new();
            for n in chars.by_ref() {
                if n == '\u{fe0f}' || (digits.is_empty() && n.is_whitespace()) {
                    continue;
                }
                if n.is_ascii_digit() {
                    digits.push(n);
                } else if n == ',' && !digits.is_empty() {
                    continue;
                } else {
                    break;
                }
            }
            if !digits.is_empty() {
                return digits.parse::<u32>().ok();
            }
            return None;
        }
    }
    None
}

/// Parses "💾 1.53 GB" (or any "<number> GB/MB/TB" right after the 💾/📦 icon) into bytes.
fn parse_size(text: &str) -> Option<u64> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '💾' || c == '📦' {
            let mut num = String::new();
            for n in chars.by_ref() {
                if n == '\u{fe0f}' || (num.is_empty() && n.is_whitespace()) {
                    continue;
                }
                if n.is_ascii_digit() || n == '.' {
                    num.push(n);
                    continue;
                }
                if n == ',' && !num.is_empty() {
                    continue;
                }
                if n.is_whitespace() {
                    break;
                }
                return None;
            }
            let mut unit = String::new();
            for n in chars.by_ref() {
                if n == '\u{fe0f}' || (unit.is_empty() && n.is_whitespace()) {
                    continue;
                }
                if n.is_alphabetic() {
                    unit.push(n.to_ascii_uppercase());
                    if unit.len() == 2 {
                        break;
                    }
                    continue;
                }
                break;
            }
            let value: f64 = num.parse().ok()?;
            let mult: f64 = match unit.as_str() {
                "TB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
                "GB" => 1024.0 * 1024.0 * 1024.0,
                "MB" => 1024.0 * 1024.0,
                "KB" => 1024.0,
                _ => return None,
            };
            let bytes = (value * mult) as u64;
            if bytes > 0 {
                return Some(bytes);
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_a_torrentio_item_into_a_magnet_stream() {
        let item = json!({
            "name": "Torrentio\n1080p",
            "title": "👤 245 💾 1.5 GB ⚙️ YTS\n🇲🇽 Latino",
            "infoHash": "DD8255ECDC7CA55FB0BBF81323D87062DB1F6D1C",
            "fileIdx": 0,
            "behaviorHints": {
                "filename": "Big.Buck.Bunny.2008.1080p.Latino.mkv",
                "videoSize": 1610612736u64
            }
        });
        let (seeders, s) = stream_from_json(&item).expect("parsed");
        assert_eq!(seeders, 245);
        assert!(s.is_torrent);
        assert_eq!(s.provider, "Torrentio");
        assert_eq!(s.height, 1080);
        assert_eq!(s.format, "MKV");
        assert_eq!(s.audio_language, "Latino");
        assert_eq!(s.file_size, Some(1610612736));
        assert_eq!(s.resource_id.as_deref(), Some("0"));
        assert!(s.url.starts_with("magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c"));
        assert!(s.url.contains("&tr=udp"));
    }

    #[test]
    fn skips_containers_and_codecs_exoplayer_cannot_play() {
        let avi = json!({
            "name": "Torrentio\nHD",
            "title": "Origen.avi\n👤 30 💾 700 MB",
            "infoHash": "452A779504892333BCE4270819A5910653292C16",
            "behaviorHints": { "filename": "Origen.2010.Latino.avi" }
        });
        assert!(stream_from_json(&avi).is_none(), "AVI must be filtered");
        let vc1 = json!({
            "name": "Torrentio\n1080p",
            "title": "Movie.2010.VC-1.Latino.mkv\n👤 30 💾 8 GB",
            "infoHash": "452A779504892333BCE4270819A5910653292C16",
            "behaviorHints": { "filename": "Movie.2010.VC-1.Latino.mkv" }
        });
        assert!(stream_from_json(&vc1).is_none(), "VC-1 must be filtered");
    }

    #[test]
    fn rejects_items_without_a_valid_v1_hash() {
        let item = json!({ "infoHash": "not-a-hash", "title": "x" });
        assert!(stream_from_json(&item).is_none());
    }

    #[test]
    fn detects_spanish_releases() {
        assert!(is_latino("batman.1080p.español.latino.mkv"));
        assert!(is_spanish("el.caballero.oscuro.[castellano].mkv"));
        assert!(is_spanish("movie.2008.en/ita/fr/es.opus"));
        assert!(!is_latino("the.dark.knight.1080p.bluray"));
        assert!(!is_spanish("the.dark.knight.1080p.bluray"));
        // no false positive on plain words containing "es"
        assert!(!is_spanish("the.matrix.1999.remastered.1080p"));
    }

    #[test]
    fn parses_seeders_and_sizes() {
        assert_eq!(parse_seeders("👤 1,234 💾 2 GB"), Some(1234));
        assert_eq!(parse_seeders("👤 1234 💾 2.13 GB"), Some(1234));
        assert_eq!(parse_size("👤 12 💾 2.13 GB"), Some((2.13 * 1024.0 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_size("💾 700 MB"), Some(700 * 1024 * 1024));
    }
}
