//! Stream liveness validation: probes stream URLs before exposing them, drops dead links and
//! learns the real max resolution of HLS master playlists (so badges/filenames stop lying).
//!
//! Dead examples seen in practice: HLS URL answering HTTP 404 (or HTML error page instead of
//! `#EXTM3U`), MP4 answering 404/410/5xx. Results are cached in the kv store so cached bundles
//! do not re-probe on every request.
//!
//! Policy (fail-open on ambiguity):
//! - alive  (2xx/3xx/429, or valid `#EXTM3U` / `<MPD` body) -> keep, cache "1" or "1:<height>" 10 min
//! - dead   (400/401/403/404/405/410/451/5xx, or non-HLS body for an HLS URL, or non-MPD for .mpd) -> drop, cache "0" 5 min
//! - unknown (timeout / network error / body unreadable) -> keep, do not cache

use crate::cache::{CacheStore, ResolvedStream};
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

const PROBE_TIMEOUT: Duration = Duration::from_millis(3000);
/// How long the response waits for the first probe wave. Keeps fresh stream queries fast
/// (providers ~5 s + this wave) so AIOStreams-style clients with 10 s timeouts don't drop us.
const FAST_DEADLINE: Duration = Duration::from_millis(1500);
const ALIVE_TTL_SECS: u64 = 600;
const DEAD_TTL_SECS: u64 = 300;
const MAX_PLAYLIST_BYTES: usize = 16 * 1024;

fn cache_key(url: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    let digest = hex::encode(h.finalize());
    format!("live:{}", &digest[..32])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub liveness: Liveness,
    /// Max vertical resolution advertised by an HLS master playlist, when detected.
    pub max_height: Option<u32>,
    /// Video codec advertised by the HLS master `CODECS="..."` attribute (H.264 / HEVC / AV1).
    pub vcodec: Option<String>,
    /// Audio codec advertised by the HLS master `CODECS="..."` attribute (AAC / AC3 / EAC3 / Opus).
    pub acodec: Option<String>,
    /// HDR flavor advertised by the HLS master (HDR10 / HDR10+ / HLG / DV).
    pub hdr: Option<String>,
}

impl ProbeOutcome {
    fn alive(max_height: Option<u32>) -> Self {
        Self { liveness: Liveness::Alive, max_height, vcodec: None, acodec: None, hdr: None }
    }
    fn alive_hls(height: Option<u32>, vcodec: Option<String>, acodec: Option<String>, hdr: Option<String>) -> Self {
        Self { liveness: Liveness::Alive, max_height: height, vcodec, acodec, hdr }
    }
    fn dead() -> Self {
        Self { liveness: Liveness::Dead, max_height: None, vcodec: None, acodec: None, hdr: None }
    }
    fn unknown() -> Self {
        Self { liveness: Liveness::Unknown, max_height: None, vcodec: None, acodec: None, hdr: None }
    }
}

/// Media info extracted from an HLS master playlist: highest resolution + its codec tags.
pub struct HlsMasterInfo {
    pub max_height: Option<u32>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub hdr: Option<String>,
}

/// HDR flavor of a `#EXT-X-STREAM-INF` line: Dolby Vision via `dvh1/dvh5/dvhe/dvav` codecs,
/// `VIDEO-RANGE=PQ` (HDR10/HDR10+), `VIDEO-RANGE=HLG`, or explicit `HDR10+` text.
fn variant_hdr(line: &str) -> Option<String> {
    let up = line.to_ascii_uppercase();
    if up.contains("DVH1") || up.contains("DVH5") || up.contains("DVHE") || up.contains("DVAV") || up.contains("DOLBY") {
        return Some("DV".to_string());
    }
    if up.contains("HDR10+") || up.contains("HDR10PLUS") {
        return Some("HDR10+".to_string());
    }
    if let Some(pos) = up.find("VIDEO-RANGE=") {
        let rest = &up[pos + "VIDEO-RANGE=".len()..];
        if rest.starts_with("PQ") {
            return Some("HDR10".to_string());
        }
        if rest.starts_with("HLG") {
            return Some("HLG".to_string());
        }
    }
    None
}

