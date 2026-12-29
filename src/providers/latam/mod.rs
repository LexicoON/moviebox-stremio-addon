//! Spanish-LATAM sources (scrapers for pelis/series/anime sites + shared embed resolvers).
//!
//! Layout:
//! - `http`: small scraping helpers (browser-like GET, HTML unescape, regex helpers, packer unpack, base64/62).
//! - `embeds`: host resolvers (embed URL -> direct HLS/MP4 link). Ported from latinuvio-V2 `cdn_resolvers.js`
//!   and genrry `extractors/hosts.py`.
//! - `sites`: one module per site scraper. Each exposes
//!   `pub async fn fetch(ctx: &LatamCtx, meta: &LatamMeta, season: Option<u32>, episode: Option<u32>) -> Vec<ResolvedStream>`.
//!
//! Sites are executed concurrently inside `LatamClient::fetch_streams` with a hard internal deadline so the
//! provider never blocks the 7s global deadline (see `query_all_providers` in `providers/mod.rs`).

pub mod embeds;
pub mod http;
pub mod sites;

use crate::cache::{CachedImdbMeta, ResolvedStream};
use crate::providers::cinemeta::StremioContentId;
use std::time::Duration;

/// Metadata needed by site scrapers (derived from Cinemeta + TMDB enrichment).
#[derive(Debug, Clone)]
pub struct LatamMeta {
    pub title: String,
    /// Alternate titles to try in searches (original title, etc.).
    pub alt_titles: Vec<String>,
    pub year: Option<u16>,
    pub media_type: String,
    pub imdb_id: String,
    pub tmdb_id: Option<u64>,
}

impl LatamMeta {
    pub fn from_cache(meta: &CachedImdbMeta, content: &StremioContentId) -> Self {
        let media_type = if content.media_type.eq_ignore_ascii_case("series") || content.season.is_some() {
            "series".to_string()
        } else {
            "movie".to_string()
        };
        LatamMeta {
            title: meta.title.clone(),
            alt_titles: Vec::new(),
            year: meta.year,
            media_type,
            imdb_id: content.imdb_id.clone(),
            tmdb_id: meta.tmdb_id,
        }
    }

    pub fn is_series(&self) -> bool {
        self.media_type.eq_ignore_ascii_case("series")
    }
}

/// Shared context handed to each site scraper and to embed resolvers.
pub struct LatamCtx {
    pub client: reqwest::Client,
    pub allow_insecure: bool,
}

impl LatamCtx {
    pub fn new(client: reqwest::Client, allow_insecure: bool) -> Self {
        LatamCtx { client, allow_insecure }
    }
}

pub struct LatamClient {
    pub ctx: LatamCtx,
    enabled: bool,
    torrents_enabled: bool,
}

impl LatamClient {
    pub fn new(client: reqwest::Client, allow_insecure: bool) -> Self {
        let enabled = std::env::var("LATAM_DISABLED")
            .map(|v| v != "1")
            .unwrap_or(true);
        LatamClient {
            ctx: LatamCtx::new(client, allow_insecure),
            enabled,
            torrents_enabled: true,
        }
    }

    /// Enables/disables torrent-only sites (HackTorrent) based on `TORRENT_ENABLED`.
    pub fn with_torrents(mut self, enabled: bool) -> Self {
        self.torrents_enabled = enabled;
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Runs every site scraper concurrently (bounded by an internal deadline) and returns all
    /// resolved streams. Errors from individual sites are swallowed (each site fails closed).
    pub async fn fetch_streams(&self, meta: &CachedImdbMeta, content: &StremioContentId) -> Vec<ResolvedStream> {
        if !self.enabled {
            return Vec::new();
        }
        const INTERNAL_DEADLINE: Duration = Duration::from_millis(3400);
        let mut lmeta = LatamMeta::from_cache(meta, content);
        let season = content.season;
        let episode = content.episode;
        let client = self.ctx.client.clone();
        let allow_insecure = self.ctx.allow_insecure;

        // Cinemeta returns English titles; LATAM sites index Spanish titles. Look up the Spanish
        // title (and TMDB id) through Cuevana's search in a bounded 1.8s budget, then search sites
        // with Spanish first and the original title as fallback.
        if !lmeta.title.trim().is_empty() {
            let title_q = lmeta.title.clone();
            let lookup = tokio::time::timeout(
                Duration::from_millis(900),
                sites::cuevana::lookup_spanish_title(&client, &title_q),
            )
            .await;
            if let Ok(Some((es_name, tmdb))) = lookup {
                if !es_name.trim().is_empty() && !es_name.eq_ignore_ascii_case(&lmeta.title) {
                    let original = lmeta.title.clone();
                    lmeta.title = es_name;
                    lmeta.alt_titles.push(original);
                }
                if lmeta.tmdb_id.is_none() {
                    lmeta.tmdb_id = tmdb;
                }
            }
        }

        let streams = sites::run_all_with_torrents(
            &client,
            allow_insecure,
            &lmeta,
            season,
            episode,
            INTERNAL_DEADLINE,
            self.torrents_enabled,
        )
        .await;

        // Dedup by final URL.
        let mut seen = std::collections::HashSet::new();
        streams
            .into_iter()
            .filter(|s| seen.insert(s.url.clone()))
            .collect()
    }
}

/// Builds a `ResolvedStream` from a resolved direct link. Shared by all site scrapers.
pub fn resolved_from_direct(
    provider: &str,
    direct: embeds::DirectLink,
    label: &str,
    height: Option<u32>,
    cdn_rank: i32,
) -> ResolvedStream {
    let lower = direct.url.to_ascii_lowercase();
    let is_hls = direct.is_hls || lower.contains(".m3u8");
    let is_mkv = lower.contains(".mkv");
    // Some resolvers hand Origin/Accept-Language inside extra_headers; keep them all, and lift
    // `Origin` into the dedicated field so the proxy treats it like the other providers do.
    let origin = direct
        .extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
        .map(|(_, v)| v.clone());
    let extra_headers = direct
        .extra_headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("origin"))
        .cloned()
        .collect();
    ResolvedStream {
        provider: provider.to_string(),
        url: direct.url,
        format: if is_hls {
            "HLS".to_string()
        } else if is_mkv {
            "MKV".to_string()
        } else {
            "MP4".to_string()
        },
        codec: "H.264".to_string(),
        audio_codec: "AAC".to_string(),
        audio_language: label.to_string(),
        is_hindi: false,
        is_dual_audio: false,
        height: height.unwrap_or(720),
        file_size: None,
        filename: None,
        referer: direct.referer,
        origin,
        user_agent: direct.user_agent,
        cookie: direct.cookie,
        resource_id: None,
        is_dash: false,
        is_hls,
        is_torrent: false,
        cdn_rank,
        known_size: None,
        extra_headers,
        visual_tags: Vec::new(),
    }
}
