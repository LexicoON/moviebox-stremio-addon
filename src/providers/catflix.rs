use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream, ResolvedSubtitle};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use anyhow::{anyhow, Result};
use futures_util::future::join_all;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

/// Native Rust port of `Dhairya3391/kari/internal/provider/catflix`.
/// Supports ZCDN (`/cdn`), sources lanes (`/sources`, `/sources/{name}`), and un-gated granite
/// subtitles (`/v1/...`). Uses optional user-supplied `CATFLIX_CAP_PASS` when configured and
/// returns HTTP 401/429 cleanly (60s breaker cooldown) without bypassing `cap.js`.
pub struct CatflixClient {
    client: reqwest::Client,
    site_base: String,
    sources_base: String,
    cdn_base: String,
    subs_base: String,
    cap_pass: Option<String>,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

#[derive(Debug, Deserialize)]
struct ZcdnResponse {
    #[serde(default)]
    ready: bool,
    url: Option<String>,
    rb: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SourcesListResponse {
    #[serde(default)]
    sources: Vec<SourceNameItem>,
}

#[derive(Debug, Deserialize)]
struct SourceNameItem {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LaneStreamsResponse {
    #[serde(default)]
    streams: Vec<LaneStreamItem>,
}

#[derive(Debug, Deserialize)]
struct LaneStreamItem {
    kind: Option<String>,
    url: Option<String>,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraniteSubItem {
    label: Option<String>,
    file: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsVariant {
    pub url: String,
    pub height: u32,
    pub bandwidth: u64,
}

impl CatflixClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: reqwest::Client,
        site_base: String,
        sources_base: String,
        cdn_base: String,
        subs_base: String,
        cap_pass: Option<String>,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        Self {
            client,
            site_base: site_base.trim_end_matches('/').to_string(),
            sources_base: sources_base.trim_end_matches('/').to_string(),
            cdn_base: cdn_base.trim_end_matches('/').to_string(),
            subs_base: subs_base.trim_end_matches('/').to_string(),
            cap_pass: cap_pass.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            tmdb_api_key,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub async fn fetch_streams_and_subs(
        &self,
        meta: &CachedImdbMeta,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)> {
        let Some(tmdb_id) = resolve_tmdb_id(
            &self.client,
            &self.cache,
            meta,
            self.tmdb_api_key.as_deref(),
        )
        .await
        else {
            return Ok((Vec::new(), Vec::new()));
        };

        let is_tv = meta.media_type == "series" || season.is_some() || episode.is_some();
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let filename = if is_tv {
            format!("{} S{:02}E{:02}", meta.title, s, e)
        } else {
            meta.title.clone()
        };

        let (zcdn_res, lanes_res, subs_res) = tokio::join!(
            self.fetch_zcdn(tmdb_id, is_tv, s, e),
            self.fetch_source_lanes(tmdb_id, is_tv, s, e),
            self.fetch_subtitles(tmdb_id, is_tv, s, e),
        );

        let mut candidates: Vec<(String, Option<String>)> = Vec::new();
        let mut seen_cands = HashSet::new();
        let mut last_err = None;

        match zcdn_res {
            Ok(Some(url)) => {
                if seen_cands.insert(url.clone()) {
                    candidates.push((url, None));
                }
            }
            Ok(None) => {}
            Err(err) => {
                debug!("Catflix ZCDN miss: {err}");
                last_err = Some(err);
            }
        }
        match lanes_res {
            Ok(items) => {
                for (url, label) in items {
                    if seen_cands.insert(url.clone()) {
                        candidates.push((url, label));
                    }
                }
            }
            Err(err) => {
                debug!("Catflix lanes miss: {err}");
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }

        let subs = subs_res.unwrap_or_default();
        if candidates.is_empty() {
            if let Some(err) = last_err {
                return Err(err);
            }
            return Ok((Vec::new(), subs));
        }

        let expand_futs = candidates.into_iter().take(4).map(|(master_url, label)| {
            let fname = filename.clone();
            async move { self.expand_candidate(&master_url, label.as_deref(), &fname).await }
        });
        let mut streams = Vec::new();
        let mut seen_urls = HashSet::new();
        for batch in join_all(expand_futs).await {
            for st in batch {
                if seen_urls.insert(st.url.clone()) {
                    streams.push(st);
                }
            }
        }
        Ok((streams, subs))
    }

    async fn expand_candidate(&self, master_url: &str, label: Option<&str>, filename: &str) -> Vec<ResolvedStream> {
        let mut out = Vec::new();
        if let Ok(resp) = self
            .client
            .get(master_url)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", format!("{}/", self.site_base))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    let variants = parse_hls_variants(&text, master_url);
                    for v in variants.into_iter().take(3) {
                        if self.is_allowed_url(&v.url) {
                            out.push(self.build_stream(v.url, v.height, filename));
                        }
                    }
                }
            }
        }
        // Always include the adaptive master or single-rendition fallback if allowed.
        if self.is_allowed_url(master_url) {
            let height = parse_catflix_height(label.unwrap_or(""));
            out.push(self.build_stream(master_url.to_string(), height, filename));
        }
        out
    }

