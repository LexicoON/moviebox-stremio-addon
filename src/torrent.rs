//! Embedded torrent streaming on top of `librqbit` (rqbit).
//!
//! The rqbit session is created lazily on the first torrent `/play/<token>` request so idle RAM
//! stays ~0 and non-torrent flows are unaffected. Torrent payloads live under
//! `<SQLITE_PATH dir>/torrents` (overridable with `TORRENT_DATA_DIR`).
//!
//! Flow for `GET /play/<token>` where the target is a magnet:
//! 1. Parse the magnet (`btih` v1 hex/base32 or `btmh` v2) and dedupe by info-hash.
//! 2. Add the torrent (rqbit returns the existing handle when already managed).
//! 3. Wait for metadata with a bounded timeout (`METADATA_TIMEOUT`), pick the requested file
//!    index or the largest video file, and restrict download to that file.
//! 4. Serve the file ourselves with `Api::api_stream` so Range requests get proper 206 replies
//!    (ExoPlayer requires it) without opening rqbit's standalone HTTP port.
//! 5. A cleanup task runs every 10 minutes and deletes torrents (and their files) that have been
//!    idle longer than `TORRENT_MAX_AGE_HOURS` or that push the cache over `TORRENT_CACHE_GB`.

use crate::cache::RegisteredTarget;
use crate::config::AppConfig;
use crate::proxy::parse_http_range;
use crate::security::now_unix_secs;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use dashmap::DashMap;
use futures_util::StreamExt;
use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, Api, ConnectionOptions, DhtSessionConfig, ListenerMode, ListenerOptions,
    ManagedTorrent, Session, SessionOptions,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};
use tokio::sync::OnceCell;
use tokio_util::io::ReaderStream;
use tracing::{debug, info, warn};

/// How long we wait for magnet metadata (peers + trackers) before answering 504.
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(10);
/// Interval of the background cleanup task.
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(300);

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "ts", "webm", "mov", "m4v"];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MagnetLink {
    /// BTv1 info-hash as lowercase 40-char hex (from `xt=urn:btih:`).
    pub info_hash_v1: Option<String>,
    /// BTv2 info-hash as lowercase 64-char hex (from `xt=urn:btmh:1220...`).
    pub info_hash_v2: Option<String>,
    /// Display name from `dn=` / `n=`.
    pub display_name: Option<String>,
    /// Tracker URLs from `tr=`.
    pub trackers: Vec<String>,
}

impl MagnetLink {
    /// Parses a `magnet:?...` URI. Returns `None` for anything that is not a magnet link.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !lower.starts_with("magnet:?") {
            return None;
        }
        let query = &trimmed["magnet:?".len()..];
        let mut out = MagnetLink::default();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let key = key.to_ascii_lowercase();
            let value = value.trim().to_string();
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "xt" => {
                    let lv = value.to_ascii_lowercase();
                    if let Some(hash) = lv.strip_prefix("urn:btih:") {
                        if out.info_hash_v1.is_none() {
                            out.info_hash_v1 = normalize_btih(hash);
                        }
                    } else if let Some(rest) = lv.strip_prefix("urn:btmh:") {
                        if out.info_hash_v2.is_none() {
                            out.info_hash_v2 = normalize_btmh(rest);
                        }
                    }
                }
                "dn" | "n" => {
                    if out.display_name.is_none() {
                        out.display_name = Some(value);
                    }
                }
                "tr" => {
                    if !out.trackers.contains(&value) {
                        out.trackers.push(value);
                    }
                }
                _ => {}
            }
        }
        if out.info_hash_v1.is_none() && out.info_hash_v2.is_none() {
            return None;
        }
        Some(out)
    }

    /// Key used to dedupe torrents in the session map (v1 preferred, v2 fallback).
    pub fn dedupe_key(&self) -> Option<String> {
        self.info_hash_v1
            .clone()
            .or_else(|| self.info_hash_v2.clone())
    }
}

pub fn is_magnet_url(raw: &str) -> bool {
    raw.trim().to_ascii_lowercase().starts_with("magnet:?")
}

/// Canonical magnet URL that librqbit accepts: re-encodes `xt=urn:btih:` as a 40-char hex hash
/// (librqbit's Magnet::parse rejects base32 btih, common on HackTorrent), keeps `dn`/`tr` and
/// percent-encodes values so `Url::parse` never chokes on spaces.
pub fn engine_magnet_url(raw: &str) -> Option<String> {
    let parsed = MagnetLink::parse(raw)?;
    let mut params: Vec<String> = Vec::new();
    if let Some(v1) = &parsed.info_hash_v1 {
        params.push(format!("xt=urn:btih:{v1}"));
    }
    if let Some(v2) = &parsed.info_hash_v2 {
        params.push(format!("xt=urn:btmh:1220{v2}"));
    }
    if let Some(dn) = &parsed.display_name {
        let enc: String = url::form_urlencoded::byte_serialize(dn.as_bytes()).collect();
        params.push(format!("dn={enc}"));
    }
    for tr in &parsed.trackers {
        let enc: String = url::form_urlencoded::byte_serialize(tr.as_bytes()).collect();
        params.push(format!("tr={enc}"));
    }
    // Site magnets often carry a single dead tracker; add the public ones so peers are found fast.
    for tr in crate::providers::torrentio::TRACKERS {
        if !parsed.trackers.iter().any(|t| t == tr) {
            let enc: String = url::form_urlencoded::byte_serialize(tr.as_bytes()).collect();
            params.push(format!("tr={enc}"));
        }
    }
    if params.is_empty() {
        return None;
    }
    Some(format!("magnet:?{}", params.join("&")))
}

fn normalize_btih(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(s.to_ascii_lowercase());
    }
    if s.len() == 32 {
        let bytes = base32_decode(s)?;
        if bytes.len() == 20 {
            return Some(hex::encode(bytes));
        }
    }
    None
}

/// BTv2 multihash as advertised by magnets: `1220` (sha2-256, 32 bytes) + 64 hex chars.
fn normalize_btmh(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() == 68 && s.starts_with("1220") && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(s[4..].to_ascii_lowercase());
    }
    None
}

