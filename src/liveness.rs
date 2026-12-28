//! Stream liveness validation: probes stream URLs before exposing them and drops dead links.
//!
//! Dead examples seen in practice: HLS URL answering HTTP 404 (or HTML error page instead of
//! `#EXTM3U`), MP4 answering 404/410/5xx. Results are cached in the kv store so cached bundles
//! do not re-probe on every request.
//!
//! Policy (fail-open on ambiguity):
//! - alive  (2xx/3xx/429, or valid `#EXTM3U` / `<MPD` body) -> keep, cache "1" 10 min
//! - dead   (400/401/403/404/405/410/451/5xx, or non-HLS body for an HLS URL, or non-MPD for .mpd) -> drop, cache "0" 5 min
//! - unknown (timeout / network error / body unreadable) -> keep, do not cache

use crate::cache::{CacheStore, ResolvedStream};
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_millis(2200);
const TOTAL_DEADLINE: Duration = Duration::from_millis(2600);
const ALIVE_TTL_SECS: u64 = 600;
const DEAD_TTL_SECS: u64 = 300;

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

/// Probe one stream URL.
pub async fn probe_stream(client: &reqwest::Client, stream: &ResolvedStream) -> Liveness {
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
        Err(_) => return Liveness::Unknown,
    };
    let status = resp.status().as_u16();
    if status == 429 {
        return Liveness::Unknown; // rate limit: transient, don't kill the stream
    }
    if status >= 400 {
        return Liveness::Dead;
    }

    // Read a small prefix of the body to validate playlist/manifest types.
    if is_hls || is_dash {
        let mut body = Vec::new();
        let mut resp = resp;
        while body.len() < 2048 {
            match tokio::time::timeout(Duration::from_millis(900), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let take = (2048 - body.len()).min(chunk.len());
                    body.extend_from_slice(&chunk[..take]);
                }
                Ok(Ok(None)) => break,
                _ => return Liveness::Unknown,
            }
        }
        let text = String::from_utf8_lossy(&body);
        let trimmed = text.trim_start_matches('\u{feff}').trim_start();
        if is_hls {
            if trimmed.starts_with("#EXTM3U") {
                return Liveness::Alive;
            }
            if trimmed.is_empty() {
                return Liveness::Unknown;
            }
            return Liveness::Dead;
        }
        if is_dash {
            if trimmed.starts_with("<?xml") || trimmed.contains("<MPD") {
                return Liveness::Alive;
            }
            if trimmed.is_empty() {
                return Liveness::Unknown;
            }
            return Liveness::Dead;
        }
    }
    Liveness::Alive
}

/// Filters a ranked stream list, removing dead URLs. Order is preserved.
pub async fn filter_live_streams(
    client: &reqwest::Client,
    cache: &CacheStore,
    streams: Vec<ResolvedStream>,
) -> Vec<ResolvedStream> {
    if streams.is_empty() {
        return streams;
    }
    let mut verdicts: Vec<Option<Liveness>> = Vec::with_capacity(streams.len());
    let mut to_probe: Vec<usize> = Vec::new();
    for (i, s) in streams.iter().enumerate() {
        let verdict = match cache.get_kv(&cache_key(&s.url)).as_deref() {
            Some("1") => Some(Liveness::Alive),
            Some("0") => Some(Liveness::Dead),
            _ => None,
        };
        if verdict.is_none() {
            to_probe.push(i);
        }
        verdicts.push(verdict);
    }

    if !to_probe.is_empty() {
        let futs = to_probe.iter().map(|&i| {
            let client = client.clone();
            let stream = streams[i].clone();
            async move { (i, probe_stream(&client, &stream).await) }
        });
        let results = tokio::time::timeout(TOTAL_DEADLINE, futures_util::future::join_all(futs)).await;
        if let Ok(list) = results {
            for (i, verdict) in list {
                verdicts[i] = Some(verdict);
                match verdict {
                    Liveness::Alive => cache.put_kv(&cache_key(&streams[i].url), "1", ALIVE_TTL_SECS),
                    Liveness::Dead => cache.put_kv(&cache_key(&streams[i].url), "0", DEAD_TTL_SECS),
                    Liveness::Unknown => {}
                }
            }
        }
        // On deadline: unresolved streams stay as-is (fail-open).
    }

    streams
        .into_iter()
        .zip(verdicts)
        .filter(|(_, verdict)| !matches!(verdict, Some(Liveness::Dead)))
        .map(|(s, _)| s)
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
}
