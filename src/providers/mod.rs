pub mod aniwatch;
pub mod catflix;
pub mod cinemeta;
pub mod consumet;
pub mod dramachi;
pub mod embed_su;
pub mod fourkhdhub;
pub mod kari_upstream;
pub mod latam;
pub mod miruro;
pub mod moviebox;
pub mod ollyembed;
pub mod ranking;
pub mod smashystream;
pub mod superembed;
pub mod torrentio;
pub mod videasy;
pub mod vidora;

use crate::cache::{
    CacheStore, CachedImdbMeta, CachedStreamBundle, RegisteredTarget, ResolvedStream,
    ResolvedSubtitle, StreamCacheLookup, DIRECT_LINK_STALE_GRACE_SECS, STREAM_STALE_GRACE_SECS,
};
use crate::config::AppConfig;
use crate::metrics::{classify_error, ProviderMetrics};
use crate::providers::aniwatch::AniwatchClient;
use crate::providers::catflix::CatflixClient;
use crate::providers::cinemeta::{resolve_imdb_meta, StremioContentId};
use crate::providers::consumet::ConsumetClient;
use crate::providers::dramachi::DramachiClient;
use crate::providers::embed_su::EmbedSuClient;
use crate::providers::fourkhdhub::FourKhdHubClient;
use crate::providers::kari_upstream::KariUpstreamClient;
use crate::providers::latam::LatamClient;
use crate::providers::miruro::MiruroClient;
use crate::providers::moviebox::MovieBoxClient;
use crate::providers::ollyembed::OllyEmbedClient;
use crate::providers::ranking::{
    filter_preferred_hindi_streams, format_stremio_stream_for_content, is_english_subtitle,
    is_fast_english_1080p_hit, is_latino_stream, is_soft_grace_hit, is_spanish_stream,
    rank_streams_with_cap, sort_subtitles_english_first, StremioStream, StremioSubtitle,
};
use crate::providers::smashystream::SmashyStreamClient;
use crate::providers::superembed::SuperEmbedClient;
use crate::providers::torrentio::TorrentioClient;
use crate::providers::videasy::VideasyClient;
use crate::providers::vidora::VidoraClient;
use crate::remote_config::RemoteConfigState;
use crate::security::{now_unix_secs, TokenKind, TokenSigner};
use anyhow::Result;
use dashmap::{DashMap, DashSet};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};
use url::Url;

struct TaskResult {
    name: &'static str,
    streams: Vec<ResolvedStream>,
    subs: Vec<ResolvedSubtitle>,
    latency_ms: u64,
    err: Option<anyhow::Error>,
}

pub struct ProviderHub {
    pub config: Arc<AppConfig>,
    pub cache: Arc<CacheStore>,
    pub signer: TokenSigner,
    pub api_client: reqwest::Client,
    pub metrics: Arc<ProviderMetrics>,
    pub remote_config: RemoteConfigState,
    pub moviebox: Arc<MovieBoxClient>,
    pub dramachi: Arc<DramachiClient>,
    pub fourkhdhub: Arc<FourKhdHubClient>,
    pub ollyembed: Arc<OllyEmbedClient>,
    pub kari_upstream: Arc<KariUpstreamClient>,
    pub embed_su: Arc<EmbedSuClient>,
    pub aniwatch: Arc<AniwatchClient>,
    pub superembed: Arc<SuperEmbedClient>,
    pub smashystream: Arc<SmashyStreamClient>,
    pub consumet: Arc<ConsumetClient>,
    pub videasy: Arc<VideasyClient>,
    pub vidora: Arc<VidoraClient>,
    pub catflix: Arc<CatflixClient>,
    pub miruro: Arc<MiruroClient>,
    pub latam: Arc<LatamClient>,
    pub torrentio: Arc<TorrentioClient>,
    /// Embedded torrent engine, attached by `main` after creation (used for preflight probes).
    torrents: OnceLock<Arc<crate::torrent::TorrentManager>>,
    prewarm_inflight: DashSet<String>,
    swr_inflight: DashSet<String>,
    bundle_locks: DashMap<String, Arc<Mutex<()>>>,
}

impl ProviderHub {
    pub fn new(
        config: Arc<AppConfig>,
        cache: Arc<CacheStore>,
        signer: TokenSigner,
        api_client: reqwest::Client,
    ) -> Self {
        let metrics = Arc::new(ProviderMetrics::new(config.provider_cooldown_secs));
        Self::new_with_metrics(config, cache, signer, api_client, metrics)
    }