fn hdr_score(hdr: Option<&str>) -> u8 {
    match hdr {
        Some("DV") => 4,
        Some("HDR10+") => 3,
        Some("HDR10") => 2,
        Some("HLG") => 1,
        _ => 0,
    }
}

fn codec_from_tag(tok: &str) -> Option<(bool, String)> {
    let t = tok.trim().to_ascii_lowercase();
    // video
    if t.starts_with("avc1") || t.starts_with("avc3") {
        return Some((true, "H.264".to_string()));
    }
    if t.starts_with("hvc1") || t.starts_with("hev1") {
        return Some((true, "HEVC".to_string()));
    }
    if t.starts_with("av01") {
        return Some((true, "AV1".to_string()));
    }
    if t.starts_with("vp09") {
        return Some((true, "VP9".to_string()));
    }
    // audio
    if t.starts_with("mp4a") {
        return Some((false, "AAC".to_string()));
    }
    if t.starts_with("ac-3") {
        return Some((false, "AC3".to_string()));
    }
    if t.starts_with("ec-3") {
        return Some((false, "EAC3".to_string()));
    }
    if t.starts_with("opus") {
        return Some((false, "Opus".to_string()));
    }
    if t.starts_with("mp3") {
        return Some((false, "MP3".to_string()));
    }
    None
}

/// Parses every `#EXT-X-STREAM-INF` line and keeps the codecs of the highest-resolution variant.
pub fn hls_master_info(playlist: &str) -> HlsMasterInfo {
    let mut best: Option<(u32, u8, Option<String>, Option<String>, Option<String>)> = None;
    let mut any_v: Option<String> = None;
    let mut any_a: Option<String> = None;
    let mut any_h: Option<String> = None;
    for line in playlist.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let mut height: u32 = 0;
        if let Some(pos) = trimmed.find("RESOLUTION=") {
            let rest = &trimmed[pos + "RESOLUTION=".len()..];
            let end = rest.find(|c: char| c == ',' || c.is_whitespace()).unwrap_or(rest.len());
            let val = &rest[..end];
            if let Some((_, h)) = val.to_ascii_lowercase().split_once('x') {
                height = h.trim().parse::<u32>().unwrap_or(0);
            }
        }
        let mut vcodec: Option<String> = None;
        let mut acodec: Option<String> = None;
        if let Some(pos) = trimmed.find("CODECS=\"") {
            let rest = &trimmed[pos + 8..];
            if let Some(end) = rest.find('"') {
                for tok in rest[..end].split(',') {
                    if let Some((is_video, name)) = codec_from_tag(tok) {
                        if is_video && vcodec.is_none() {
                            vcodec = Some(name);
                        } else if !is_video && acodec.is_none() {
                            acodec = Some(name);
                        }
                    }
                }
            }
        }
        let hdr = variant_hdr(trimmed);
        let hs = hdr_score(hdr.as_deref());
        if any_v.is_none() { any_v = vcodec.clone(); }
        if any_a.is_none() { any_a = acodec.clone(); }
        if any_h.is_none() { any_h = hdr.clone(); }
        match &best {
            Some((h, sc, _, _, _)) if (*h, *sc) >= (height, hs) => {}
            _ => best = Some((height, hs, vcodec, acodec, hdr)),
        }
    }
    match best {
        Some((h, _, v, a, hdr)) => HlsMasterInfo {
            max_height: (h > 0).then_some(h),
            vcodec: v.or(any_v),
            acodec: a.or(any_a),
            hdr: hdr.or(any_h),
        },
        None => HlsMasterInfo { max_height: None, vcodec: any_v, acodec: any_a, hdr: any_h },
    }
}

pub fn hls_master_max_height(playlist: &str) -> Option<u32> {
    hls_master_info(playlist).max_height
}

type Verdict = (Liveness, Option<u32>, Option<String>, Option<String>, Option<String>);