/// Minimal RFC 4648 base32 decoder (case-insensitive, ignores padding) for 32-char btih hashes.
fn base32_decode(raw: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut buffer: u64 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::with_capacity(raw.len() * 5 / 8);
    for c in raw.bytes() {
        if c == b'=' || c == b'-' {
            continue;
        }
        let up = c.to_ascii_uppercase();
        let val = ALPHABET.iter().position(|&a| a == up)? as u64;
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: usize,
    pub name: String,
    pub len: u64,
}

impl TorrentFile {
    pub fn extension(&self) -> String {
        Path::new(&self.name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    pub fn is_video(&self) -> bool {
        VIDEO_EXTENSIONS.contains(&self.extension().as_str())
    }
}

/// Picks the file to stream: an explicit index when supplied and valid, otherwise the largest
/// video file (mp4/mkv/avi/ts/webm/mov/m4v), falling back to the largest file overall.
pub fn select_torrent_file(
    files: &[TorrentFile],
    preferred_index: Option<usize>,
) -> Option<&TorrentFile> {
    if let Some(idx) = preferred_index {
        if let Some(f) = files.iter().find(|f| f.index == idx && f.len > 0) {
            return Some(f);
        }
    }
    let largest = |pred: &dyn Fn(&TorrentFile) -> bool| -> Option<&TorrentFile> {
        files
            .iter()
            .filter(|f| f.len > 0 && pred(f))
            .max_by_key(|f| f.len)
    };
    largest(&|f| f.is_video()).or_else(|| largest(&|_| true))
}

pub fn guess_video_mime(filename: &str, fallback: &str) -> String {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" => "video/mp2t",
        _ => {
            if fallback.is_empty() {
                "application/octet-stream"
            } else {
                fallback
            }
        }
    }
    .to_string()
}

/// One torrent as seen by the cleanup routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupCandidate {
    pub key: String,
    pub size_bytes: u64,
    pub last_access: u64,
}

/// Pure eviction planner: first every torrent idle longer than `max_age_secs`, then (if the
/// remaining total still exceeds `max_cache_bytes`) the oldest-accessed torrents until it fits.
pub fn plan_cleanup(
    candidates: &[CleanupCandidate],
    now: u64,
    max_age_secs: u64,
    max_cache_bytes: u64,
) -> Vec<String> {
    let mut evict: Vec<String> = Vec::new();
    let mut retained: Vec<&CleanupCandidate> = Vec::new();
    for c in candidates {
        if now.saturating_sub(c.last_access) > max_age_secs {
            evict.push(c.key.clone());
        } else {
            retained.push(c);
        }
    }
    let mut total: u64 = retained.iter().map(|c| c.size_bytes).sum();
    retained.sort_by_key(|c| c.last_access);
    for c in retained {
        if total <= max_cache_bytes {
            break;
        }
        evict.push(c.key.clone());
        total = total.saturating_sub(c.size_bytes);
    }
    evict
}

fn torrent_footprint_bytes(handle: &ManagedTorrent) -> u64 {
    let only_files = handle.only_files();
    handle
        .with_metadata(|m| match only_files.as_deref() {
            Some(list) if !list.is_empty() => list
                .iter()
                .filter_map(|i| m.file_infos.get(*i).map(|f| f.len))
                .sum::<u64>(),
            _ => m.info.lengths().total_length(),
        })
        .unwrap_or(0)
}

fn collect_files(handle: &ManagedTorrent) -> anyhow::Result<Vec<TorrentFile>> {
    handle.with_metadata(|m| {
        m.file_infos
            .iter()
            .enumerate()
            .map(|(index, f)| TorrentFile {
                index,
                name: f.relative_filename.to_string_lossy().replace('\\', "/"),
                len: f.len,
            })
            .collect()
    })
}

fn torrent_error(status: StatusCode, msg: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(msg.to_string()))
        .unwrap()
}

/// Cached torrents per media item (movie id or episode id). When the user plays a DIFFERENT source
/// for the same item, the previous one is marked superseded and removed only after the new source
/// has actually been streaming for a grace period (never abruptly).
#[derive(Clone, Debug, Default)]
struct MediaEntry {
    current_hash: String,
    current_since: u64,
    file_index: usize,
    total_bytes: u64,
    superseded: Vec<String>,
}

/// Minutes-seconds after which a superseded duplicate is removed (new source must still be active).
const SUPERSEDE_GRACE_SECS: u64 = 600;
/// How many bytes ahead we pre-download around the position reported by Nuvio when pausing/seeking.
const PAUSE_PREFETCH_BYTES: u64 = 96 * 1024 * 1024;

pub struct TorrentManager {
    enabled: bool,
    data_dir: PathBuf,
    max_cache_bytes: u64,
    max_cache_gb: f64,
    max_age_secs: u64,
    last_access: DashMap<String, u64>,
    cleanup_runs: AtomicU64,
    cleanup_evicted: AtomicU64,
    /// Bytes the background warm-ahead pump keeps downloaded beyond the player's position.
    readahead_bytes: u64,
    /// Cancel flags for the warm-ahead task of each torrent file currently played.
    warm_tasks: DashMap<String, Arc<AtomicBool>>,
    /// SOCKS5 proxy URL for outgoing torrent traffic (peer connections, trackers, webseeds).
    proxy: Option<String>,
    /// Preflighted torrents kept managed (metadata resolved, zero files selected) keyed by info-hash
    /// with their insert timestamp, so clicking play reuses them and skips the metadata wait.
    kept_preflights: DashMap<String, u64>,
    /// Last time (unix) a client actually read bytes of each torrent stream (active playback guard).
    play_activity: Arc<DashMap<String, u64>>,
    /// Idle TTL (seconds) for torrents that are not being streamed.
    idle_cleanup_secs: u64,
    /// media key -> active torrent + superseded duplicates (smart de-duplication).
    media_cache: DashMap<String, MediaEntry>,
    /// Cancel flags for pause/seek prefetch tasks keyed by media key.
    prefetch_tasks: DashMap<String, Arc<AtomicBool>>,
    session: OnceCell<Arc<Session>>,
}

/// Media key identifying the content item for cache de-duplication: movie imdb id, or
/// `imdb:season:episode` for series episodes.
fn content_key_for(target: &RegisteredTarget) -> Option<String> {
    let base = target.media_key.as_deref()?.trim();
    if base.is_empty() {
        return None;
    }
    if base.contains(':') {
        return Some(base.to_string());
    }
    match (target.season, target.episode) {
        (Some(s), Some(e)) => Some(format!("{base}:{s}:{e}")),
        _ => Some(base.to_string()),
    }
}