    fn build_stream(&self, url: String, height: u32, filename: &str) -> ResolvedStream {
        ResolvedStream {
            provider: "Catflix".to_string(),
            url,
            format: "HLS".to_string(),
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "Unknown".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height,
            file_size: None,
            filename: Some(filename.to_string()),
            referer: Some(format!("{}/", self.site_base)),
            // SuppressOrigin=true matching Kari catflix_direct.go.
            origin: Some(String::new()),
            user_agent: Some(DESKTOP_CHROME_UA.to_string()),
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls: true,
            is_torrent: false,
            cdn_rank: 93,
            known_size: None,
            extra_headers: Vec::new(),
            visual_tags: Vec::new(),
        }
    }

    async fn fetch_zcdn(
        &self,
        tmdb_id: u64,
        is_tv: bool,
        season: u32,
        episode: u32,
    ) -> Result<Option<String>> {
        let target = if is_tv {
            format!(
                "{}/cdn?tmdb={tmdb_id}&type=tv&season={season}&episode={episode}",
                self.cdn_base
            )
        } else {
            format!("{}/cdn?tmdb={tmdb_id}&type=movie", self.cdn_base)
        };
        let resp = self.send_gated(&target).await?;
        let code = resp.status().as_u16();
        if code == 202 {
            return Ok(None);
        }
        if code == 401 || code == 429 {
            return Err(anyhow!("Catflix HTTP {code} (cap pass required or rate limited)"));
        }
        if code != 200 {
            return Err(anyhow!("Catflix HTTP {code}"));
        }
        let data: ZcdnResponse = resp.json().await?;
        if !data.ready {
            return Ok(None);
        }
        let mut master = data.url.unwrap_or_default().trim().to_string();
        if master.is_empty() {
            return Ok(None);
        }
        if let Some(rb) = data.rb.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            let sep = if master.contains('?') { '&' } else { '?' };
            let enc: String = url::form_urlencoded::byte_serialize(rb.as_bytes()).collect();
            master = format!("{master}{sep}_rb={enc}");
        }
        Ok(Some(master))
    }

    async fn fetch_source_lanes(
        &self,
        tmdb_id: u64,
        is_tv: bool,
        season: u32,
        episode: u32,
    ) -> Result<Vec<(String, Option<String>)>> {
        static LANE_RE: OnceLock<Regex> = OnceLock::new();
        let lane_re = LANE_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,40}$").unwrap());

        let list_url = format!("{}/sources", self.sources_base);
        let resp = self.send_gated(&list_url).await?;
        let code = resp.status().as_u16();
        if code == 404 {
            return Ok(Vec::new());
        }
        if code == 401 || code == 429 {
            return Err(anyhow!("Catflix HTTP {code} (cap pass required or rate limited)"));
        }
        if code != 200 {
            return Err(anyhow!("Catflix HTTP {code}"));
        }
        let data: SourcesListResponse = resp.json().await?;
        let names: Vec<String> = data
            .sources
            .into_iter()
            .filter_map(|s| s.name.map(|n| n.trim().to_string()))
            .filter(|n| lane_re.is_match(n))
            .take(6)
            .collect();

