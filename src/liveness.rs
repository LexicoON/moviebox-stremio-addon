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
const FAST_DEADLINE: Duration = Duration::from_millis(1200);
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

#[derive(Debug, Clone, Copy)]
pub struct ProbeOutcome {
    pub liveness: Liveness,
    /// Max vertical resolution advertised by an HLS master playlist, when detected.
    pub max_height: Option<u32>,
}

impl ProbeOutcome {
    fn alive(max_height: Option<u32>) -> Self {
        Self { liveness: Liveness::Alive, max_height }
    }
    fn dead() -> Self {
        Self { liveness: Liveness::Dead, max_height: None }
    }
    fn unknown() -> Self {
        Self { liveness: Liveness::Unknown, max_height: None }
    }
}

/// Extracts the highest `RESOLUTION=WxH` height from an HLS master playlist.
pub fn hls_master_max_height(playlist: &str) -> Option<u32> {
    let mut max_h: Option<u32> = None;
    for line in playlist.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let Some(pos) = trimmed.find("RESOLUTION=") else { continue };
        let rest = &trimmed[pos + "RESOLUTION=".len()..];
        let end = rest.find(|c: char| c == ',' || c.is_whitespace()).unwrap_or(rest.len());
        let val = &rest[..end];
        if let Some((_, h)) = val.to_ascii_lowercase().split_once('x') {
            if let Ok(h) = h.trim().parse::<u32>() {
                if h > 0 {
                    max_h = Some(max_h.map_or(h, |m| m.max(h)));
                }
            }
        }
    }
    max_h
}

fn cached_verdict(raw: Option<&str>) -> Option<(Liveness, Option<u32>)> {
    match raw {
        Some("0") => Some((Liveness::Dead, None)),
        Some("1") => Some((Liveness::Alive, None)),
        Some(v) if v.starts_with("1:") => {
            let h = v[2..].parse::<u32>().ok();
            Some((Liveness::Alive, h))
        }
        _ => None,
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
                return ProbeOutcome::alive(hls_master_max_height(&text));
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
fn store_verdict(cache: &CacheStore, url: &str, liveness: &Liveness, max_height: Option<u32>) {
    match liveness {
        Liveness::Alive => {
            let val = match max_height {
                Some(h) => format!("1:{h}"),
                None => "1".to_string(),
            };
            cache.put_kv(&cache_key(url), &val, ALIVE_TTL_SECS);
        }
        Liveness::Dead => cache.put_kv(&cache_key(url), "0", DEAD_TTL_SECS),
        Liveness::Unknown => {}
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
    let mut verdicts: Vec<Option<(Liveness, Option<u32>)>> = Vec::with_capacity(streams.len());
    let mut to_probe: Vec<usize> = Vec::new();
    for (i, s) in streams.iter().enumerate() {
        // Torrents are validated by the embedded engine when played; never HTTP-probe a magnet.
        if s.is_torrent {
            verdicts.push(Some((Liveness::Alive, None)));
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
                    verdicts[i] = Some((o.liveness, o.max_height));
                    store_verdict(&cache, &stream.url, &o.liveness, o.max_height);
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
                        debug!("liveness wave2 {} -> {:?} h={:?}", stream.url, outcome.liveness, outcome.max_height);
                        store_verdict(&cache, &stream.url, &outcome.liveness, outcome.max_height);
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
            Some((Liveness::Dead, _)) => None,
            Some((_, Some(h))) if h > 0 => {
                // Trust the playlist over provider guesses (sites overstate quality constantly).
                s.height = h;
                s.is_hls = true;
                if !s.format.eq_ignore_ascii_case("MP4") {
                    s.format = "HLS".to_string();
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
    fn cached_verdict_formats() {
        assert_eq!(cached_verdict(Some("0")), Some((Liveness::Dead, None)));
        assert_eq!(cached_verdict(Some("1")), Some((Liveness::Alive, None)));
        assert_eq!(cached_verdict(Some("1:1080")), Some((Liveness::Alive, Some(1080))));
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