impl TorrentManager {
    pub fn new(config: &AppConfig) -> Self {
        let max_cache_bytes = (config.torrent_cache_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        Self {
            enabled: config.torrent_enabled,
            data_dir: config.torrent_data_dir.clone(),
            max_cache_bytes,
            max_cache_gb: config.torrent_cache_gb,
            max_age_secs: config.torrent_max_age_hours.saturating_mul(3600),
            last_access: DashMap::new(),
            cleanup_runs: AtomicU64::new(0),
            cleanup_evicted: AtomicU64::new(0),
            readahead_bytes: config.torrent_readahead_mb.saturating_mul(1024 * 1024),
            warm_tasks: DashMap::new(),
            proxy: config.torrent_proxy.clone(),
            kept_preflights: DashMap::new(),
            play_activity: Arc::new(DashMap::new()),
            idle_cleanup_secs: config.torrent_idle_cleanup_mins.saturating_mul(60),
            media_cache: DashMap::new(),
            prefetch_tasks: DashMap::new(),
            session: OnceCell::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Fast swarm reachability probe used by the "smart provider" filter: adds the magnet with
    /// **zero files selected** (metadata only, nothing is downloaded), waits for metadata up to
    /// `timeout` and removes the torrent again. `true` means real peers answered.
    pub async fn preflight_magnet(&self, raw_magnet: &str, timeout: Duration, keep: bool) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(magnet) = MagnetLink::parse(raw_magnet) else {
            return false;
        };
        let Some(key) = magnet.dedupe_key() else {
            return false;
        };
        let Some(url) = engine_magnet_url(raw_magnet) else {
            return false;
        };
        let session = match self.ensure_session().await {
            Ok(s) => s,
            Err(_) => return false,
        };
        let opts = AddTorrentOptions {
            only_files: Some(Vec::new()),
            output_folder: Some(self.data_dir.join("preflight").to_string_lossy().to_string()),
            ..Default::default()
        };
        let resp = match tokio::time::timeout(
            timeout,
            session.add_torrent(AddTorrent::from_url(url), Some(opts)),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                debug!("preflight add failed for {key}: {e}");
                return false;
            }
            Err(_) => {
                debug!("preflight timeout ({:?}) waiting metadata for {key}", timeout);
                return false;
            }
        };
        match resp {
            librqbit::AddTorrentResponse::AlreadyManaged(_, _) => true,
            librqbit::AddTorrentResponse::ListOnly(_) => true,
            librqbit::AddTorrentResponse::Added(_, handle) => {
                let id = handle.id();
                // Metadata is already resolved when add_torrent returns; wait briefly for init.
                let _ = tokio::time::timeout(
                    Duration::from_millis(800),
                    handle.wait_until_initialized(),
                )
                .await;
                if keep {
                    // Keep it managed (zero files selected => nothing downloaded) so when the user
                    // clicks play the handler reuses this torrent and skips the metadata wait.
                    self.kept_preflights.insert(key.clone(), now_unix_secs());
                    self.evict_extra_kept(&session, 24).await;
                } else {
                    let _ = session.delete(TorrentIdOrHash::Id(id), true).await;
                }
                true
            }
        }
    }

    async fn drop_kept_torrent(session: &Arc<Session>, key: &str) {
        if let Ok(hash) = librqbit::dht::Id20::from_str(key) {
            let _ = session.delete(TorrentIdOrHash::Hash(hash), true).await;
        }
    }

    async fn evict_extra_kept(&self, session: &Arc<Session>, max_kept: usize) {
        if self.kept_preflights.len() <= max_kept {
            return;
        }
        let mut entries: Vec<(String, u64)> = self
            .kept_preflights
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        entries.sort_by_key(|(_, ts)| *ts);
        let excess = self.kept_preflights.len() - max_kept;
        for (key, _) in entries.into_iter().take(excess) {
            self.kept_preflights.remove(&key);
            Self::drop_kept_torrent(session, &key).await;
        }
    }

    async fn expire_kept_preflights(&self, session: &Arc<Session>) {
        const KEPT_TTL_SECS: u64 = 1800;
        let now = now_unix_secs();
        let expired: Vec<String> = self
            .kept_preflights
            .iter()
            .filter(|e| now.saturating_sub(*e.value()) > KEPT_TTL_SECS)
            .map(|e| e.key().clone())
            .collect();
        for key in expired {
            self.kept_preflights.remove(&key);
            Self::drop_kept_torrent(session, &key).await;
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn touch(&self, key: &str) {
        self.last_access.insert(key.to_string(), now_unix_secs());
    }

    /// Starts the lazy rqbit session (first call only).
    pub async fn ensure_session(&self) -> anyhow::Result<Arc<Session>> {
        if !self.enabled {
            anyhow::bail!("torrent streaming disabled (TORRENT_ENABLED=false)");
        }
        let session = self
            .session
            .get_or_try_init(|| async {
                tokio::fs::create_dir_all(&self.data_dir).await?;
                let mut opts = SessionOptions::default();
                // No on-disk DHT/session persistence: cleanup must stay fully under our control.
                opts.dht = Some(DhtSessionConfig {
                    persistence: None,
                    ..Default::default()
                });
                opts.persistence = None;
                opts.fastresume = false;
                opts.ipv4_only = true;
                opts.listen = Some(ListenerOptions {
                    mode: ListenerMode::TcpAndUtp,
                    listen_addr: std::net::SocketAddr::from(([0u8, 0, 0, 0], 0)),
                    enable_upnp_port_forwarding: true,
                    ..Default::default()
                });
                if let Some(proxy) = &self.proxy {
                    // Route every outgoing torrent connection through the SOCKS5 proxy so peers never
                    // see the phone's real IP (librqbit supports socks5://[user:pass@]host:port).
                    opts.connect = Some(ConnectionOptions {
                        proxy_url: Some(proxy.clone()),
                        ..Default::default()
                    });
                    info!("Torrent traffic routed through SOCKS5 proxy: {}", proxy.split('@').last().unwrap_or(proxy));
                    opts.listen = None; // inbound peers are useless behind a proxy
                }
                opts.concurrent_init_limit = Some(4);
                opts.peer_limit = Some(64);
                let session = Session::new_with_opts(self.data_dir.clone(), opts)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to start torrent session: {e}"))?;
                info!(
                    "Embedded torrent session started (dir={}, cache_cap={:.1}GB, max_age={}h)",
                    self.data_dir.display(),
                    self.max_cache_gb,
                    self.max_age_secs / 3600
                );
                Ok::<_, anyhow::Error>(session)
            })
            .await?;
        Ok(Arc::clone(session))
    }

    /// Handles `/play/<token>` for a registered torrent target (magnet in `upstream_url`).
    /// Registers that `hash` is now streaming `media_key`; any previously used torrent for the
    /// same item becomes a "superseded" candidate for deferred removal (see cleanup_now).
    fn note_play(&self, hash: &str, media_key: Option<&str>, file_index: usize, total: u64) {
        let Some(mk) = media_key else { return };
        let now = now_unix_secs();
        let mut e = self.media_cache.entry(mk.to_string()).or_default();
        e.file_index = file_index;
        e.total_bytes = total;
        if e.current_hash.is_empty() {
            e.current_hash = hash.to_string();
            e.current_since = now;
            return;
        }
        if e.current_hash != hash {
            let old = std::mem::take(&mut e.current_hash);
            if !old.is_empty() {
                e.superseded.retain(|h| h != &old && h.as_str() != hash);
                e.superseded.push(old);
            }
            e.superseded.retain(|h| h.as_str() != hash);
            e.current_hash = hash.to_string();
            e.current_since = now;
        } else {
            e.superseded.retain(|h| h != hash);
        }
    }

    /// Pre-downloads a window around the playback position reported by Nuvio player events
    /// (pause / seek) so resuming or small jumps starts instantly. Fire-and-forget.
    pub fn prefetch_at(self: &Arc<Self>, media_key: &str, pos_ms: u64, dur_ms: u64) {
        if !self.enabled || pos_ms == 0 || dur_ms == 0 {
            return;
        }
        let Some(session) = self.session.get().cloned() else { return };
        let Some(entry) = self.media_cache.get(media_key).map(|e| (*e).clone()) else { return };
        if entry.current_hash.is_empty() || entry.total_bytes == 0 {
            return;
        }
        let Ok(hash) = librqbit::dht::Id20::from_str(&entry.current_hash) else { return };
        let Some(handle) = session.get(TorrentIdOrHash::Hash(hash)) else { return };
        let offset = ((entry.total_bytes as u128 * pos_ms as u128) / dur_ms as u128) as u64;
        let total = entry.total_bytes;
        let file_id = entry.file_index;
        let tid = handle.id();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.prefetch_tasks.insert(media_key.to_string(), Arc::clone(&cancel)) {
            prev.store(true, Ordering::Relaxed);
        }
        let api = Api::new(Arc::clone(&session), None);
        tokio::spawn(prefetch_loop(api, tid, file_id, total, offset, cancel));
    }

    pub async fn handle_play(
        &self,
        method: Method,
        target: &RegisteredTarget,
        headers: &HeaderMap,
    ) -> Response {
        if !self.enabled {
            return torrent_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Torrent streaming is disabled (TORRENT_ENABLED=false)",
            );
        }
        let Some(magnet) = MagnetLink::parse(&target.upstream_url) else {
            return torrent_error(StatusCode::BAD_REQUEST, "Invalid magnet link");
        };
        let Some(key) = magnet.info_hash_v1.clone() else {
            return torrent_error(
                StatusCode::BAD_REQUEST,
                "Magnet link has no BTv1 info-hash (required by the torrent engine)",
            );
        };
        let session = match self.ensure_session().await {
            Ok(s) => s,
            Err(e) => {
                warn!("Torrent session unavailable for {key}: {e}");
                return torrent_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Torrent engine unavailable",
                );
            }
        };

        // Dedupe by info-hash before calling add_torrent: for an already-managed magnet rqbit
        // would otherwise re-run its magnet resolution network round-trip on every Range request.
        let existing = librqbit::dht::Id20::from_str(&key)
            .ok()
            .and_then(|hash| session.get(TorrentIdOrHash::Hash(hash)));
        let handle = match existing {
            Some(h) => h,
            None => {
                let add_opts = AddTorrentOptions {
                    overwrite: true,
                    ..Default::default()
                };
                let engine_url = engine_magnet_url(&target.upstream_url)
                    .unwrap_or_else(|| target.upstream_url.clone());
                let add_fut = session.add_torrent(
                    AddTorrent::from_url(engine_url),
                    Some(add_opts),
                );
                match tokio::time::timeout(METADATA_TIMEOUT, add_fut).await {
                    Err(_) => {
                        return torrent_error(
                            StatusCode::GATEWAY_TIMEOUT,
                            "Torrent metadata timeout: no peers responded within 10s",
                        );
                    }
                    Ok(Err(e)) => {
                        warn!("Torrent add failed for {key}: {e}");
                        return torrent_error(StatusCode::BAD_GATEWAY, "Torrent add failed");
                    }
                    Ok(Ok(resp)) => match resp.into_handle() {
                        Some(h) => h,
                        None => {
                            return torrent_error(StatusCode::BAD_GATEWAY, "Torrent was not added")
                        }
                    },
                }
            }
        };
        self.touch(&key);
        self.kept_preflights.remove(&key);
        self.play_activity.insert(key.clone(), now_unix_secs());

        match tokio::time::timeout(METADATA_TIMEOUT, handle.wait_until_initialized()).await {
            Err(_) => {
                return torrent_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Torrent metadata timeout: no peers responded within 10s",
                );
            }
            Ok(Err(e)) => {
                warn!("Torrent initialisation failed for {key}: {e}");
                return torrent_error(StatusCode::BAD_GATEWAY, "Torrent initialisation failed");
            }
            Ok(Ok(())) => {}
        }

        let files = match collect_files(&handle) {
            Ok(f) if !f.is_empty() => f,
            Ok(_) => return torrent_error(StatusCode::BAD_GATEWAY, "Torrent has no files"),
            Err(e) => {
                return torrent_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    &format!("Torrent metadata not available: {e}"),
                );
            }
        };
        let Some(selected) = select_torrent_file(&files, target.torrent_file_index).cloned() else {
            return torrent_error(StatusCode::BAD_GATEWAY, "No playable file in torrent");
        };
        let total = selected.len;
        if total == 0 {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, "bytes */0")
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::empty())
                .unwrap();
        }

        // Only fetch the selected file (saves bandwidth/disk on multi-file torrents).
        let needs_update = handle
            .only_files()
            .map(|v| v != vec![selected.index])
            .unwrap_or(true);
        if needs_update {
            if let Err(e) = session
                .update_only_files(&handle, &HashSet::from([selected.index]))
                .await
            {
                debug!(
                    "update_only_files({}) skipped for {key}: {e}",
                    selected.index
                );
            }
        }

        let (status, start, end) = match parse_http_range(
            headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
            total,
        ) {
            Ok(Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e),
            Ok(None) => (StatusCode::OK, 0, total - 1),
            Err(()) => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(Body::empty())
                    .unwrap();
            }
        };
        let content_len = end - start + 1;
        let mime = guess_video_mime(&selected.name, &target.mime_type);
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, content_len.to_string())
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                "Content-Length, Content-Range, Accept-Ranges",
            )
            .header(header::CACHE_CONTROL, "no-store");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            );
        }
        if method == Method::HEAD {
            return builder.body(Body::empty()).unwrap();
        }

        let api = Api::new(Arc::clone(&session), None);
        let mut stream = match api
            .api_stream(TorrentIdOrHash::Id(handle.id()), selected.index)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Torrent stream open failed for {key} file {}: {e}",
                    selected.index
                );
                return torrent_error(StatusCode::BAD_GATEWAY, "Torrent stream error");
            }
        };
        if let Err(e) = stream.seek(std::io::SeekFrom::Start(start)).await {
            warn!("Torrent stream seek failed for {key}: {e}");
            return torrent_error(StatusCode::BAD_GATEWAY, "Torrent stream seek error");
        }
        self.touch(&key);
        debug!(
            "Torrent stream {key} file={} ({}) range={start}-{end}/{total}",
            selected.index, selected.name
        );
        let mut limited = stream.take(content_len);
        // Stall guard: without peers librqbit waits forever for the first piece; fail fast with
        // 504 instead of leaving the player spinning on an empty 206 response.
        const FIRST_CHUNK_TIMEOUT: Duration = Duration::from_secs(24);
        let mut first = vec![0u8; 64 * 1024];
        let first_n = match tokio::time::timeout(FIRST_CHUNK_TIMEOUT, limited.read(&mut first)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                warn!("Torrent stream first read failed for {key}: {e}");
                return torrent_error(StatusCode::BAD_GATEWAY, "Torrent stream read error");
            }
            Err(_) => {
                warn!("Torrent stream stalled (no peers/data in 24s) for {key}");
                return torrent_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Torrent has no available peers right now",
                );
            }
        };
        // Smart duplicate handling: remember this torrent as the current source for the media
        // item; a previously played source becomes superseded (removed later by cleanup, never
        // abruptly while the new one is still buffering).
        if let Some(ck) = content_key_for(target) {
            self.note_play(&key, Some(&ck), selected.index, total);
        }
        // Read-ahead pump: keeps `TORRENT_READAHEAD_MB` downloaded ahead of the byte offset the
        // HTTP response has delivered (even while the player pauses/buffers), so playback does
        // not sit right at the download edge on high-bitrate files.
        let player_pos = Arc::new(AtomicU64::new(start + first_n as u64));
        let warm_key = format!("{key}:{}", selected.index);
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.warm_tasks.insert(warm_key, Arc::clone(&cancel)) {
            prev.store(true, Ordering::Relaxed);
        }
        if self.readahead_bytes > 0 {
            let warm_api = Api::new(Arc::clone(&session), None);
            tokio::spawn(warm_ahead_loop(
                warm_api,
                handle.id(),
                selected.index,
                total,
                start + first_n as u64,
                self.readahead_bytes,
                Arc::clone(&player_pos),
                cancel,
            ));
        }
        let tracked = TrackingReader {
            inner: limited,
            pos: Arc::clone(&player_pos),
            key: key.clone(),
            activity: Arc::clone(&self.play_activity),
        };
        let tail = ReaderStream::with_capacity(tracked, 64 * 1024);
        let body = Body::from_stream(
            futures_util::stream::iter(std::iter::once(Ok::<bytes::Bytes, std::io::Error>(
                bytes::Bytes::copy_from_slice(&first[..first_n]),
            )))
            .chain(tail),
        );
        builder.body(body).unwrap()
    }

    /// Deletes idle and over-quota torrents (with their files). Returns how many were removed.
    pub async fn cleanup_now(&self) -> usize {
        let Some(session) = self.session.get() else {
            return 0;
        };
        self.expire_kept_preflights(&session).await;
        let now = now_unix_secs();
        // Forget activity marks older than an hour so the map stays tiny.
        self.play_activity.retain(|_, ts| now.saturating_sub(*ts) < 3600);
        let entries: Vec<CleanupCandidate> = session.with_torrents(|iter| {
            iter.map(|(_id, handle)| {
                let key = handle.info_hash().as_string().to_ascii_lowercase();
                let streaming = self
                    .play_activity
                    .get(&key)
                    .map(|ts| now.saturating_sub(*ts) < 900)
                    .unwrap_or(false);
                let last_access = if streaming {
                    // Being watched right now: never age-evict it while bytes are flowing.
                    now
                } else {
                    self.last_access.get(&key).map(|v| *v).unwrap_or_else(|| {
                        self.last_access.insert(key.clone(), now);
                        now
                    })
                };
                CleanupCandidate {
                    key,
                    size_bytes: torrent_footprint_bytes(handle),
                    last_access,
                }
            })
            .collect()
        });
        let total_before: u64 = entries.iter().map(|c| c.size_bytes).sum();
        let effective_age = self.max_age_secs.min(self.idle_cleanup_secs);
        let evict = plan_cleanup(&entries, now, effective_age, self.max_cache_bytes);
        let mut removed = 0usize;
        for key in evict {
            let Ok(hash) = librqbit::dht::Id20::from_str(&key) else {
                continue;
            };
            match session.delete(TorrentIdOrHash::Hash(hash), true).await {
                Ok(()) => {
                    removed += 1;
                    let size = entries
                        .iter()
                        .find(|c| c.key == key)
                        .map(|c| c.size_bytes)
                        .unwrap_or(0);
                    self.last_access.remove(&key);
                    info!(
                        torrent = %key,
                        size_mb = size / (1024 * 1024),
                        "Torrent removed by cleanup (files deleted)"
                    );
                }
                Err(e) => warn!(torrent = %key, "Torrent cleanup delete failed: {e}"),
            }
        }
        // Smart de-duplication: after the new source has been streaming for the grace period,
        // delete the superseded (previous) torrents of the same media item.
        let media_keys: Vec<String> = self.media_cache.iter().map(|e| e.key().clone()).collect();
        for mk in media_keys {
            let (current_hash, current_since, superseded) = match self.media_cache.get(&mk) {
                Some(e) => (e.current_hash.clone(), e.current_since, e.superseded.clone()),
                None => continue,
            };
            let hash_alive = |h: &str| -> bool {
                librqbit::dht::Id20::from_str(h)
                    .ok()
                    .and_then(|id| session.get(TorrentIdOrHash::Hash(id)))
                    .is_some()
            };
            let current_alive = !current_hash.is_empty() && hash_alive(&current_hash);
            if !current_alive {
                // Current source is gone (evicted/failed): promote the newest superseded one back.
                let mut live: Vec<String> = superseded.into_iter().filter(|h| hash_alive(h)).collect();
                if let Some(prev) = live.pop() {
                    if let Some(mut e) = self.media_cache.get_mut(&mk) {
                        e.current_hash = prev;
                        e.current_since = now;
                        e.superseded = live;
                    }
                } else {
                    self.media_cache.remove(&mk);
                }
                continue;
            }
            let current_active = self
                .play_activity
                .get(&current_hash)
                .map(|ts| now.saturating_sub(*ts) <= 900)
                .unwrap_or(false);
            let mut to_evict: Vec<String> = Vec::new();
            if current_active && now.saturating_sub(current_since) >= SUPERSEDE_GRACE_SECS {
                to_evict = superseded.into_iter().filter(|h| hash_alive(h)).collect();
                if !to_evict.is_empty() {
                    if let Some(mut e) = self.media_cache.get_mut(&mk) {
                        e.superseded.clear();
                    }
                }
            } else {
                let cur = current_hash.clone();
                let live: Vec<String> = superseded
                    .into_iter()
                    .filter(|h| hash_alive(h) && h != &cur)
                    .collect();
                if let Some(mut e) = self.media_cache.get_mut(&mk) {
                    if e.current_hash == cur {
                        e.superseded = live;
                    }
                }
            }
            for old in to_evict {
                if let Ok(hash) = librqbit::dht::Id20::from_str(&old) {
                    if session.delete(TorrentIdOrHash::Hash(hash), true).await.is_ok() {
                        removed += 1;
                        self.last_access.remove(&old);
                        self.play_activity.remove(&old);
                        info!(
                            torrent = %old,
                            media = %mk,
                            "Superseded torrent removed after the new source streamed successfully"
                        );
                    }
                }
            }
        }
        self.cleanup_runs.fetch_add(1, Ordering::Relaxed);
        self.cleanup_evicted
            .fetch_add(removed as u64, Ordering::Relaxed);
        if removed > 0 {
            info!(
                "Torrent cleanup removed {removed} torrent(s); before={}MB cap={}MB",
                total_before / (1024 * 1024),
                self.max_cache_bytes / (1024 * 1024)
            );
        }
        removed
    }

    /// Spawns the 10-minute cleanup loop (weak reference so the manager can be dropped).
    pub fn spawn_cleanup_task(self: &Arc<Self>) {
        if !self.enabled {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + CLEANUP_INTERVAL;
            let mut ticker = tokio::time::interval_at(start, CLEANUP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(mgr) = weak.upgrade() else { break };
                mgr.cleanup_now().await;
            }
        });
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let started = self.session.get().is_some();
        let active = self
            .session
            .get()
            .map(|s| s.with_torrents(|iter| iter.count()))
            .unwrap_or(0);
        serde_json::json!({
            "enabled": self.enabled,
            "sessionStarted": started,
            "activeTorrents": active,
            "cacheCapGb": self.max_cache_gb,
            "maxAgeHours": self.max_age_secs / 3600,
            "cleanupRuns": self.cleanup_runs.load(Ordering::Relaxed),
            "cleanupEvicted": self.cleanup_evicted.load(Ordering::Relaxed),
            "trackedMedia": self.media_cache.len(),
            "pendingSuperseded": self
                .media_cache
                .iter()
                .map(|e| e.superseded.len())
                .sum::<usize>(),
        })
    }
}

