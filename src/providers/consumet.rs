use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream, ResolvedSubtitle};
use crate::host_pool::{is_retryable_status, HostMetrics, HostPool};
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::moviebox::title_similarity_score;
use crate::providers::origin_from_url;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

pub struct ConsumetClient {
    client: reqwest::Client,
    pool: RwLock<Option<Arc<HostPool>>>,
    hedge_delay_ms: u64,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

#[derive(Debug, Deserialize)]
struct ZoroSearchResponse {
    #[serde(default)]
    results: Vec<ZoroSearchItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZoroSearchItem {
    id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    sub: Option<u32>,
    #[serde(default)]
    dub: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZoroInfoResponse {
    #[serde(default)]
    episodes: Vec<ZoroEpisode>,
}

#[derive(Debug, Deserialize)]
struct ZoroEpisode {
    id: Option<String>,
    number: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ZoroWatchResponse {
    #[serde(default)]
    headers: Option<ZoroWatchHeaders>,
    #[serde(default)]
    sources: Vec<ZoroSource>,
    #[serde(default)]
    subtitles: Vec<ZoroSubtitle>,
}

#[derive(Debug, Deserialize)]
struct ZoroWatchHeaders {
    #[serde(rename = "Referer", alias = "referer")]
    referer: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZoroSource {
    url: Option<String>,
    #[serde(default, rename = "isM3U8")]
    is_m3u8: Option<bool>,
    quality: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ZoroSubtitle {
    url: Option<String>,
    lang: Option<String>,
}

impl ConsumetClient {
    pub fn new(
        client: reqwest::Client,
        api_urls: Vec<String>,
        hedge_delay_ms: u64,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        let cleaned: Vec<String> = api_urls
            .into_iter()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let pool = if cleaned.is_empty() {
            None
        } else {
            Some(Arc::new(HostPool::new(cleaned, hedge_delay_ms)))
        };
        Self {
            client,
            pool: RwLock::new(pool),
            hedge_delay_ms,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.pool.read().unwrap().is_some()
    }

    pub fn host_metrics(&self) -> Vec<HostMetrics> {
        self.pool
            .read()
            .unwrap()
            .as_ref()
            .map(|p| p.snapshot())
            .unwrap_or_default()
    }

    pub fn update_hosts(&self, new_urls: Vec<String>) -> bool {
        let cleaned: Vec<String> = new_urls
            .into_iter()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        let mut guard = self.pool.write().unwrap();
        if let Some(ref pool) = *guard {
            pool.replace_hosts(cleaned)
        } else {
            *guard = Some(Arc::new(HostPool::new(cleaned, self.hedge_delay_ms)));
            true
        }
    }

    pub async fn fetch_streams_and_subs(
        &self,
        meta: &CachedImdbMeta,
        _season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)> {
        let Some(pool) = self.pool.read().unwrap().clone() else {
            return Ok((Vec::new(), Vec::new()));
        };
        let pool = pool.as_ref();
        let ep_num = episode.unwrap_or(1);

        let (zoro_id, has_dub) = match self.resolve_zoro_id(pool, meta).await {
            Ok(v) => v,
            Err(e) => {
                debug!("Consumet mirrors failed for {}: {e}", meta.title);
                return Err(e);
            }
        };

        let info = self.fetch_info(pool, &zoro_id).await?;
        let ep_id = info
            .episodes
            .into_iter()
            .find(|ep| ep.number == Some(ep_num))
            .and_then(|ep| ep.id)
            .ok_or_else(|| anyhow!("Consumet episode {ep_num} not found for {zoro_id}"))?;

        let mut streams = Vec::new();
        let mut subs = Vec::new();
        let mut seen_urls = HashSet::new();
        let mut seen_subs = HashSet::new();

        // Query English Dub (Tier 1 +1000) and Original Sub (Tier 2 +800) concurrently when available.
        let sub_fut = self.fetch_watch(pool, &ep_id, "sub");
        let dub_fut = async {
            if has_dub {
                Some(self.fetch_watch(pool, &ep_id, "dub").await)
            } else {
                None
            }
        };
        let (sub_res, dub_opt) = tokio::join!(sub_fut, dub_fut);

        if let Some(Ok(dub_resp)) = dub_opt {
            self.collect_watch_response(dub_resp, "English", true, meta, ep_num, &mut streams, &mut subs, &mut seen_urls, &mut seen_subs);
        }
        if let Ok(sub_resp) = sub_res {
            self.collect_watch_response(sub_resp, "Japanese", false, meta, ep_num, &mut streams, &mut subs, &mut seen_urls, &mut seen_subs);
        } else if let Err(e) = sub_res {
            if streams.is_empty() {
                return Err(e);
            }
        }

        Ok((streams, subs))
    }

    async fn resolve_zoro_id(&self, pool: &HostPool, meta: &CachedImdbMeta) -> Result<(String, bool)> {
        let cache_key = format!("consumet_zoro:{}", meta.imdb_id);
        if let Some(raw) = self.cache.get_kv(&cache_key) {
            if let Some((id, dub_flag)) = raw.split_once('|') {
                if !id.is_empty() {
                    return Ok((id.to_string(), dub_flag == "1"));
                }
            }
        }

        let encoded: String = url::form_urlencoded::byte_serialize(meta.title.as_bytes()).collect();
        let path = format!("/anime/zoro/{encoded}");
        let data: ZoroSearchResponse = self.get_json_pooled(pool, &path, None).await?;

        let mut best: Option<(i32, String, bool)> = None;
        for item in data.results {
            let (Some(id), Some(title)) = (item.id, item.title) else {
                continue;
            };
            let score = title_similarity_score(&meta.title, &title);
            if score >= 55 && best.as_ref().map(|(s, _, _)| score > *s).unwrap_or(true) {
                let has_dub = item.dub.unwrap_or(0) > 0 || item.sub.is_none();
                best = Some((score, id, has_dub));
            }
        }
        let (_, id, has_dub) = best.ok_or_else(|| anyhow!("No Consumet Zoro match for {}", meta.title))?;
        self.cache
            .put_kv(&cache_key, &format!("{id}|{}", if has_dub { "1" } else { "0" }), 7 * 24 * 3600);
        Ok((id, has_dub))
    }

    async fn fetch_info(&self, pool: &HostPool, id: &str) -> Result<ZoroInfoResponse> {
        let encoded: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
        let primary = format!("/anime/zoro/info?id={encoded}");
        let fallback = format!("/anime/zoro/info/{encoded}");
        self.get_json_pooled(pool, &primary, Some(&fallback)).await
    }

    async fn fetch_watch(&self, pool: &HostPool, ep_id: &str, category: &str) -> Result<ZoroWatchResponse> {
        let encoded: String = url::form_urlencoded::byte_serialize(ep_id.as_bytes()).collect();
        let primary = format!("/anime/zoro/watch?episodeId={encoded}&category={category}");
        let fallback = format!("/anime/zoro/watch/{encoded}?category={category}");
        self.get_json_pooled(pool, &primary, Some(&fallback)).await
    }

    /// Fail over across every mirror in `pool` on HTTP 451 (DMCA block), 403, 429, 5xx,
    /// transport failures, or non-JSON bodies (e.g. misconfigured static deploys).
    async fn get_json_pooled<T: for<'de> Deserialize<'de>>(
        &self,
        pool: &HostPool,
        primary_path: &str,
        fallback_path: Option<&str>,
    ) -> Result<T> {
        let primary_owned = primary_path.to_string();
        let fallback_owned = fallback_path.map(|s| s.to_string());
        pool.execute_hedged(|base| {
            let client = self.client.clone();
            let p = primary_owned.clone();
            let fb = fallback_owned.clone();
            async move {
                let primary_url = format!("{base}{p}");
                let resp = client
                    .get(&primary_url)
                    .header("User-Agent", DESKTOP_CHROME_UA)
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(4))
                    .send()
                    .await
                    .map_err(|e| (anyhow!("Consumet transport error on {base}: {e}"), true))?;
                let code = resp.status().as_u16();
                if code == 200 {
                    return parse_json_checked::<T>(resp, &base).await;
                }
                if code == 404 {
                    if let Some(fb_path) = fb {
                        let fb_url = format!("{base}{fb_path}");
                        let fb_resp = client
                            .get(&fb_url)
                            .header("User-Agent", DESKTOP_CHROME_UA)
                            .header("Accept", "application/json")
                            .timeout(Duration::from_secs(4))
                            .send()
                            .await
                            .map_err(|e| (anyhow!("Consumet fallback transport error on {base}: {e}"), true))?;
                        let fb_code = fb_resp.status().as_u16();
                        if fb_code == 200 {
                            return parse_json_checked::<T>(fb_resp, &base).await;
                        }
                        return Err((
                            anyhow!("Consumet HTTP {fb_code} on {base}"),
                            is_retryable_status(fb_code) || fb_code == 451,
                        ));
                    }
                }
                Err((
                    anyhow!("Consumet HTTP {code} on {base}"),
                    is_retryable_status(code) || code == 451,
                ))
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_watch_response(
        &self,
        resp: ZoroWatchResponse,
        audio_language: &str,
        is_dub: bool,
        meta: &CachedImdbMeta,
        ep_num: u32,
        out_streams: &mut Vec<ResolvedStream>,
        out_subs: &mut Vec<ResolvedSubtitle>,
        seen_urls: &mut HashSet<String>,
        seen_subs: &mut HashSet<String>,
    ) {
        let referer = resp.headers.and_then(|h| h.referer).filter(|s| !s.is_empty());
        let origin = referer.as_deref().and_then(origin_from_url);
        let filename = format!(
            "{} E{:02}{}",
            meta.title,
            ep_num,
            if is_dub { " [English Dub]" } else { " [Sub]" }
        );

        for src in resp.sources {
            let Some(url) = src.url.map(|s| s.trim().to_string()) else {
                continue;
            };
            if url.is_empty() || !self.is_allowed_url(&url) || !seen_urls.insert(url.clone()) {
                continue;
            }
            let is_hls = src.is_m3u8.unwrap_or_else(|| url.to_ascii_lowercase().contains(".m3u8"));
            let height = parse_quality_height(src.quality.as_deref().unwrap_or(""));
            out_streams.push(ResolvedStream {
                provider: "Consumet".to_string(),
                url,
                format: if is_hls { "HLS".to_string() } else { "MP4".to_string() },
                codec: "H.264".to_string(),
                audio_codec: "AAC".to_string(),
                audio_language: audio_language.to_string(),
                is_hindi: false,
                is_dual_audio: false,
                height,
                file_size: None,
                filename: Some(filename.clone()),
                referer: referer.clone(),
                origin: origin.clone(),
                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                cookie: None,
                resource_id: None,
                is_dash: false,
                is_hls,
                is_torrent: false,
                cdn_rank: if is_dub { 99 } else { 94 },
                known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            });
        }

        for sub in resp.subtitles {
            let Some(url) = sub.url.map(|s| s.trim().to_string()) else {
                continue;
            };
            if url.is_empty() || !self.is_allowed_url(&url) || !seen_subs.insert(url.clone()) {
                continue;
            }
            let label = sub.lang.unwrap_or_else(|| "Unknown".to_string());
            if label.eq_ignore_ascii_case("thumbnails") {
                continue;
            }
            out_subs.push(ResolvedSubtitle {
                provider: "Consumet".to_string(),
                url,
                language: normalize_lang(&label),
                label,
                referer: referer.clone(),
                origin: origin.clone(),
                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                cookie: None,
            });
        }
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

async fn parse_json_checked<T: for<'de> Deserialize<'de>>(
    resp: reqwest::Response,
    base: &str,
) -> std::result::Result<T, (anyhow::Error, bool)> {
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (anyhow!("Consumet read error on {base}: {e}"), true))?;
    // Misconfigured mirrors (e.g. returning raw JS/TS/HTML with 200 OK) must fail over immediately.
    if ct.contains("video/") || ct.contains("text/html") || ct.contains("javascript") {
        return Err((
            anyhow!("Consumet mirror {base} returned non-JSON content-type ({ct})"),
            true,
        ));
    }
    serde_json::from_slice::<T>(&bytes)
        .map_err(|e| (anyhow!("Consumet JSON decode error on {base}: {e}"), true))
}

pub fn parse_quality_height(raw: &str) -> u32 {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("2160") || lower.contains("4k") {
        2160
    } else if lower.contains("1080") {
        1080
    } else if lower.contains("720") {
        720
    } else if lower.contains("480") {
        480
    } else if lower.contains("360") {
        360
    } else {
        1080
    }
}

fn normalize_lang(label: &str) -> String {
    let l = label.to_ascii_lowercase();
    if l.contains("english") || l == "eng" || l == "en" {
        "eng".to_string()
    } else if l.contains("japanese") {
        "jpn".to_string()
    } else if l.contains("spanish") {
        "spa".to_string()
    } else if l.contains("french") {
        "fre".to_string()
    } else {
        label.trim().to_string()
    }
}
