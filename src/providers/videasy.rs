use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::origin_from_url;
use anyhow::{anyhow, Result};
use futures_util::future::join_all;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Native Rust port of `Dhairya3391/kari/internal/provider/videasy`.
/// Note: upstream `api.videasy.org` enforces a `cap.js` PoW `x-cap-pass` header. This client
/// sends a user-supplied `VIDEASY_CAP_PASS` when configured and reports HTTP 401/403 cleanly
/// so the circuit breaker cools it down without attempting any PoW bypass.
pub struct VideasyClient {
    client: reqwest::Client,
    api_base: String,
    player_base: String,
    cap_pass: Option<String>,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

#[derive(Debug, Deserialize)]
struct SourcesListing {
    #[serde(default)]
    sources: Vec<SourceEntry>,
}

#[derive(Debug, Deserialize)]
struct SourceEntry {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LaneResponse {
    #[serde(default)]
    streams: Vec<LaneStream>,
}

#[derive(Debug, Deserialize)]
struct LaneStream {
    kind: Option<String>,
    url: Option<String>,
    label: Option<String>,
    codec: Option<String>,
}

impl VideasyClient {
    pub fn new(
        client: reqwest::Client,
        api_base: String,
        player_base: String,
        cap_pass: Option<String>,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        Self {
            client,
            api_base: api_base.trim_end_matches('/').to_string(),
            player_base: player_base.trim_end_matches('/').to_string(),
            cap_pass: cap_pass.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            tmdb_api_key,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub async fn fetch_streams(
        &self,
        meta: &CachedImdbMeta,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<ResolvedStream>> {
        let Some(tmdb_id) = resolve_tmdb_id(
            &self.client,
            &self.cache,
            meta,
            self.tmdb_api_key.as_deref(),
        )
        .await
        else {
            return Ok(Vec::new());
        };

        let is_tv = meta.media_type == "series" || season.is_some() || episode.is_some();
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let media_type = if is_tv { "tv" } else { "movie" };

        let names = self.fetch_source_names().await?;
        if names.is_empty() {
            return Ok(Vec::new());
        }

        let referer = if is_tv {
            format!("{}/tv/{tmdb_id}/{s}/{e}", self.player_base)
        } else {
            format!("{}/movie/{tmdb_id}", self.player_base)
        };
        let origin = origin_from_url(&self.player_base);
        let filename = if is_tv {
            format!("{} S{:02}E{:02}", meta.title, s, e)
        } else {
            meta.title.clone()
        };

        let futs = names
            .into_iter()
            .take(8)
            .map(|name| self.fetch_lane(name, tmdb_id, media_type, s, e));

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut first_err = None;
        for res in join_all(futs).await {
            match res {
                Ok((lane, streams)) => {
                    for ls in streams {
                        if let Some(rs) = self.map_stream(&lane, ls, &referer, origin.as_deref(), &filename) {
                            if seen.insert(rs.url.clone()) {
                                out.push(rs);
                            }
                        }
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if out.is_empty() {
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(out)
    }

    async fn fetch_source_names(&self) -> Result<Vec<String>> {
        let target = format!("{}/sources", self.api_base);
        let body = self.get_json_text(&target).await?;
        let listing: SourcesListing = serde_json::from_str(&body)?;
        Ok(listing
            .sources
            .into_iter()
            .filter_map(|s| s.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()))
            .collect())
    }

    async fn fetch_lane(
        &self,
        name: String,
        tmdb_id: u64,
        media_type: &str,
        season: u32,
        episode: u32,
    ) -> Result<(String, Vec<LaneStream>)> {
        let enc_name: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        let target = if media_type == "tv" {
            format!(
                "{}/sources/{enc_name}?tmdb={tmdb_id}&type=tv&season={season}&episode={episode}",
                self.api_base
            )
        } else {
            format!(
                "{}/sources/{enc_name}?tmdb={tmdb_id}&type=movie",
                self.api_base
            )
        };
        let body = self.get_json_text(&target).await?;
        let payload: LaneResponse = serde_json::from_str(&body)?;
        Ok((name, payload.streams))
    }

    async fn get_json_text(&self, target: &str) -> Result<String> {
        let mut req = self
            .client
            .get(target)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Accept", "application/json")
            .header("Origin", &self.player_base)
            .header("Referer", format!("{}/", self.player_base))
            .timeout(Duration::from_secs(4));
        if let Some(ref pass) = self.cap_pass {
            req = req.header("x-cap-pass", pass);
        }
        let resp = req.send().await?;
        let code = resp.status().as_u16();
        if code == 401 || code == 403 {
            return Err(anyhow!("Videasy HTTP {code} (cap pass required)"));
        }
        if code != 200 {
            return Err(anyhow!("Videasy HTTP {code}"));
        }
        Ok(resp.text().await?)
    }

    fn map_stream(
        &self,
        _lane: &str,
        stream: LaneStream,
        referer: &str,
        origin: Option<&str>,
        filename: &str,
    ) -> Option<ResolvedStream> {
        let raw_url = stream.url?.trim().to_string();
        if raw_url.is_empty() || !self.is_allowed_url(&raw_url) {
            return None;
        }
        let kind = stream.kind.as_deref().unwrap_or("").trim().to_ascii_lowercase();
        let is_hls = match kind.as_str() {
            "hls" | "m3u8" => true,
            "mp4" => false,
            _ => {
                if raw_url.to_ascii_lowercase().contains(".m3u8") {
                    true
                } else if raw_url.to_ascii_lowercase().contains(".mp4") {
                    false
                } else {
                    return None;
                }
            }
        };
        let height = parse_label_height(stream.label.as_deref().unwrap_or(""));
        let codec = normalize_codec(stream.codec.as_deref().unwrap_or(""));

        Some(ResolvedStream {
            provider: "Videasy".to_string(),
            url: raw_url,
            format: if is_hls { "HLS".to_string() } else { "MP4".to_string() },
            codec,
            audio_codec: "AAC".to_string(),
            audio_language: "Unknown".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height,
            file_size: None,
            filename: Some(filename.to_string()),
            referer: Some(referer.to_string()),
            origin: origin.map(|s| s.to_string()),
            user_agent: Some(DESKTOP_CHROME_UA.to_string()),
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls,
            is_torrent: false,
            cdn_rank: 93,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            })
    }

    fn is_allowed_url(&self, raw: &str) -> bool {
        if self.allow_insecure_test_upstream {
            return Url::parse(raw)
                .map(|u| matches!(u.scheme(), "http" | "https"))
                .unwrap_or(false);
        }
        validate_playback_url(raw)
    }
}

pub fn parse_label_height(raw: &str) -> u32 {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("2160") || lower.contains("4k") {
        2160
    } else if lower.contains("1080") {
        1080
    } else if lower.contains("720") {
        720
    } else if lower.contains("480") {
        480
    } else {
        1080
    }
}

fn normalize_codec(raw: &str) -> String {
    let u = raw.to_ascii_uppercase();
    if u.contains("HEVC") || u.contains("265") {
        "HEVC".to_string()
    } else if u.contains("AV1") {
        "AV1".to_string()
    } else {
        "H.264".to_string()
    }
}
