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

/// Native Rust client for the `ghoshRitesh12/aniwatch-api` v2 HiAnime/Zoro REST architecture:
/// - `GET /api/v2/hianime/search?q={query}`
/// - `GET /api/v2/hianime/anime/{animeId}/episodes`
/// - `GET /api/v2/hianime/episode/sources?animeEpisodeId={episodeId}&server={hd-1|hd-2}&category={dub|sub}`
pub struct AniwatchClient {
    client: reqwest::Client,
    pool: RwLock<Option<Arc<HostPool>>>,
    hedge_delay_ms: u64,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

#[derive(Debug, Deserialize)]
struct SearchEnvelope {
    #[serde(default)]
    success: bool,
    data: Option<SearchData>,
}

#[derive(Debug, Deserialize)]
struct SearchData {
    #[serde(default)]
    animes: Vec<SearchAnimeItem>,
}

#[derive(Debug, Deserialize)]
struct SearchAnimeItem {
    id: Option<String>,
    name: Option<String>,
    #[serde(default)]
    episodes: Option<SearchEpisodeCounts>,
}

#[derive(Debug, Deserialize)]
struct SearchEpisodeCounts {
    #[serde(default)]
    sub: Option<u32>,
    #[serde(default)]
    dub: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct EpisodesEnvelope {
    #[serde(default)]
    success: bool,
    data: Option<EpisodesData>,
}

#[derive(Debug, Deserialize)]
struct EpisodesData {
    #[serde(default)]
    episodes: Vec<AnimeEpisode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnimeEpisode {
    number: Option<u32>,
    episode_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SourcesEnvelope {
    #[serde(default)]
    success: bool,
    data: Option<SourcesData>,
}

#[derive(Debug, Deserialize)]
struct SourcesData {
    #[serde(default)]
    headers: Option<SourceHeaders>,
    #[serde(default)]
    sources: Vec<SourceItem>,
    #[serde(default)]
    tracks: Vec<TrackItem>,
}

#[derive(Debug, Deserialize)]
struct SourceHeaders {
    #[serde(rename = "Referer", alias = "referer")]
    referer: Option<String>,
    #[serde(rename = "User-Agent", alias = "user-agent", alias = "userAgent")]
    user_agent: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceItem {
    url: Option<String>,
    #[serde(default, rename = "isM3U8")]
    is_m3u8: Option<bool>,
    quality: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TrackItem {
    file: Option<String>,
    label: Option<String>,
    kind: Option<String>,
}

impl AniwatchClient {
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

        let (anime_id, has_dub) = match self.resolve_anime_id(pool, meta).await {
            Ok(v) => v,
            Err(e) => {
                debug!("Aniwatch search miss for {}: {e}", meta.title);
                return Err(e);
            }
        };

        let ep_id = self.resolve_episode_id(pool, &anime_id, ep_num).await?;
        let mut streams = Vec::new();
        let mut subs = Vec::new();
        let mut seen_urls = HashSet::new();
        let mut seen_subs = HashSet::new();

        // Fetch English Dub (Tier 1) and Japanese Sub (Tier 2) concurrently.
        let sub_fut = self.fetch_category_sources(pool, &ep_id, "sub");
        let dub_fut = async {
            if has_dub {
                Some(self.fetch_category_sources(pool, &ep_id, "dub").await)
            } else {
                None
            }
        };
        let (sub_res, dub_opt) = tokio::join!(sub_fut, dub_fut);

        if let Some(Ok(data)) = dub_opt {
            self.collect_sources(
                data,
                "English",
                true,
                meta,
                ep_num,
                &mut streams,
                &mut subs,
                &mut seen_urls,
                &mut seen_subs,
            );
        }
        if let Ok(data) = sub_res {
            self.collect_sources(
                data,
                "Japanese",
                false,
                meta,
                ep_num,
                &mut streams,
                &mut subs,
                &mut seen_urls,
                &mut seen_subs,
            );
        } else if let Err(e) = sub_res {
            if streams.is_empty() {
                return Err(e);
            }
        }

        Ok((streams, subs))
    }

    async fn resolve_anime_id(&self, pool: &HostPool, meta: &CachedImdbMeta) -> Result<(String, bool)> {
        let kv_key = format!("aniwatch_id:{}", meta.imdb_id);
        if let Some(raw) = self.cache.get_kv(&kv_key) {
            if let Some((id, dub_flag)) = raw.split_once('|') {
                if !id.is_empty() {
                    return Ok((id.to_string(), dub_flag == "1"));
                }
            }
        }

        let encoded: String = url::form_urlencoded::byte_serialize(meta.title.as_bytes()).collect();
        let env: SearchEnvelope = self
            .get_json_pooled(pool, &format!("/api/v2/hianime/search?q={encoded}"))
            .await?;
        let animes = env
            .data
            .map(|d| d.animes)
            .unwrap_or_default();
        if !env.success && animes.is_empty() {
            return Err(anyhow!("Aniwatch search returned unsuccessful envelope"));
        }

        let mut best: Option<(i32, String, bool)> = None;
        for item in animes {
            let (Some(id), Some(name)) = (item.id, item.name) else {
                continue;
            };
            let score = title_similarity_score(&meta.title, &name);
            if score >= 55 && best.as_ref().map(|(s, _, _)| score > *s).unwrap_or(true) {
                let has_dub = item
                    .episodes
                    .as_ref()
                    .map(|e| e.dub.unwrap_or(0) > 0 || e.sub.is_none())
                    .unwrap_or(true);
                best = Some((score, id, has_dub));
            }
        }
        let (_, id, has_dub) = best.ok_or_else(|| anyhow!("No Aniwatch candidate matched {}", meta.title))?;
        self.cache
            .put_kv(&kv_key, &format!("{id}|{}", if has_dub { "1" } else { "0" }), 7 * 24 * 3600);
        Ok((id, has_dub))
    }

    async fn resolve_episode_id(&self, pool: &HostPool, anime_id: &str, ep_num: u32) -> Result<String> {
        let encoded: String = url::form_urlencoded::byte_serialize(anime_id.as_bytes()).collect();
        let env: EpisodesEnvelope = self
            .get_json_pooled(pool, &format!("/api/v2/hianime/anime/{encoded}/episodes"))
            .await?;
        let episodes = env.data.map(|d| d.episodes).unwrap_or_default();
        if !env.success && episodes.is_empty() {
            return Err(anyhow!("Aniwatch episodes returned unsuccessful envelope"));
        }
        episodes
            .into_iter()
            .find(|e| e.number == Some(ep_num))
            .and_then(|e| e.episode_id)
            .ok_or_else(|| anyhow!("Aniwatch episode {ep_num} not found for {anime_id}"))
    }

    async fn fetch_category_sources(
        &self,
        pool: &HostPool,
        ep_id: &str,
        category: &str,
    ) -> Result<SourcesData> {
        let enc_ep: String = url::form_urlencoded::byte_serialize(ep_id.as_bytes()).collect();
        let mut last_err = None;
        for server in ["hd-1", "hd-2"] {
            let path = format!(
                "/api/v2/hianime/episode/sources?animeEpisodeId={enc_ep}&server={server}&category={category}"
            );
            match self.get_json_pooled::<SourcesEnvelope>(pool, &path).await {
                Ok(env) => {
                    if let Some(data) = env.data {
                        if !env.success && data.sources.is_empty() {
                            continue;
                        }
                        if !data.sources.is_empty() {
                            return Ok(data);
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Aniwatch returned no sources for {ep_id} ({category})")))
    }

    async fn get_json_pooled<T: for<'de> Deserialize<'de>>(
        &self,
        pool: &HostPool,
        path: &str,
    ) -> Result<T> {
        let path_owned = path.to_string();
        pool.execute_hedged(|base| {
            let client = self.client.clone();
            let p = path_owned.clone();
            async move {
                let url = format!("{base}{p}");
                let resp = client
                    .get(&url)
                    .header("User-Agent", DESKTOP_CHROME_UA)
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(4))
                    .send()
                    .await
                    .map_err(|e| (anyhow!("Aniwatch transport error on {base}: {e}"), true))?;
                let code = resp.status().as_u16();
                if code != 200 {
                    return Err((
                        anyhow!("Aniwatch HTTP {code} on {base}"),
                        is_retryable_status(code),
                    ));
                }
                let parsed = resp
                    .json::<T>()
                    .await
                    .map_err(|e| (anyhow!("Aniwatch JSON decode error on {base}: {e}"), true))?;
                Ok(parsed)
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_sources(
        &self,
        data: SourcesData,
        audio_language: &str,
        is_dub: bool,
        meta: &CachedImdbMeta,
        ep_num: u32,
        out_streams: &mut Vec<ResolvedStream>,
        out_subs: &mut Vec<ResolvedSubtitle>,
        seen_urls: &mut HashSet<String>,
        seen_subs: &mut HashSet<String>,
    ) {
        let referer = data
            .headers
            .as_ref()
            .and_then(|h| h.referer.clone())
            .filter(|s| !s.trim().is_empty());
        let user_agent = data
            .headers
            .as_ref()
            .and_then(|h| h.user_agent.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DESKTOP_CHROME_UA.to_string());
        let origin = referer.as_deref().and_then(origin_from_url);
        let filename = format!(
            "{} E{:02}{}",
            meta.title,
            ep_num,
            if is_dub { " [English Dub]" } else { " [Sub]" }
        );

        for src in data.sources {
            let Some(url) = src.url.map(|s| s.trim().to_string()) else {
                continue;
            };
            if url.is_empty() || !self.is_allowed_url(&url) || !seen_urls.insert(url.clone()) {
                continue;
            }
            let is_hls = src
                .is_m3u8
                .unwrap_or_else(|| url.to_ascii_lowercase().contains(".m3u8"));
            let height = parse_quality_height(src.quality.as_deref().unwrap_or(""));
            out_streams.push(ResolvedStream {
                provider: "Aniwatch".to_string(),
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
                user_agent: Some(user_agent.clone()),
                cookie: None,
                resource_id: None,
                is_dash: false,
                is_hls,
                is_torrent: false,
                // Top priority anime source (+1000 tier in ranking.rs).
                cdn_rank: if is_dub { 120 } else { 112 },
                known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            });
        }

        for track in data.tracks {
            let kind = track.kind.as_deref().unwrap_or("").to_ascii_lowercase();
            if !kind.is_empty() && kind != "captions" && kind != "subtitles" {
                continue;
            }
            let Some(file) = track.file.map(|s| s.trim().to_string()) else {
                continue;
            };
            if file.is_empty() || !self.is_allowed_url(&file) || !seen_subs.insert(file.clone()) {
                continue;
            }
            let label = track.label.unwrap_or_else(|| "Unknown".to_string());
            out_subs.push(ResolvedSubtitle {
                provider: "Aniwatch".to_string(),
                url: file,
                language: normalize_lang(&label),
                label,
                referer: referer.clone(),
                origin: origin.clone(),
                user_agent: Some(user_agent.clone()),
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

fn parse_quality_height(raw: &str) -> u32 {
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