fn cached_verdict(raw: Option<&str>) -> Option<Verdict> {
    match raw {
        Some("0") => Some((Liveness::Dead, None, None, None, None)),
        Some("1") => Some((Liveness::Alive, None, None, None, None)),
        Some(v) if v.starts_with("1:") => {
            // "1:<height>:<vcodec>:<acodec>[:<hdr>]" (older entries have fewer parts)
            let mut it = v[2..].splitn(4, ':');
            let h = it.next().and_then(|t| t.parse::<u32>().ok()).filter(|h| *h > 0);
            let vc = it.next().filter(|t| !t.is_empty()).map(|t| t.to_string());
            let ac = it.next().filter(|t| !t.is_empty()).map(|t| t.to_string());
            let hdr = it.next().filter(|t| !t.is_empty()).map(|t| t.to_string());
            Some((Liveness::Alive, h, vc, ac, hdr))
        }
        _ => None,
    }
}

fn verdict_to_cache_value(outcome: &ProbeOutcome) -> Option<String> {
    match outcome.liveness {
        Liveness::Alive => Some(format!(
            "1:{}:{}:{}:{}",
            outcome.max_height.unwrap_or(0),
            outcome.vcodec.clone().unwrap_or_default(),
            outcome.acodec.clone().unwrap_or_default(),
            outcome.hdr.clone().unwrap_or_default()
        )),
        Liveness::Dead => Some("0".to_string()),
        Liveness::Unknown => None,
    }
}

/// Probe one stream URL.
pub async fn probe_stream(client: &reqwest::Client, stream: &ResolvedStream) -> ProbeOutcome {
    if stream.is_torrent {
        return ProbeOutcome::alive(None);
    }
    let lower = stream.url.to_ascii_lowercase();
    let is_hls = stream.is_hls || lower.contains(".m3u8");
    let is_dash = stream.is_dash || lower.contains(".mpd");

    let mut req = client
        .get(&stream.url)
        .timeout(PROBE_TIMEOUT)
        .header("Accept", "*/*");
    if !is_hls && !is_dash {
        req = req.header("Range", "bytes=0-2047");
    }
    if let Some(r) = stream.referer.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("Referer", r);
    }
    if let Some(o) = stream.origin.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("Origin", o);
    }
    if let Some(ua) = stream.user_agent.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("User-Agent", ua);
    } else {
        req = req.header("User-Agent", crate::providers::latam::http::BROWSER_UA);
    }
    if let Some(c) = stream.cookie.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("Cookie", c);
    }
    for (name, value) in &stream.extra_headers {
        if !name.is_empty() && !value.is_empty() {
            req = req.header(name.as_str(), value.as_str());
        }
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(_) => return ProbeOutcome::unknown(),
    };
    let status = resp.status().as_u16();
    if status == 429 {
        return ProbeOutcome::unknown(); // rate limit: transient, don't kill the stream
    }
    if status >= 400 {
        return ProbeOutcome::dead();
    }

    // Read a prefix of the body to validate playlist/manifest types (master playlists can list
    // many variants, so read up to 16 KB).
    if is_hls || is_dash {
        let mut body = Vec::new();
        let mut resp = resp;
        while body.len() < MAX_PLAYLIST_BYTES {
            match tokio::time::timeout(Duration::from_millis(900), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let take = (MAX_PLAYLIST_BYTES - body.len()).min(chunk.len());
                    body.extend_from_slice(&chunk[..take]);
                }
                Ok(Ok(None)) => break,
                _ => {
                    if body.is_empty() {
                        return ProbeOutcome::unknown();
                    }
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&body);
        let trimmed = text.trim_start_matches('\u{feff}').trim_start();
        if is_hls {
            if trimmed.starts_with("#EXTM3U") {
                let info = hls_master_info(&text);
                return ProbeOutcome::alive_hls(info.max_height, info.vcodec, info.acodec, info.hdr);
            }
            if trimmed.is_empty() {
                return ProbeOutcome::unknown();
            }
            return ProbeOutcome::dead();
        }
        if is_dash {
            if trimmed.starts_with("<?xml") || trimmed.contains("<MPD") {
                return ProbeOutcome::alive(None);
            }
            if trimmed.is_empty() {
                return ProbeOutcome::unknown();
            }
            return ProbeOutcome::dead();
        }
    }
    ProbeOutcome::alive(None)
}