/// AsyncRead adapter that advances a shared byte counter with every byte delivered to the player.
struct TrackingReader<R> {
    inner: R,
    pos: Arc<AtomicU64>,
    key: String,
    activity: Arc<DashMap<String, u64>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for TrackingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let n = buf.filled().len().saturating_sub(before);
            if n > 0 {
                self.pos.fetch_add(n as u64, Ordering::Relaxed);
                let now = now_unix_secs();
                if let Some(mut ts) = self.activity.get_mut(&self.key) {
                    *ts = now;
                } else {
                    self.activity.insert(self.key.clone(), now);
                }
            }
        }
        res
    }
}

/// Background prefetch of a window around the position reported by Nuvio (pause/seek).
async fn prefetch_loop(
    api: Api,
    torrent_id: usize,
    file_id: usize,
    total: u64,
    start: u64,
    cancel: Arc<AtomicBool>,
) {
    if total == 0 || start >= total {
        return;
    }
    let end = std::cmp::min(total, start.saturating_add(PAUSE_PREFETCH_BYTES));
    let mut stream = match api.api_stream(TorrentIdOrHash::Id(torrent_id), file_id).await {
        Ok(s) => s,
        Err(_) => return,
    };
    if stream.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return;
    }
    let mut pos = start;
    let mut buf = vec![0u8; 512 * 1024];
    debug!("prefetch around {:.1}MB ({}MB window)", start as f64 / 1e6, (end - start) / (1024 * 1024));
    while pos < end {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let want = std::cmp::min(buf.len() as u64, end - pos) as usize;
        match tokio::time::timeout(Duration::from_secs(20), stream.read(&mut buf[..want])).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => pos += n as u64,
            Ok(Err(_)) => break,
            Err(_) => tokio::time::sleep(Duration::from_millis(400)).await,
        }
    }
}