    pub fn new_with_metrics(
        config: Arc<AppConfig>,
        cache: Arc<CacheStore>,
        signer: TokenSigner,
        api_client: reqwest::Client,
        metrics: Arc<ProviderMetrics>,
    ) -> Self {
        let allow_insecure = config.allow_insecure_test_upstream;
        let moviebox = Arc::new(MovieBoxClient::new(
            api_client.clone(),
            config.moviebox_hosts.clone(),
            config.hedge_delay_ms,
            cache.clone(),
        ));
        let dramachi = Arc::new(DramachiClient::new(
            api_client.clone(),
            config.dramachi_url.clone(),
            cache.clone(),
        ));
        let fourkhdhub = Arc::new(
            FourKhdHubClient::new(
                api_client.clone(),
                config.fourkhdhub_hosts.clone(),
                config.hedge_delay_ms,
                cache.clone(),
            )
            .with_direct_link_mode(config.direct_link_mode),
        );
        let ollyembed = Arc::new(OllyEmbedClient::new(
            api_client.clone(),
            config.ollyembed_url.clone(),
            config.ollyembed_servers_api.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let kari_upstream = Arc::new(KariUpstreamClient::new(
            api_client.clone(),
            config.movysx_api_base.clone(),
            config.vidgold_api_base.clone(),
            config.vidgold_player_base.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let embed_su = Arc::new(EmbedSuClient::new(
            api_client.clone(),
            config.embed_su_url.clone(),
            config.vidsrc_url.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let aniwatch = Arc::new(AniwatchClient::new(
            api_client.clone(),
            config.aniwatch_api_urls.clone(),
            config.hedge_delay_ms,
            cache.clone(),
            allow_insecure,
        ));
        let superembed = Arc::new(SuperEmbedClient::new(
            api_client.clone(),
            config.superembed_url.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let smashystream = Arc::new(SmashyStreamClient::new(
            api_client.clone(),
            config.smashystream_url.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let consumet = Arc::new(ConsumetClient::new(
            api_client.clone(),
            config.consumet_api_urls.clone(),
            config.hedge_delay_ms,
            cache.clone(),
            allow_insecure,
        ));
        let videasy = Arc::new(VideasyClient::new(
            api_client.clone(),
            config.videasy_api_base.clone(),
            config.videasy_player_base.clone(),
            config.videasy_cap_pass.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let vidora = Arc::new(VidoraClient::new(
            api_client.clone(),
            config.vidora_site_base.clone(),
            config.vidora_stream_base.clone(),
            config.vidora_subs_base.clone(),
            config.vidora_content_base.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let catflix = Arc::new(CatflixClient::new(
            api_client.clone(),
            config.catflix_site_base.clone(),
            config.catflix_sources_base.clone(),
            config.catflix_cdn_base.clone(),
            config.catflix_subs_base.clone(),
            config.catflix_cap_pass.clone(),
            config.tmdb_api_key.clone(),
            cache.clone(),
            allow_insecure,
        ));
        let miruro = Arc::new(MiruroClient::new(
            api_client.clone(),
            config.miruro_base.clone(),
            cache.clone(),
            allow_insecure,
        ));

        let torrentio = Arc::new(TorrentioClient::new(api_client.clone()));

        let has_remote_cfg = config.remote_config_url.is_some();
        let latam = Arc::new(
            LatamClient::new(api_client.clone(), allow_insecure)
                .with_torrents(config.torrent_enabled),
        );
        Self {
            config,
            cache,
            signer,
            api_client,
            metrics,
            remote_config: RemoteConfigState::new(has_remote_cfg),
            moviebox,
            dramachi,
            fourkhdhub,
            ollyembed,
            kari_upstream,
            embed_su,
            aniwatch,
            superembed,
            smashystream,
            consumet,
            videasy,
            vidora,
            catflix,
            miruro,
            latam,
            torrentio,
            torrents: OnceLock::new(),
            prewarm_inflight: DashSet::new(),
            swr_inflight: DashSet::new(),
            bundle_locks: DashMap::new(),
        }
    }

    pub async fn resolve_streams_for_stremio(
        self: &Arc<Self>,
        content: &StremioContentId,
        base_url: &str,
    ) -> Result<(Vec<StremioStream>, bool)> {
        let (streams, cache_hit, _) = self.resolve_streams_with_top_target(content, base_url).await?;
        Ok((streams, cache_hit))
    }

    /// Lets `main` hand the embedded torrent engine to the hub (used by the preflight filter).
    pub fn set_torrents(&self, torrents: Arc<crate::torrent::TorrentManager>) {
        let _ = self.torrents.set(torrents);
    }

    fn torrent_stream_key(stream: &ResolvedStream) -> Option<String> {
        if !stream.is_torrent {
            return None;
        }
        crate::torrent::MagnetLink::parse(&stream.url)
            .and_then(|m| m.info_hash_v1.or(m.info_hash_v2))
    }

    /// Drops duplicate torrent streams (same info-hash advertised by two providers, e.g. HackTorrent
    /// and Torrentio) keeping the first (best ranked) occurrence.
    fn dedupe_torrent_streams(streams: Vec<ResolvedStream>) -> Vec<ResolvedStream> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::with_capacity(streams.len());
        for s in streams {
            if let Some(key) = Self::torrent_stream_key(&s) {
                if !seen.insert(key) {
                    continue;
                }
            }
            out.push(s);
        }
        out
    }

    /// Smart-provider filter: metadata-only swarm probe for the top torrent candidates plus a
    /// tracker scrape for the rest, with a shared verdict cache (`tpf:<infohash>` in the kv store:
    /// "1" alive 30 min, "0" dead 10 min). Dead swarms are removed before the list is shown.
    async fn preflight_torrent_streams(self: &Arc<Self>, streams: Vec<ResolvedStream>) -> Vec<ResolvedStream> {
        if !self.config.torrent_preflight {
            return streams;
        }
        let Some(manager) = self.torrents.get() else {
            return streams;
        };
        if !manager.enabled() || !streams.iter().any(|s| s.is_torrent) {
            return streams;
        }
        if crate::watch::ACTIVE_PLAYERS.load(std::sync::atomic::Ordering::Relaxed) >= 2 {
            info!("preflight: omitido mientras hay 2+ reproducciones activas");
            return streams;
        }
        const MAX_PROBES: usize = 10;
        const BUDGET: Duration = Duration::from_millis(10000);
        const SCRAPE_BUDGET: Duration = Duration::from_millis(1600);
        const PROBE_TIMEOUT: Duration = Duration::from_millis(9500);
        let keys: Vec<Option<String>> = streams.iter().map(Self::torrent_stream_key).collect();
        let mut keep: Vec<bool> = vec![true; streams.len()];
        let mut to_probe: Vec<usize> = Vec::new();
        let mut to_scrape: Vec<usize> = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            let Some(h) = key else { continue };
            match self.cache.get_kv(&format!("tpf:{h}")).as_deref() {
                Some("0") => keep[i] = false,
                Some("1") => {}
                _ => {
                    if to_probe.len() < MAX_PROBES {
                        to_probe.push(i);
                    } else {
                        to_scrape.push(i);
                    }
                }
            }
        }
        if to_probe.is_empty() && to_scrape.is_empty() {
            return streams.into_iter().zip(keep).filter_map(|(s, k)| k.then_some(s)).collect();
        }
        let t0 = Instant::now();
        let mut set: JoinSet<(usize, Option<bool>)> = JoinSet::new();
        for &i in &to_probe {
            let mgr = Arc::clone(manager);
            let url = streams[i].url.clone();
            set.spawn(async move { (i, Some(mgr.preflight_magnet(&url, PROBE_TIMEOUT, true).await)) });
        }
        for &i in &to_scrape {
            let client = self.api_client.clone();
            let url = streams[i].url.clone();
            set.spawn(async move {
                let Some(m) = crate::torrent::MagnetLink::parse(&url) else { return (i, None) };
                let Some(h) = m.info_hash_v1.clone().or(m.info_hash_v2.clone()) else { return (i, None) };
                let mut trackers = m.trackers.clone();
                for t in crate::providers::torrentio::TRACKERS {
                    if !trackers.iter().any(|x| x == t) {
                        trackers.push((*t).to_string());
                    }
                }
                match crate::tracker_scrape::scrape_trackers(&client, &h, &trackers, SCRAPE_BUDGET).await {
                    Some((seeders, _)) => (i, Some(seeders > 0)),
                    None => (i, None),
                }
            });
        }
        let deadline = tokio::time::sleep(BUDGET);
        tokio::pin!(deadline);
        let mut dropped = 0usize;
        loop {
            tokio::select! {
                res = set.join_next() => {
                    match res {
                        Some(Ok((i, verdict))) => {
                            match verdict {
                                Some(true) => {
                                    if let Some(h) = keys[i].as_deref() {
                                        let ttl = if to_probe.contains(&i) { 1800 } else { 900 };
                                        self.cache.put_kv(&format!("tpf:{h}"), "1", ttl);
                                    }
                                }
                                Some(false) => {
                                    if let Some(h) = keys[i].as_deref() {
                                        self.cache.put_kv(&format!("tpf:{h}"), "0", 600);
                                    }
                                    keep[i] = false;
                                    dropped += 1;
                                }
                                None => {}
                            }
                        }
                        _ => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }
        set.abort_all();
        if dropped > 0 {
            info!("preflight: descartados {} torrents muertos ({}ms)", dropped, t0.elapsed().as_millis());
        }
        streams.into_iter().zip(keep).filter_map(|(s, k)| k.then_some(s)).collect()
    }

    pub async fn resolve_streams_with_top_target(
        self: &Arc<Self>,
        content: &StremioContentId,
        base_url: &str,
    ) -> Result<(Vec<StremioStream>, bool, Option<String>)> {
        let (bundle, cache_hit) = self.resolve_bundle_swr(content).await?;
        let meta_hint = self.cache.get_imdb_meta(&content.imdb_id, u64::MAX);
        let title_hint = meta_hint.as_ref().map(|m| m.title.clone());
        let year_hint = meta_hint.as_ref().and_then(|m| m.year);
        let ranked = filter_preferred_hindi_streams(
            rank_streams_with_cap(
                bundle.streams,
                &self.config.preferred_audio,
                self.config.max_file_size_bytes,
            ),
            self.config.hindi_only,
        );
        let ranked = Self::dedupe_torrent_streams(ranked);
        let ranked = if !self.config.direct_link_mode {
            self.preflight_torrent_streams(ranked).await
        } else {
            ranked
        };
        let ranked = if self.config.validate_streams_live && !self.config.direct_link_mode {
            crate::liveness::filter_live_streams(&self.api_client, Arc::clone(&self.cache), ranked).await
        } else {
            ranked
        };

        let mut out = Vec::with_capacity(ranked.len());
        let mut top_target_id: Option<String> = None;
        for stream in ranked {
            if self.config.direct_link_mode {
                // Zero-Egress Direct Link Mode: only emit open CDN links that do not require
                // Referer, Origin, or Cookie headers (Stremio's native player will not send them).
                if !is_direct_link_safe(&stream, self.config.allow_insecure_test_upstream) {
                    continue;
                }
                out.push(format_stremio_stream_for_content(
                    &stream,
                    stream.url.clone(),
                    cache_hit,
                    &content.media_type,
                    &content.imdb_id,
                    content.season,
                    content.episode,
                    title_hint.as_deref(),
                    year_hint,
                ));
            } else {
                let (target_id, play_url) = self.register_and_sign_stream(&stream, content, base_url);
                if top_target_id.is_none() && !stream.is_dash && !stream.is_torrent {
                    top_target_id = Some(target_id);
                }
                out.push(format_stremio_stream_for_content(
                    &stream,
                    play_url,
                    cache_hit,
                    &content.media_type,
                    &content.imdb_id,
                    content.season,
                    content.episode,
                    title_hint.as_deref(),
                    year_hint,
                ));
            }
        }

        if !out.is_empty() {
            if let Some(next_ep) = content.next_episode() {
                self.trigger_next_episode_prewarm(next_ep);
            }
        }

        Ok((out, cache_hit, top_target_id))
    }

    pub async fn resolve_subtitles_for_stremio(
        self: &Arc<Self>,
        content: &StremioContentId,
        base_url: &str,
    ) -> Result<Vec<StremioSubtitle>> {
        let (bundle, _) = self.resolve_bundle_swr(content).await?;
        let mut out = Vec::with_capacity(bundle.subtitles.len());
        for (idx, sub) in bundle.subtitles.iter().enumerate() {
            if self.config.english_subtitles_only && !is_english_subtitle(&sub.language) {
                continue;
            }
            let sub_url = if self.config.direct_link_mode {
                let needs_headers = sub.referer.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                    || sub.origin.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                    || sub.cookie.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);
                if needs_headers {
                    continue;
                }
                sub.url.clone()
            } else {
                self.register_and_sign_subtitle(sub, base_url)
            };
            out.push(StremioSubtitle {
                id: format!("mb-sub-{idx}"),
                url: sub_url,
                lang: sub.language.clone(),
            });
        }
        Ok(sort_subtitles_english_first(out))
    }

    /// Stale-While-Revalidate bundle lookup: serves fresh or within-grace stale bundles in <1ms
    /// and triggers a single deduplicated background refresh for stale entries.
    /// Uses a tighter 5-minute stale window in `DIRECT_LINK_MODE` so expiring signed CDN URLs do not 403.
    pub async fn resolve_bundle_swr(
        self: &Arc<Self>,
        content: &StremioContentId,
    ) -> Result<(CachedStreamBundle, bool)> {
        let cache_key = content.cache_key();
        let stale_grace = if self.config.direct_link_mode {
            DIRECT_LINK_STALE_GRACE_SECS
        } else {
            STREAM_STALE_GRACE_SECS
        };
        match self.cache.get_streams_with_stale(&cache_key, stale_grace) {
            StreamCacheLookup::Fresh(cached) => return Ok((cached, true)),
            StreamCacheLookup::Stale(stale) => {
                if self.swr_inflight.insert(cache_key.clone()) {
                    let hub = Arc::clone(self);
                    let content_bg = content.clone();
                    let key_bg = cache_key;
                    tokio::spawn(async move {
                        let _ = hub.refresh_bundle_uncached(&content_bg).await;
                        hub.swr_inflight.remove(&key_bg);
                    });
                }
                return Ok((stale, true));
            }
            StreamCacheLookup::Miss => {}
        }
        self.resolve_bundle(content).await
    }

    pub async fn resolve_bundle(&self, content: &StremioContentId) -> Result<(CachedStreamBundle, bool)> {
        let cache_key = content.cache_key();
        if let Some(cached) = self.cache.get_streams(&cache_key) {
            return Ok((cached, true));
        }

        if self.bundle_locks.len() > 2048 {
            self.bundle_locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        let lock = self
            .bundle_locks
            .entry(cache_key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        if let Some(cached) = self.cache.get_streams(&cache_key) {
            return Ok((cached, true));
        }

        let bundle = self.refresh_bundle_uncached(content).await?;
        Ok((bundle, false))
    }

    async fn refresh_bundle_uncached(&self, content: &StremioContentId) -> Result<CachedStreamBundle> {
        let cache_key = content.cache_key();
        let meta = resolve_imdb_meta(
            &self.api_client,
            &self.cache,
            &self.config.cinemeta_base_url,
            content,
        )
        .await?;

        let (streams, subtitles) = self.query_all_providers(&meta, content).await;
        let bundle = CachedStreamBundle {
            cache_key,
            streams,
            subtitles,
            expires_at: now_unix_secs().saturating_add(self.config.stream_cache_ttl_secs),
        };
        if !bundle.streams.is_empty() {
            self.cache.put_streams(&bundle);
        }
        Ok(bundle)
    }

    /// Happy Eyeballs + 800ms Soft-Grace Early Exit + Per-Provider 60s Circuit Breakers:
    /// Spawns all enabled, non-cooling providers concurrently inside a `JoinSet`. When the first
    /// 1080p+ English/Original HLS/MP4 stream arrives, we arm an 800ms soft-grace timer so other
    /// fast providers can contribute competing streams, then abort slower stragglers and return.
    async fn query_all_providers(
        &self,
        meta: &CachedImdbMeta,
        content: &StremioContentId,
    ) -> (Vec<ResolvedStream>, Vec<ResolvedSubtitle>) {
        const HARD_TIMEOUT: Duration = Duration::from_secs(7);
        let t_all = Instant::now();
        let mut set: JoinSet<TaskResult> = JoinSet::new();
        // When the user prefers Spanish/Latino audio, early-exit only arms after a longer grace so
        // the slower LATAM scrapers get a chance to contribute (their internal deadline is 3.5s).
        let latino_priority = self.config.preferred_audio.iter().any(|p| {
            let pl = p.trim().to_ascii_lowercase();
            matches!(pl.as_str(), "es" | "es-la" | "es_la" | "es-es" | "spa" | "spanish" | "latino" | "latam")
        });

        // MovieBox (primary signed mobile BFF — always requires Referer/Cookie headers, so skipped in DIRECT_LINK_MODE)
        if !self.config.direct_link_mode && !self.metrics.is_provider_cooling("mb") {
            let mb = Arc::clone(&self.moviebox);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = match mb.resolve_match(&meta).await {
                    Ok(m) => mb.fetch_streams_and_subs(&m, season, episode).await,
                    Err(e) => Err(e),
                };
                let (streams, subs, err) = unpack_pair("MovieBox", &meta.imdb_id, res);
                TaskResult { name: "mb", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // KariUpstream (MovySX + VidGold — always requires Origin/Referer headers, so skipped in DIRECT_LINK_MODE)
        if !self.config.direct_link_mode
            && self.config.enable_kari_upstream
            && !self.metrics.is_provider_cooling("kari")
        {
            let kari = Arc::clone(&self.kari_upstream);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = kari.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("KariUpstream", &meta.imdb_id, res);
                TaskResult { name: "kari", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        let allow_anime_providers = meta.is_likely_anime();

        // Aniwatch-API (Primary anime provider — HiAnime/Zoro v2, +1000 ranking tier)
        if allow_anime_providers
            && self.config.enable_aniwatch
            && self.aniwatch.is_configured()
            && !self.metrics.is_provider_cooling("aniwatch")
        {
            let aw = Arc::clone(&self.aniwatch);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = aw.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("Aniwatch", &meta.imdb_id, res);
                TaskResult { name: "aniwatch", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Miruro (Anime primary fallback — only run on Animation/Anime titles to avoid false matches on live-action shows like "From")
        if allow_anime_providers
            && self.config.enable_miruro
            && !self.metrics.is_provider_cooling("miruro")
        {
            let mr = Arc::clone(&self.miruro);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = mr.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("Miruro", &meta.imdb_id, res);
                TaskResult { name: "miruro", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Spanish-LATAM scraper sites (skipped in DIRECT_LINK_MODE: they need Referer/UA headers)
        if !self.config.direct_link_mode && self.config.enable_latam && self.latam.is_enabled() {
            let latam = Arc::clone(&self.latam);
            let meta = meta.clone();
            let content_owned = content.clone();
            set.spawn(async move {
                let t0 = Instant::now();
                let streams = latam.fetch_streams(&meta, &content_owned).await;
                TaskResult { name: "latam", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err: None }
            });
        }

        // Torrentio (public torrent index) → magnets served by the embedded torrent engine on the A25
        if !self.config.direct_link_mode
            && self.config.torrent_enabled
            && self.config.enable_torrentio
            && !self.metrics.is_provider_cooling("torrentio")
        {
            let tio = Arc::clone(&self.torrentio);
            let content_owned = content.clone();
            set.spawn(async move {
                let t0 = Instant::now();
                let streams = tio.fetch_streams(&content_owned).await;
                TaskResult { name: "torrentio", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err: None }
            });
        }

        // Vidora (Prism mbox + natsuki subs + optional Aphrodite)
        if self.config.enable_vidora && !self.metrics.is_provider_cooling("vidora") {
            let vd = Arc::clone(&self.vidora);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = vd.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("Vidora", &meta.imdb_id, res);
                TaskResult { name: "vidora", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Videasy (requires x-cap-pass when gated upstream; graceful 401/403 cooldown)
        if self.config.enable_videasy && !self.metrics.is_provider_cooling("videasy") {
            let ve = Arc::clone(&self.videasy);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = ve.fetch_streams(&meta, season, episode).await;
                let (streams, err) = unpack_streams("Videasy", &meta.imdb_id, res);
                TaskResult { name: "videasy", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Catflix (granite subs + ZCDN/lanes when cap pass configured)
        if self.config.enable_catflix && !self.metrics.is_provider_cooling("catflix") {
            let cf = Arc::clone(&self.catflix);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = cf.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("Catflix", &meta.imdb_id, res);
                TaskResult { name: "catflix", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // OllyEmbed
        if self.config.enable_ollyembed && !self.metrics.is_provider_cooling("oe") {
            let oe = Arc::clone(&self.ollyembed);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = oe.fetch_streams(&meta, season, episode).await;
                let (streams, err) = unpack_streams("OllyEmbed", &meta.imdb_id, res);
                TaskResult { name: "oe", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // SuperEmbed (multiembed.mov fallback)
        if self.config.enable_superembed && !self.metrics.is_provider_cooling("superembed") {
            let se = Arc::clone(&self.superembed);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = se.fetch_streams(&meta, season, episode).await;
                let (streams, err) = unpack_streams("SuperEmbed", &meta.imdb_id, res);
                TaskResult { name: "superembed", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // SmashyStream (embed.smashystream.com fallback)
        if self.config.enable_smashystream && !self.metrics.is_provider_cooling("smashystream") {
            let sm = Arc::clone(&self.smashystream);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = sm.fetch_streams(&meta, season, episode).await;
                let (streams, err) = unpack_streams("SmashyStream", &meta.imdb_id, res);
                TaskResult { name: "smashystream", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Embed.su / VidSrc fallback
        if self.config.enable_embed_su && !self.metrics.is_provider_cooling("embed_su") {
            let es = Arc::clone(&self.embed_su);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = es.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("EmbedSu", &meta.imdb_id, res);
                TaskResult { name: "embed_su", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Consumet API (Anime primary — English Dub / Original Sub)
        if allow_anime_providers
            && self.config.enable_consumet
            && self.consumet.is_configured()
            && !self.metrics.is_provider_cooling("consumet")
        {
            let cn = Arc::clone(&self.consumet);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = cn.fetch_streams_and_subs(&meta, season, episode).await;
                let (streams, subs, err) = unpack_pair("Consumet", &meta.imdb_id, res);
                TaskResult { name: "consumet", streams, subs, latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // Dramachi
        if self.config.enable_dramachi && !self.metrics.is_provider_cooling("dr") {
            let dr = Arc::clone(&self.dramachi);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            let hindi_only = self.config.hindi_only;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = match dr.resolve_match(&meta).await {
                    Ok(m) => dr.fetch_streams(&m, season, episode, hindi_only).await,
                    Err(e) => Err(e),
                };
                let (streams, err) = unpack_streams("Dramachi", &meta.imdb_id, res);
                TaskResult { name: "dr", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        // 4KHDHub (.dad / .fans HostPool failover)
        if self.config.enable_fourkhdhub && !self.metrics.is_provider_cooling("4kh") {
            let hd = Arc::clone(&self.fourkhdhub);
            let meta = meta.clone();
            let season = content.season;
            let episode = content.episode;
            let hindi_only = self.config.hindi_only;
            set.spawn(async move {
                let t0 = Instant::now();
                let res = match hd.resolve_match(&meta).await {
                    Ok(m) => hd.fetch_streams(&m, season, episode, hindi_only).await,
                    Err(e) => Err(e),
                };
                let (streams, err) = unpack_streams("4KHDHub", &meta.imdb_id, res);
                TaskResult { name: "4kh", streams, subs: Vec::new(), latency_ms: t0.elapsed().as_millis() as u64, err }
            });
        }

        let mut streams = Vec::new();
        let mut subs = Vec::new();
        let mut seen_urls = HashSet::new();
        let mut seen_subs = HashSet::new();
        let mut early_exit_reason: Option<&'static str> = None;
        let mut soft_grace_armed_by: Option<&'static str> = None;
        let mut soft_grace_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;
        let deadline = tokio::time::sleep(HARD_TIMEOUT);
        tokio::pin!(deadline);

        loop {
            if set.is_empty() {
                break;
            }
            tokio::select! {
                biased;

                res = set.join_next() => {
                    let Some(Ok(tr)) = res else {
                        continue;
                    };
                    let stream_count = tr.streams.len();
                    let (status_err, is_timeout, is_other) = match tr.err {
                        Some(ref e) => {
                            let (code, to) = classify_error(e);
                            let other = code.is_none() && !to && !is_catalog_miss(e);
                            (code, to, other)
                        }
                        None => (None, false, false),
                    };
                    self.metrics.record_provider_outcome(
                        tr.name,
                        tr.latency_ms,
                        stream_count,
                        status_err,
                        is_timeout,
                        is_other,
                    );

                    let mut qualified_hit = false;
                    let mut fast_english_hit = false;
                    for s in tr.streams {
                        // In DIRECT_LINK_MODE, only streams that survive the direct-link safety
                        // filter may arm soft-grace / early-exit; otherwise header-locked streams
                        // abort open providers (4KHDHub / Dramachi) and then get discarded.
                        let eligible_for_exit = !self.config.direct_link_mode
                            || is_direct_link_safe(&s, self.config.allow_insecure_test_upstream);
                        if eligible_for_exit {
                            if latino_priority {
                                // Any eligible hit starts the (longer) grace timer; English-only fast
                                // aborts are disabled so LATAM scrapers are not cut short.
                                let _ = is_latino_stream(&s) || is_spanish_stream(&s);
                                qualified_hit = true;
                            } else if is_fast_english_1080p_hit(&s) {
                                fast_english_hit = true;
                                qualified_hit = true;
                            } else if is_soft_grace_hit(&s) {
                                qualified_hit = true;
                            }
                        }
                        if seen_urls.insert(s.url.clone()) {
                            streams.push(s);
                        }
                    }
                    for sub in tr.subs {
                        if seen_subs.insert(sub.url.clone()) {
                            subs.push(sub);
                        }
                    }

                    let grace_dur = if latino_priority {
                        Duration::from_millis(self.config.soft_grace_ms.max(4600))
                    } else {
                        Duration::from_millis(self.config.soft_grace_ms)
                    };
                    // Aggressive Early-Exit: any verified 1080p+ English stream arriving in <800ms
                    // immediately aborts all other pending tasks (never risks hitting the 7s deadline).
                    if fast_english_hit && !self.config.hindi_only && t_all.elapsed() < grace_dur {
                        early_exit_reason = Some(tr.name);
                        set.abort_all();
                        break;
                    }

                    if qualified_hit && !self.config.hindi_only && soft_grace_sleep.is_none() {
                        soft_grace_armed_by = Some(tr.name);
                        if self.config.soft_grace_ms == 0 {
                            early_exit_reason = Some(tr.name);
                            set.abort_all();
                            break;
                        }
                        soft_grace_sleep = Some(Box::pin(tokio::time::sleep(grace_dur)));
                    }
                }

                _ = async {
                    if let Some(ref mut s) = soft_grace_sleep {
                        s.as_mut().await;
                    }
                }, if soft_grace_sleep.is_some() => {
                    early_exit_reason = soft_grace_armed_by;
                    set.abort_all();
                    break;
                }

                _ = &mut deadline => {
                    warn!("Providers hit 7s deadline for {}", content.cache_key());
                    set.abort_all();
                    break;
                }
            }
        }

        info!(
            "Providers for {}: streams={} subs={} soft_grace_exit={:?} ({}ms)",
            content.cache_key(),
            streams.len(),
            subs.len(),
            early_exit_reason,
            t_all.elapsed().as_millis()
        );
        (streams, subs)
    }

    pub fn trigger_next_episode_prewarm(self: &Arc<Self>, next: StremioContentId) {
        if !self.config.enable_precache_next_episode {
            return;
        }
        let key = next.cache_key();
        if self.cache.get_streams(&key).is_some() || !self.prewarm_inflight.insert(key.clone()) {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let res = hub.resolve_bundle(&next).await;
            if let Err(e) = res {
                warn!("Prewarm failed for {key}: {e}");
            } else {
                debug!("Prewarmed next episode {key}");
            }
            hub.prewarm_inflight.remove(&key);
        });
    }

    fn register_and_sign_stream(
        &self,
        stream: &ResolvedStream,
        content: &StremioContentId,
        base_url: &str,
    ) -> (String, String) {
        let target_id = stable_target_id("play", &stream.url, stream.cookie.as_deref());
        let allowed_host = Url::parse(&stream.url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
            .unwrap_or_default();

        let is_hls = !stream.is_torrent
            && (stream.is_hls
                || stream.format.eq_ignore_ascii_case("HLS")
                || stream.format.eq_ignore_ascii_case("M3U8")
                || stream.url.to_ascii_lowercase().contains(".m3u8"));

        let mime_type = if stream.is_torrent {
            if stream.format.eq_ignore_ascii_case("MP4") {
                "video/mp4".to_string()
            } else {
                "video/x-matroska".to_string()
            }
        } else if stream.is_dash {
            "application/dash+xml".to_string()
        } else if is_hls {
            "application/vnd.apple.mpegurl".to_string()
        } else if stream.format.eq_ignore_ascii_case("MKV") || stream.url.to_ascii_lowercase().contains(".mkv") {
            "video/x-matroska".to_string()
        } else {
            "video/mp4".to_string()
        };

        let target = RegisteredTarget {
            id: target_id.clone(),
            upstream_url: stream.url.clone(),
            allowed_host,
            referer: stream.referer.clone(),
            origin: stream.origin.clone(),
            user_agent: stream.user_agent.clone(),
            cookie: stream.cookie.clone(),
            mime_type,
            filename: stream.filename.clone(),
            is_dash: stream.is_dash,
            is_hls,
            is_torrent: stream.is_torrent,
            torrent_file_index: if stream.is_torrent {
                stream.resource_id.as_deref().and_then(|v| v.trim().parse::<usize>().ok())
            } else {
                None
            },
            media_key: Some(content.imdb_id.clone()),
            season: content.season,
            episode: content.episode,
            expires_at: now_unix_secs().saturating_add(self.config.stream_token_ttl_secs),
            known_size: stream.known_size, extra_headers: stream.extra_headers.clone(), };
        self.cache.register_target(target);

        let token = self
            .signer
            .sign(TokenKind::Play, &target_id, self.config.stream_token_ttl_secs);
        (target_id, format!("{}/play/{token}", base_url.trim_end_matches('/')))
    }

    fn register_and_sign_subtitle(&self, sub: &ResolvedSubtitle, base_url: &str) -> String {
        let target_id = stable_target_id("sub", &sub.url, sub.cookie.as_deref());
        let allowed_host = Url::parse(&sub.url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
            .unwrap_or_default();
        let mime_type = if sub.url.to_ascii_lowercase().contains(".vtt") {
            "text/vtt; charset=utf-8".to_string()
        } else {
            "application/x-subrip; charset=utf-8".to_string()
        };

        let target = RegisteredTarget {
            id: target_id.clone(),
            upstream_url: sub.url.clone(),
            allowed_host,
            referer: sub.referer.clone(),
            origin: sub.origin.clone(),
            user_agent: sub.user_agent.clone(),
            cookie: sub.cookie.clone(),
            mime_type,
            filename: None,
            is_dash: false,
            is_hls: false,
            is_torrent: false,
            torrent_file_index: None,
            media_key: None,
            season: None,
            episode: None,
            expires_at: now_unix_secs().saturating_add(self.config.stream_token_ttl_secs),
            known_size: None, extra_headers: Vec::new(), };
        self.cache.register_target(target);

        let token = self
            .signer
            .sign(TokenKind::Sub, &target_id, self.config.stream_token_ttl_secs);
        format!("{}/sub/{token}", base_url.trim_end_matches('/'))
    }
}

fn unpack_pair(
    label: &str,
    imdb_id: &str,
    res: Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)>,
) -> (Vec<ResolvedStream>, Vec<ResolvedSubtitle>, Option<anyhow::Error>) {
    match res {
        Ok((s, subs)) => {
            debug!("{label} resolved {} streams ({} subs) for {imdb_id}", s.len(), subs.len());
            (s, subs, None)
        }
        Err(e) => {
            debug!("{label} miss for {imdb_id}: {e}");
            (Vec::new(), Vec::new(), Some(e))
        }
    }
}

fn unpack_streams(
    label: &str,
    imdb_id: &str,
    res: Result<Vec<ResolvedStream>>,
) -> (Vec<ResolvedStream>, Option<anyhow::Error>) {
    match res {
        Ok(s) => {
            debug!("{label} resolved {} streams for {imdb_id}", s.len());
            (s, None)
        }
        Err(e) => {
            debug!("{label} miss for {imdb_id}: {e}");
            (Vec::new(), Some(e))
        }
    }
}

fn is_catalog_miss(err: &anyhow::Error) -> bool {
    let lower = format!("{err:#}").to_ascii_lowercase();
    lower.contains("no moviebox candidate")
        || lower.contains("no 4khdhub match")
        || lower.contains("no dramachi match")
        || lower.contains("no aniwatch candidate")
        || lower.contains("no consumet zoro match")
        || lower.contains("catalog miss")
        || lower.contains("not found")
        || lower.contains("no items")
        || lower.contains("vconfig not found")
        || lower.contains("iframe not found")
        || lower.contains("missing catalog")
}

/// Zero-Egress Direct Link Safety Filter:
/// Returns `true` only for open CDN HLS/MP4/MKV URLs that do not require `Referer`, `Origin`,
/// or `Cookie` headers (and are not DASH `.mpd` manifests), so Stremio's native player can fetch
/// them directly without proxying video bandwidth through our server.
pub fn is_direct_link_safe(stream: &ResolvedStream, allow_insecure_test_upstream: bool) -> bool {
    if stream.is_dash || stream.is_torrent {
        return false;
    }
    let has_referer = stream
        .referer
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let has_origin = stream
        .origin
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let has_cookie = stream
        .cookie
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if has_referer || has_origin || has_cookie {
        return false;
    }
    let scheme_ok = if allow_insecure_test_upstream {
        Url::parse(&stream.url)
            .map(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or(false)
    } else {
        crate::providers::fourkhdhub::validate_playback_url(&stream.url)
    };
    if !scheme_ok {
        return false;
    }
    let fmt = stream.format.to_ascii_uppercase();
    let lower_url = stream.url.to_ascii_lowercase();
    stream.is_hls
        || matches!(fmt.as_str(), "HLS" | "M3U8" | "MP4" | "MKV")
        || lower_url.contains(".m3u8")
        || lower_url.contains(".mp4")
        || lower_url.contains(".mkv")
}

pub fn stable_target_id(prefix: &str, url: &str, cookie: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update(b":");
    hasher.update(url.as_bytes());
    if let Some(c) = cookie {
        hasher.update(b":");
        hasher.update(c.as_bytes());
    }
    let hex_digest = hex::encode(hasher.finalize());
    format!("{prefix}_{}", &hex_digest[..24])
}

pub fn origin_from_url(raw: &str) -> Option<String> {
    let u = Url::parse(raw).ok()?;
    let scheme = u.scheme();
    let host = u.host_str()?;
    match u.port() {
        Some(p) => Some(format!("{scheme}://{host}:{p}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

pub fn extract_media_urls(text: &str) -> (Vec<String>, Vec<String>) {
    static HLS_RE: OnceLock<Regex> = OnceLock::new();
    static MP4_RE: OnceLock<Regex> = OnceLock::new();
    let hls_re = HLS_RE.get_or_init(|| {
        Regex::new(r#"(?i)https?:\\?/\\?/[^\s"'<>\\)]+\.m3u8(?:[^\s"'<>\\)]*)?"#).unwrap()
    });
    let mp4_re = MP4_RE.get_or_init(|| {
        Regex::new(r#"(?i)https?:\\?/\\?/[^\s"'<>\\)]+\.mp4(?:[^\s"'<>\\)]*)?"#).unwrap()
    });

    let mut m3u8s = Vec::new();
    let mut mp4s = Vec::new();
    let mut seen = HashSet::new();

    for m in hls_re.find_iter(text) {
        let clean = m.as_str().replace(r"\/", "/").replace("&amp;", "&").trim().to_string();
        if seen.insert(clean.clone()) {
            m3u8s.push(clean);
        }
    }
    for m in mp4_re.find_iter(text) {
        let clean = m.as_str().replace(r"\/", "/").replace("&amp;", "&").trim().to_string();
        if seen.insert(clean.clone()) {
            mp4s.push(clean);
        }
    }
    (m3u8s, mp4s)
}

/// Parse `#EXT-X-MEDIA:TYPE=AUDIO` attributes from an HLS master playlist into `(language, name)` pairs.
pub fn parse_hls_audio_tracks(master_m3u8: &str) -> Vec<(String, String)> {
    static ATTR_RE: OnceLock<Regex> = OnceLock::new();
    let re = ATTR_RE.get_or_init(|| Regex::new(r#"([A-Z0-9-]+)=("[^"]*"|[^,]*)"#).unwrap());
    let mut tracks = Vec::new();
    for line in master_m3u8.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("#EXT-X-MEDIA:") || !trimmed.to_ascii_uppercase().contains("TYPE=AUDIO") {
            continue;
        }
        let mut lang = String::new();
        let mut name = String::new();
        for caps in re.captures_iter(trimmed) {
            let k = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_ascii_uppercase();
            let v = caps.get(2).map(|m| m.as_str().trim_matches('"')).unwrap_or("");
            match k.as_str() {
                "LANGUAGE" => lang = v.to_ascii_lowercase(),
                "NAME" => name = v.to_string(),
                _ => {}
            }
        }
        tracks.push((lang, name));
    }
    tracks
}