/// Filters a ranked stream list, removing dead URLs and correcting reported heights with the
/// real max resolution detected in HLS master playlists. Order is preserved.
fn store_verdict(cache: &CacheStore, url: &str, outcome: &ProbeOutcome) {
    if let Some(val) = verdict_to_cache_value(outcome) {
        let ttl = if matches!(outcome.liveness, Liveness::Alive) { ALIVE_TTL_SECS } else { DEAD_TTL_SECS };
        cache.put_kv(&cache_key(url), &val, ttl);
    }
}

/// Two-wave validation:
/// - Wave 1 (blocking, at most `FAST_DEADLINE`): probes every uncached stream in parallel; fast
///   replies (dead links, HLS masters) are applied immediately to the response.
/// - Wave 2 (detached task): anything still unresolved is probed with the full `PROBE_TIMEOUT`
///   and its verdict is written to the kv cache, so the next query for that title shows the
///   corrected height / drops the dead link without ever slowing down the first answer.
pub async fn filter_live_streams(
    client: &reqwest::Client,
    cache: Arc<CacheStore>,
    streams: Vec<ResolvedStream>,
) -> Vec<ResolvedStream> {
    if streams.is_empty() {
        return streams;
    }
    let mut verdicts: Vec<Option<Verdict>> = Vec::with_capacity(streams.len());
    let mut to_probe: Vec<usize> = Vec::new();
    for (i, s) in streams.iter().enumerate() {
        // Torrents are validated by the embedded engine when played; never HTTP-probe a magnet.
        if s.is_torrent {
            verdicts.push(Some((Liveness::Alive, None, None, None, None)));
            continue;
        }
        let verdict = cached_verdict(cache.get_kv(&cache_key(&s.url)).as_deref());
        if verdict.is_none() {
            to_probe.push(i);
        }
        verdicts.push(verdict);
    }

    let mut pending: Vec<ResolvedStream> = Vec::new();
    if !to_probe.is_empty() {
        let futs = to_probe.iter().map(|&i| {
            let client = client.clone();
            let cache = Arc::clone(&cache);
            let stream = streams[i].clone();
            async move {
                let outcome =
                    tokio::time::timeout(FAST_DEADLINE, probe_stream(&client, &stream)).await;
                (i, stream, cache, outcome)
            }
        });
        let list = futures_util::future::join_all(futs).await;
        for (i, stream, cache, outcome) in list {
            match outcome {
                Ok(o) => {
                    verdicts[i] = Some((o.liveness, o.max_height, o.vcodec.clone(), o.acodec.clone(), o.hdr.clone()));
                    store_verdict(&cache, &stream.url, &o);
                }
                Err(_) => pending.push(stream),
            }
        }
        // Wave 2: unresolved streams finish in background and warm the liveness cache.
        if !pending.is_empty() {
            let client = client.clone();
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                let futs = pending.into_iter().map(|stream| {
                    let client = client.clone();
                    let cache = Arc::clone(&cache);
                    async move {
                        let outcome = probe_stream(&client, &stream).await;
                        debug!("liveness wave2 {} -> {:?} h={:?} v={:?} a={:?}", stream.url, outcome.liveness, outcome.max_height, outcome.vcodec, outcome.acodec);
                        store_verdict(&cache, &stream.url, &outcome);
                    }
                });
                futures_util::future::join_all(futs).await;
            });
        }
        // Fail-open: streams that even wave 2 can't resolve keep their provider-estimated height.
    }

    streams
        .into_iter()
        .zip(verdicts)
        .filter_map(|(mut s, verdict)| match verdict {
            Some((Liveness::Dead, _, _, _, _)) => None,
            Some((_, h, vc, ac, hdr)) => {
                if let Some(h) = h.filter(|h| *h > 0) {
                    // Trust the playlist over provider guesses (sites overstate quality constantly).
                    s.height = h;
                    s.is_hls = true;
                    if !s.format.eq_ignore_ascii_case("MP4") {
                        s.format = "HLS".to_string();
                    }
                }
                if let Some(vc) = vc {
                    s.codec = vc;
                }
                if let Some(ac) = ac {
                    s.audio_codec = ac;
                }
                if let Some(hdr) = hdr {
                    if !s.visual_tags.iter().any(|t| t == &hdr) {
                        s.visual_tags.push(hdr);
                    }
                }
                Some(s)
            }
            _ => Some(s),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_stable_and_short() {
        let a = cache_key("https://example.com/a.m3u8");
        let b = cache_key("https://example.com/a.m3u8");
        assert_eq!(a, b);
        assert!(a.starts_with("live:") && a.len() <= 40);
    }

    #[test]
    fn parses_master_max_height() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=654612,RESOLUTION=852x480\nv480.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1702879,RESOLUTION=1280x720\nv720.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=363474,QUALITY=lowest,RESOLUTION=320x240\nv240.m3u8\n";
        assert_eq!(hls_master_max_height(master), Some(720));
        let media = "#EXTM3U\n#EXTINF:10,\nseg.ts\n";
        assert_eq!(hls_master_max_height(media), None);
    }

    #[test]
    fn parses_master_codecs_from_highest_variant() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=654612,RESOLUTION=852x480,CODECS=\"avc1.4d401f,mp4a.40.2\"\nv480.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3634740,RESOLUTION=1920x1080,CODECS=\"hvc1.1.6.L120.90,ec-3\"\nv1080.m3u8\n";
        let info = hls_master_info(master);
        assert_eq!(info.max_height, Some(1080));
        assert_eq!(info.vcodec.as_deref(), Some("HEVC"));
        assert_eq!(info.acodec.as_deref(), Some("EAC3"));
        assert_eq!(hls_master_max_height(master), Some(1080));
    }

    #[test]
    fn detects_hdr_and_prefers_hdr_on_tie() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=3840x2160,CODECS=\"hev1.2.4.L153.B0,ec-3\"\nsdr.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=3840x2160,CODECS=\"hev1.2.4.L153.B0,ec-3\",VIDEO-RANGE=PQ\nhdr.m3u8\n";
        let info = hls_master_info(master);
        assert_eq!(info.max_height, Some(2160));
        assert_eq!(info.hdr.as_deref(), Some("HDR10"));
        let dv = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000,RESOLUTION=1920x1080,CODECS=\"dvh1.05.06,ec-3\"\ndv.m3u8\n";
        assert_eq!(hls_master_info(dv).hdr.as_deref(), Some("DV"));
    }

    #[test]
    fn cached_verdict_formats() {
        assert_eq!(cached_verdict(Some("0")), Some((Liveness::Dead, None, None, None, None)));
        assert_eq!(cached_verdict(Some("1")), Some((Liveness::Alive, None, None, None, None)));
        assert_eq!(cached_verdict(Some("1:1080")), Some((Liveness::Alive, Some(1080), None, None, None)));
        assert_eq!(
            cached_verdict(Some("1:1080:HEVC:AAC:HDR10")),
            Some((Liveness::Alive, Some(1080), Some("HEVC".into()), Some("AAC".into()), Some("HDR10".into())))
        );
        assert_eq!(cached_verdict(None), None);
    }

    #[tokio::test]
    async fn filter_live_streams_passes_torrents_untouched() {
        let db = std::env::temp_dir().join(format!("mb_live_torrent_{}.db", rand::random::<u64>()));
        let cache = CacheStore::open(&db).unwrap();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let torrent_stream = ResolvedStream {
            provider: "HackTorrent".to_string(),
            url: "magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16".to_string(),
            format: "MKV".to_string(),
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "Latino".to_string(),
            is_hindi: false,
            is_dual_audio: true,
            height: 1080,
            file_size: Some(9_000_000_000),
            filename: Some("Movie.1080p.mkv".to_string()),
            referer: None,
            origin: None,
            user_agent: None,
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls: false,
            is_torrent: true,
            cdn_rank: 70,
            known_size: Some(9_000_000_000),
            extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };
        let out = filter_live_streams(&client, Arc::new(cache), vec![torrent_stream.clone()]).await;
        assert_eq!(out.len(), 1);
        assert!(out[0].is_torrent);
        assert_eq!(out[0].url, torrent_stream.url);
        assert_eq!(out[0].format, "MKV");
        assert_eq!(out[0].height, 1080);
        let _ = std::fs::remove_file(&db);
    }
}