/// Background read-ahead pump for an active torrent playback: keeps `readahead` bytes downloaded
/// sequentially beyond `player_pos` (absolute byte offset the player has actually consumed).
/// librqbit persists downloaded pieces in its storage, so later reads come from local disk.
async fn warm_ahead_loop(
    api: Api,
    torrent_id: usize,
    file_id: usize,
    total: u64,
    start: u64,
    readahead: u64,
    player_pos: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
) {
    if total == 0 || readahead == 0 || start >= total {
        return;
    }
    let mut stream = match api.api_stream(TorrentIdOrHash::Id(torrent_id), file_id).await {
        Ok(s) => s,
        Err(e) => {
            debug!("warm-ahead disabled for torrent {torrent_id} file {file_id}: {e}");
            return;
        }
    };
    if stream.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return;
    }
    let mut pos = start;
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let player = player_pos.load(Ordering::Relaxed);
        if player >= total {
            break;
        }
        // Player jumped forward (seek / new range on the same connection): follow it.
        if pos + 262_144 < player {
            if stream.seek(std::io::SeekFrom::Start(player)).await.is_err() {
                break;
            }
            pos = player;
        }
        let horizon = std::cmp::min(total, player.saturating_add(readahead));
        if pos >= horizon {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        let want = std::cmp::min(buf.len() as u64, horizon - pos) as usize;
        match tokio::time::timeout(Duration::from_secs(25), stream.read(&mut buf[..want])).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => pos += n as u64,
            Ok(Err(_)) => break,
            Err(_) => {
                // No peers/pieces yet: back off and retry the same offset.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    debug!("warm-ahead finished for torrent {torrent_id} file {file_id} at pos {pos}/{total}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_magnet_normalizes_base32_btih_to_hex() {
        // HackTorrent hands base32 btih; librqbit only parses 40-char hex.
        let raw = "magnet:?xt=urn:btih:v5x2b6qkkf4sdi4mhhhixodqjx4mbgrn&dn=El+caballero+oscuro+%28DVDRip%29&tr=http://tpb.tracker.thepiratebay.org:80/announce";
        let norm = engine_magnet_url(raw).expect("normalized");
        assert!(norm.starts_with("magnet:?xt=urn:btih:af6fa0fa0a517921a38c39ce8bb8704df8c09a2d"), "got {norm}");
        assert!(norm.contains("&tr="), "keeps tracker: {norm}");
        assert!(norm.contains("&dn="), "keeps display name: {norm}");
        assert!(!norm.contains("v5x2b6qkkf4sdi4mhhhixodqjx4mbgrn"));
        // hex input stays hex
        let hex = "magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16";
        assert!(engine_magnet_url(hex).unwrap().contains("452a779504892333bce4270819a5910653292c16"));
        assert!(engine_magnet_url("not a magnet").is_none());
    }

    #[test]
    fn parses_v1_hex_magnet_with_name_and_trackers() {
        let raw = "magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16&dn=Matrix.Revoluciones.2003.WEB-DL.1080p-Dual-Lat&tr=udp%3A%2F%2Ftracker.openbittorrent.com%3A80%2Fannounce&tr=http%3A%2F%2Fexample.org%2Fannounce";
        let m = MagnetLink::parse(raw).unwrap();
        assert_eq!(
            m.info_hash_v1.as_deref(),
            Some("452a779504892333bce4270819a5910653292c16")
        );
        assert_eq!(m.info_hash_v2, None);
        assert_eq!(
            m.display_name.as_deref(),
            Some("Matrix.Revoluciones.2003.WEB-DL.1080p-Dual-Lat")
        );
        assert_eq!(m.trackers.len(), 2);
        assert_eq!(m.dedupe_key().unwrap(), m.info_hash_v1.clone().unwrap());
        assert!(is_magnet_url(raw));
    }

    #[test]
    fn parses_v1_base32_magnet() {
        // base32 of hex 0123456789abcdef0123456789abcdef01234567
        let raw = "magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let m = MagnetLink::parse(raw).unwrap();
        assert_eq!(
            m.info_hash_v1.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn parses_v2_only_magnet() {
        let v2 = "1220".to_string() + &"ab".repeat(32);
        let raw = format!("magnet:?xt=urn:btmh:{v2}&dn=Something");
        let m = MagnetLink::parse(&raw).unwrap();
        assert_eq!(m.info_hash_v1, None);
        assert_eq!(m.info_hash_v2.as_deref(), Some("ab".repeat(32).as_str()));
        assert_eq!(m.display_name.as_deref(), Some("Something"));
        assert_eq!(m.dedupe_key(), m.info_hash_v2);
    }

    #[test]
    fn rejects_non_magnets_and_magnets_without_hashes() {
        assert!(MagnetLink::parse("https://example.com/file.mkv").is_none());
        assert!(MagnetLink::parse("magnet:?dn=no-hash").is_none());
        assert!(MagnetLink::parse("magnet:?xt=urn:btih:nothex").is_none());
        assert!(!is_magnet_url("https://example.com"));
    }

    fn files() -> Vec<TorrentFile> {
        vec![
            TorrentFile {
                index: 0,
                name: "Movie/Release.nfo".into(),
                len: 2_000,
            },
            TorrentFile {
                index: 1,
                name: "Movie/sample.mkv".into(),
                len: 15_000_000,
            },
            TorrentFile {
                index: 2,
                name: "Movie/Movie.1080p.WEB-DL.mkv".into(),
                len: 9_000_000_000,
            },
            TorrentFile {
                index: 3,
                name: "Movie/extras.mp4".into(),
                len: 40_000_000,
            },
            TorrentFile {
                index: 4,
                name: "Movie/subtitle.srt".into(),
                len: 60_000,
            },
        ]
    }

    #[test]
    fn selects_largest_video_file() {
        let f = files();
        let chosen = select_torrent_file(&f, None).unwrap();
        assert_eq!(chosen.index, 2);
        assert!(chosen.name.ends_with(".mkv"));
    }

    #[test]
    fn honours_preferred_file_index() {
        let f = files();
        let chosen = select_torrent_file(&f, Some(3)).unwrap();
        assert_eq!(chosen.index, 3);
        // Out-of-range index falls back to the largest video.
        let chosen = select_torrent_file(&f, Some(99)).unwrap();
        assert_eq!(chosen.index, 2);
    }

    #[test]
    fn falls_back_to_largest_file_when_no_video_extension() {
        let f = vec![
            TorrentFile {
                index: 0,
                name: "a.bin".into(),
                len: 100,
            },
            TorrentFile {
                index: 1,
                name: "b.dat".into(),
                len: 900,
            },
        ];
        assert_eq!(select_torrent_file(&f, None).unwrap().index, 1);
        assert!(select_torrent_file(&[], None).is_none());
    }

    #[test]
    fn mime_from_extension() {
        assert_eq!(
            guess_video_mime("Movie.mkv", "video/mp4"),
            "video/x-matroska"
        );
        assert_eq!(guess_video_mime("Movie.mp4", ""), "video/mp4");
        assert_eq!(guess_video_mime("noext", "video/mp4"), "video/mp4");
    }

    #[test]
    fn cleanup_evicts_idle_torrents() {
        let now = 1_000_000;
        let cands = vec![
            CleanupCandidate {
                key: "old".into(),
                size_bytes: 100,
                last_access: now - 49 * 3600,
            },
            CleanupCandidate {
                key: "fresh".into(),
                size_bytes: 100,
                last_access: now - 3600,
            },
        ];
        let ev = plan_cleanup(&cands, now, 48 * 3600, 10_000);
        assert_eq!(ev, vec!["old".to_string()]);
    }

    #[test]
    fn cleanup_respects_cache_cap_oldest_first() {
        let now = 1_000_000;
        let cands = vec![
            CleanupCandidate {
                key: "a".into(),
                size_bytes: 6,
                last_access: now - 300,
            },
            CleanupCandidate {
                key: "b".into(),
                size_bytes: 6,
                last_access: now - 200,
            },
            CleanupCandidate {
                key: "c".into(),
                size_bytes: 6,
                last_access: now - 100,
            },
        ];
        // 18 bytes total, cap 12 -> evict the oldest (a) -> 12 left, fits.
        let ev = plan_cleanup(&cands, now, 48 * 3600, 12);
        assert_eq!(ev, vec!["a".to_string()]);
        // cap 6 -> evict a and b, keep c.
        let ev = plan_cleanup(&cands, now, 48 * 3600, 6);
        assert_eq!(ev, vec!["a".to_string(), "b".to_string()]);
        // cap 18 -> exactly at cap, nothing evicted.
        let ev = plan_cleanup(&cands, now, 48 * 3600, 18);
        assert!(ev.is_empty());
    }

    #[test]
    fn cleanup_combines_age_and_cap() {
        let now = 1_000_000;
        let cands = vec![
            CleanupCandidate {
                key: "stale".into(),
                size_bytes: 100,
                last_access: now - 100 * 3600,
            },
            CleanupCandidate {
                key: "old_but_fresh".into(),
                size_bytes: 70,
                last_access: now - 500,
            },
            CleanupCandidate {
                key: "new".into(),
                size_bytes: 50,
                last_access: now - 100,
            },
        ];
        // stale evicted by age; remaining 120 > cap 100 -> evict oldest of the rest.
        let ev = plan_cleanup(&cands, now, 48 * 3600, 100);
        assert_eq!(ev, vec!["stale".to_string(), "old_but_fresh".to_string()]);
    }

    fn test_target(upstream_url: &str, mime: &str) -> RegisteredTarget {
        RegisteredTarget {
            id: "play_test".into(),
            upstream_url: upstream_url.into(),
            allowed_host: String::new(),
            referer: None,
            origin: None,
            user_agent: None,
            cookie: None,
            mime_type: mime.into(),
            filename: None,
            is_dash: false,
            is_hls: false,
            is_torrent: true,
            torrent_file_index: None,
            media_key: None,
            season: None,
            episode: None,
            expires_at: now_unix_secs() + 60,
            known_size: None,
            extra_headers: Vec::new(),
        }
    }

    #[test]
    fn content_key_for_movie_and_episode() {
        let mut t = test_target("magnet:?xt=urn:btih:abc", "video/mp4");
        t.media_key = Some("tt33071426".into());
        t.season = None;
        t.episode = None;
        assert_eq!(content_key_for(&t).as_deref(), Some("tt33071426"));
        t.season = Some(2);
        t.episode = Some(5);
        assert_eq!(content_key_for(&t).as_deref(), Some("tt33071426:2:5"));
        t.media_key = Some("tt1:3:4".into());
        assert_eq!(content_key_for(&t).as_deref(), Some("tt1:3:4"));
        t.media_key = None;
        assert_eq!(content_key_for(&t), None);
    }

    fn test_config() -> AppConfig {
        let mut cfg = AppConfig::for_test(
            "test-secret-key-1234567890",
            std::env::temp_dir().join(format!("mb_torrent_test_{}.db", rand::random::<u64>())),
        );
        cfg.torrent_enabled = true;
        cfg.torrent_data_dir =
            std::env::temp_dir().join(format!("mb_torrent_data_{}", rand::random::<u64>()));
        cfg
    }

    #[tokio::test]
    async fn handle_play_rejects_invalid_magnet_before_starting_session() {
        let cfg = test_config();
        let mgr = TorrentManager::new(&cfg);
        let target = test_target("https://example.com/not-a-magnet", "video/mp4");
        let resp = mgr
            .handle_play(Method::GET, &target, &HeaderMap::new())
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(mgr.snapshot()["sessionStarted"] == serde_json::json!(false));
    }

    #[tokio::test]
    #[ignore = "requires live BitTorrent peers / network access"]
    async fn streams_range_from_live_magnet() {
        let cfg = test_config();
        let data_dir = cfg.torrent_data_dir.clone();
        let mut evict_cfg = cfg.clone();
        evict_cfg.torrent_cache_gb = 0.000001; // force cap eviction after streaming
        let mgr = TorrentManager::new(&evict_cfg);
        let magnet = "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=udp%3A%2F%2Fexplodie.org%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.openbittorrent.com%3A80%2Fannounce";
        let target = test_target(magnet, "video/mp4");
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=0-1023".parse().unwrap());
        let resp = mgr.handle_play(Method::GET, &target, &headers).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        let body = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body.len(), 1024);
        // Second Range request hits the already-managed torrent path (no re-resolution).
        headers.insert(header::RANGE, "bytes=1024-2047".parse().unwrap());
        let resp2 = mgr.handle_play(Method::GET, &target, &headers).await;
        assert_eq!(resp2.status(), StatusCode::PARTIAL_CONTENT);
        let body2 = http_body_util::BodyExt::collect(resp2.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body2.len(), 1024);
        assert_ne!(body.to_vec(), body2.to_vec());
        // Over-cap cleanup must delete the torrent and its files from disk.
        let removed = mgr.cleanup_now().await;
        assert_eq!(removed, 1);
        assert!(!mgr.snapshot()["activeTorrents"].as_u64().unwrap_or(1) > 0);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn tracking_reader_advances_position() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut w, r) = tokio::io::duplex(64);
        w.write_all(b"hello world").await.unwrap();
        drop(w);
        let pos = Arc::new(AtomicU64::new(0));
        let mut tr = TrackingReader {
            inner: r,
            pos: Arc::clone(&pos),
            key: "k".to_string(),
            activity: Arc::new(DashMap::new()),
        };
        let mut out = Vec::new();
        tr.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"hello world");
        assert_eq!(pos.load(Ordering::Relaxed), 11);
    }

    #[tokio::test]
    async fn preflight_returns_false_when_disabled() {
        let db = std::env::temp_dir().join(format!("mb_pf_{}.db", rand::random::<u64>()));
        let mut cfg = AppConfig::for_test("secret", db.clone());
        cfg.torrent_enabled = false;
        let mgr = TorrentManager::new(&cfg);
        let ok = mgr
            .preflight_magnet(
                "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=x",
                Duration::from_millis(200),
                true,
            )
            .await;
        assert!(!ok);
        let _ = std::fs::remove_file(&db);
    }
}