        let futs = names.into_iter().map(|lane| async move {
            let url = if is_tv {
                format!(
                    "{}/sources/{lane}?tmdb={tmdb_id}&type=tv&season={season}&episode={episode}",
                    self.sources_base
                )
            } else {
                format!("{}/sources/{lane}?tmdb={tmdb_id}&type=movie", self.sources_base)
            };
            let resp = self.send_gated(&url).await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let payload: LaneStreamsResponse = resp.json().await.ok()?;
            let mut list = Vec::new();
            for st in payload.streams {
                if let Some(ref k) = st.kind {
                    if !k.is_empty() && !k.eq_ignore_ascii_case("hls") {
                        continue;
                    }
                }
                if let Some(u) = st.url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    list.push((u, st.label));
                }
            }
            Some(list)
        });

        let mut out = Vec::new();
        for batch in join_all(futs).await.into_iter().flatten() {
            out.extend(batch);
        }
        Ok(out)
    }

    async fn fetch_subtitles(
        &self,
        tmdb_id: u64,
        is_tv: bool,
        season: u32,
        episode: u32,
    ) -> Result<Vec<ResolvedSubtitle>> {
        let target = if is_tv {
            format!("{}/v1/tv/{tmdb_id}/{season}/{episode}", self.subs_base)
        } else {
            format!("{}/v1/movie/{tmdb_id}", self.subs_base)
        };
        let resp = self
            .client
            .get(&target)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", format!("{}/", self.site_base))
            .header("Origin", &self.site_base)
            .timeout(Duration::from_secs(4))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let items: Vec<GraniteSubItem> = resp.json().await?;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in items {
            let Some(file) = item.file.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
                continue;
            };
            if !self.is_allowed_url(&file) || !seen.insert(file.clone()) {
                continue;
            }
            let raw_label = item.label.unwrap_or_else(|| "Unknown".to_string());
            out.push(ResolvedSubtitle {
                provider: "Catflix".to_string(),
                url: file,
                language: normalize_granite_lang(&raw_label),
                label: raw_label,
                referer: Some(format!("{}/", self.site_base)),
                origin: Some(String::new()),
                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                cookie: None,
            });
        }
        Ok(out)
    }

    async fn send_gated(&self, target: &str) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .get(target)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", format!("{}/", self.site_base))
            .header("Origin", &self.site_base)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(4));
        if let Some(ref pass) = self.cap_pass {
            req = req.header("x-cap-pass", pass);
        }
        Ok(req.send().await?)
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

pub fn parse_hls_variants(master: &str, master_url: &str) -> Vec<HlsVariant> {
    static RES_RE: OnceLock<Regex> = OnceLock::new();
    static BW_RE: OnceLock<Regex> = OnceLock::new();
    let res_re = RES_RE.get_or_init(|| Regex::new(r"(?i)\bRESOLUTION=(\d+)x(\d+)\b").unwrap());
    let bw_re = BW_RE.get_or_init(|| Regex::new(r"(?i)\bBANDWIDTH=(\d+)\b").unwrap());

    let Ok(base) = Url::parse(master_url) else {
        return Vec::new();
    };
    let mut variants = Vec::new();
    let mut pending = false;
    let mut cur_height = 0u32;
    let mut cur_bw = 0u64;

    for line in master.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("#EXT-X-STREAM-INF:") {
            pending = true;
            cur_height = res_re
                .captures(trimmed)
                .and_then(|c| c.get(2))
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0);
            cur_bw = bw_re
                .captures(trimmed)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            continue;
        }
        if pending && !trimmed.starts_with('#') {
            pending = false;
            if let Ok(full) = base.join(trimmed) {
                variants.push(HlsVariant {
                    url: full.to_string(),
                    height: if cur_height > 0 { cur_height } else { 1080 },
                    bandwidth: cur_bw,
                });
            }
        }
    }
    variants.sort_by(|a, b| b.height.cmp(&a.height).then_with(|| b.bandwidth.cmp(&a.bandwidth)));
    variants
}

fn parse_catflix_height(raw: &str) -> u32 {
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

fn normalize_granite_lang(raw: &str) -> String {
    let l = raw.to_ascii_lowercase();
    if l.contains("english") || l.starts_with("eng") {
        "eng".to_string()
    } else if l.contains("spanish") {
        "spa".to_string()
    } else if l.contains("french") {
        "fre".to_string()
    } else if l.contains("japanese") {
        "jpn".to_string()
    } else {
        raw.trim().to_string()
    }
}
