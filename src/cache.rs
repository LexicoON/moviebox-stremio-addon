use crate::security::now_unix_secs;
use anyhow::Result;
use dashmap::DashMap;
use lru::LruCache;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedImdbMeta {
    pub imdb_id: String,
    pub media_type: String,
    pub title: String,
    pub year: Option<u16>,
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub anilist_id: Option<u64>,
    #[serde(default)]
    pub genres: Vec<String>,
    pub episode_titles: HashMap<String, String>,
    pub updated_at: u64,
}

impl CachedImdbMeta {
    /// Returns true when metadata indicates an animated/anime title (or when genres are
    /// unavailable so we don't drop legitimate anime from sparse metadata).
    /// Prevents anime-only providers (Miruro, Aniwatch, Consumet) from polluting live-action
    /// movies and TV series like "From" or "Triangle".
    pub fn is_likely_anime(&self) -> bool {
        if self.anilist_id.is_some() {
            return true;
        }
        if self.genres.is_empty() {
            return true;
        }
        self.genres.iter().any(|g| {
            let low = g.trim().to_ascii_lowercase();
            low == "animation" || low == "anime"
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDub {
    pub subject_id: String,
    pub language: String,
    pub is_hindi: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedProviderMatch {
    pub imdb_id: String,
    pub provider: String,
    pub subject_id: String,
    pub title: String,
    pub year: Option<u16>,
    pub dubs: Vec<ProviderDub>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedStream {
    pub provider: String,
    pub url: String,
    pub format: String,
    pub codec: String,
    pub audio_codec: String,
    pub audio_language: String,
    pub is_hindi: bool,
    pub is_dual_audio: bool,
    pub height: u32,
    pub file_size: Option<u64>,
    pub filename: Option<String>,
    pub referer: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
    pub resource_id: Option<String>,
    pub is_dash: bool,
    #[serde(default)]
    pub is_hls: bool,
    /// Stream URL is a `magnet:?xt=urn:btih:...` link served by the embedded torrent engine.
    #[serde(default)]
    pub is_torrent: bool,
    pub cdn_rank: i32,
    #[serde(default)]
    pub known_size: Option<u64>,
    /// Extra upstream request headers required by some CDNs (e.g. vimeos `X-XVS-Playback`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_headers: Vec<(String, String)>,
    /// Visual/HDR tags discovered by probing (e.g. "HDR10", "HLG", "DV").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visual_tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedSubtitle {
    pub provider: String,
    pub url: String,
    pub language: String,
    pub label: String,
    pub referer: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedStreamBundle {
    pub cache_key: String,
    pub streams: Vec<ResolvedStream>,
    pub subtitles: Vec<ResolvedSubtitle>,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredTarget {
    pub id: String,
    pub upstream_url: String,
    pub allowed_host: String,
    pub referer: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
    pub mime_type: String,
    pub filename: Option<String>,
    pub is_dash: bool,
    #[serde(default)]
    pub is_hls: bool,
    /// Route `/play/<token>` to the embedded torrent engine instead of the HTTP proxy.
    #[serde(default)]
    pub is_torrent: bool,
    /// Optional torrent file index chosen by the provider (None = largest video file).
    #[serde(default)]
    pub torrent_file_index: Option<usize>,
    pub media_key: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub expires_at: u64,
    #[serde(default)]
    pub known_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_headers: Vec<(String, String)>,
}

const STREAM_RAM_BYPASS_TTL_SECS: u64 = 15 * 60;
pub const STREAM_STALE_GRACE_SECS: u64 = 3600;
pub const DIRECT_LINK_STALE_GRACE_SECS: u64 = 300;
const EPHEMERAL_TARGETS_MAX: usize = 16_384;

#[derive(Debug, Clone)]
pub enum StreamCacheLookup {
    Fresh(CachedStreamBundle),
    Stale(CachedStreamBundle),
    Miss,
}

pub struct CacheStore {
    conn: Arc<Mutex<Connection>>,
    imdb_lru: Mutex<LruCache<String, CachedImdbMeta>>,
    mapping_lru: Mutex<LruCache<String, CachedProviderMatch>>,
    stream_lru: Mutex<LruCache<String, CachedStreamBundle>>,
    stream_ram: DashMap<String, (CachedStreamBundle, u64)>,
    kv_lru: DashMap<String, (String, u64)>,
    targets: DashMap<String, RegisteredTarget>,
}

impl CacheStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS imdb_meta (
                imdb_id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS provider_mappings (
                mapping_key TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS stream_cache (
                cache_key TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS kv_store (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS registered_targets (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );
            ",
        )?;

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            imdb_lru: Mutex::new(LruCache::new(NonZeroUsize::new(2048).unwrap())),
            mapping_lru: Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())),
            stream_lru: Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap())),
            stream_ram: DashMap::new(),
            kv_lru: DashMap::new(),
            targets: DashMap::new(),
        };
        store.ensure_schema_version("v2")?;
        Ok(store)
    }

    /// Offload synchronous SQLite writes onto Tokio's blocking thread pool when running inside
    /// a runtime, falling back to inline execution for synchronous unit tests.
    fn spawn_db_write<F>(&self, f: F)
    where
        F: FnOnce(&Connection) + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let guard = conn.lock().unwrap();
                f(&guard);
            });
        } else {
            let guard = conn.lock().unwrap();
            f(&guard);
        }
    }

    fn ensure_schema_version(&self, expected: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let current: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_store WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if current.as_deref() != Some(expected) {
            conn.execute_batch(
                "DELETE FROM stream_cache; DELETE FROM provider_mappings; DELETE FROM registered_targets;",
            )?;
            let far_future = now_unix_secs().saturating_add(10 * 365 * 24 * 3600) as i64;
            conn.execute(
                "INSERT INTO kv_store (key, value, expires_at) VALUES ('schema_version', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, expires_at = excluded.expires_at",
                params![expected, far_future],
            )?;
        }
        Ok(())
    }

    pub fn get_imdb_meta(&self, imdb_id: &str, max_age_secs: u64) -> Option<CachedImdbMeta> {
        let now = now_unix_secs();
        {
            let mut lru = self.imdb_lru.lock().unwrap();
            if let Some(hit) = lru.get(imdb_id) {
                if now.saturating_sub(hit.updated_at) <= max_age_secs {
                    return Some(hit.clone());
                }
            }
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, u64)> = conn
            .query_row(
                "SELECT payload_json, updated_at FROM imdb_meta WHERE imdb_id = ?1",
                params![imdb_id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((json, updated_at)) = row {
            if now.saturating_sub(updated_at) <= max_age_secs {
                if let Ok(parsed) = serde_json::from_str::<CachedImdbMeta>(&json) {
                    self.imdb_lru
                        .lock()
                        .unwrap()
                        .put(imdb_id.to_string(), parsed.clone());
                    return Some(parsed);
                }
            }
        }
        None
    }

    pub fn put_imdb_meta(&self, meta: &CachedImdbMeta) {
        self.imdb_lru
            .lock()
            .unwrap()
            .put(meta.imdb_id.clone(), meta.clone());
        if let Ok(json) = serde_json::to_string(meta) {
            let imdb_id = meta.imdb_id.clone();
            let updated_at = meta.updated_at as i64;
            self.spawn_db_write(move |conn| {
                let _ = conn.execute(
                    "INSERT INTO imdb_meta (imdb_id, payload_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(imdb_id) DO UPDATE SET payload_json = excluded.payload_json, updated_at = excluded.updated_at",
                    params![imdb_id, json, updated_at],
                );
            });
        }
    }

    pub fn get_provider_mapping(
        &self,
        imdb_id: &str,
        provider: &str,
        max_age_secs: u64,
    ) -> Option<CachedProviderMatch> {
        let key = format!("{imdb_id}:{provider}");
        let now = now_unix_secs();
        {
            let mut lru = self.mapping_lru.lock().unwrap();
            if let Some(hit) = lru.get(&key) {
                if now.saturating_sub(hit.updated_at) <= max_age_secs {
                    return Some(hit.clone());
                }
            }
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, u64)> = conn
            .query_row(
                "SELECT payload_json, updated_at FROM provider_mappings WHERE mapping_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((json, updated_at)) = row {
            if now.saturating_sub(updated_at) <= max_age_secs {
                if let Ok(parsed) = serde_json::from_str::<CachedProviderMatch>(&json) {
                    self.mapping_lru.lock().unwrap().put(key, parsed.clone());
                    return Some(parsed);
                }
            }
        }
        None
    }

    pub fn put_provider_mapping(&self, mapping: &CachedProviderMatch) {
        let key = format!("{}:{}", mapping.imdb_id, mapping.provider);
        self.mapping_lru
            .lock()
            .unwrap()
            .put(key.clone(), mapping.clone());
        if let Ok(json) = serde_json::to_string(mapping) {
            let updated_at = mapping.updated_at as i64;
            self.spawn_db_write(move |conn| {
                let _ = conn.execute(
                    "INSERT INTO provider_mappings (mapping_key, payload_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(mapping_key) DO UPDATE SET payload_json = excluded.payload_json, updated_at = excluded.updated_at",
                    params![key, json, updated_at],
                );
            });
        }
    }

    /// Return streams strictly from the lock-free DashMap RAM cache for the first 15 minutes
    /// (bypassing SQLite and LRU mutexes completely), falling back to LRU + SQLite thereafter.
    pub fn get_streams(&self, cache_key: &str) -> Option<CachedStreamBundle> {
        match self.get_streams_with_stale(cache_key, 0) {
            StreamCacheLookup::Fresh(bundle) => Some(bundle),
            _ => None,
        }
    }

    /// Stale-While-Revalidate lookup: returns `Fresh` if `expires_at > now`, `Stale` if expired
    /// within `stale_grace_secs` (so callers can serve immediately in <1ms and refresh in background),
    /// or `Miss` otherwise.
    pub fn get_streams_with_stale(&self, cache_key: &str, stale_grace_secs: u64) -> StreamCacheLookup {
        let now = now_unix_secs();
        if let Some(hit) = self.stream_ram.get(cache_key) {
            let (bundle, ram_exp) = hit.value();
            if *ram_exp > now && bundle.expires_at > now {
                return StreamCacheLookup::Fresh(bundle.clone());
            }
            if stale_grace_secs > 0 && bundle.expires_at.saturating_add(stale_grace_secs) > now {
                return StreamCacheLookup::Stale(bundle.clone());
            }
        }
        {
            let mut lru = self.stream_lru.lock().unwrap();
            if let Some(hit) = lru.get(cache_key) {
                if hit.expires_at > now {
                    let ram_exp = now.saturating_add(STREAM_RAM_BYPASS_TTL_SECS).min(hit.expires_at);
                    self.stream_ram
                        .insert(cache_key.to_string(), (hit.clone(), ram_exp));
                    return StreamCacheLookup::Fresh(hit.clone());
                }
                if stale_grace_secs > 0 && hit.expires_at.saturating_add(stale_grace_secs) > now {
                    return StreamCacheLookup::Stale(hit.clone());
                }
            }
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, u64)> = conn
            .query_row(
                "SELECT payload_json, expires_at FROM stream_cache WHERE cache_key = ?1",
                params![cache_key],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((json, expires_at)) = row {
            let is_fresh = expires_at > now;
            let is_stale = stale_grace_secs > 0 && expires_at.saturating_add(stale_grace_secs) > now;
            if is_fresh || is_stale {
                if let Ok(parsed) = serde_json::from_str::<CachedStreamBundle>(&json) {
                    if is_fresh {
                        let ram_exp = now.saturating_add(STREAM_RAM_BYPASS_TTL_SECS).min(expires_at);
                        self.stream_ram
                            .insert(cache_key.to_string(), (parsed.clone(), ram_exp));
                        self.stream_lru
                            .lock()
                            .unwrap()
                            .put(cache_key.to_string(), parsed.clone());
                        return StreamCacheLookup::Fresh(parsed);
                    }
                    return StreamCacheLookup::Stale(parsed);
                }
            }
        }
        StreamCacheLookup::Miss
    }

    /// Drop cached stream bundles for a video (exact) and/or a series prefix (all episodes).
    pub fn purge_streams_matching(&self, exact: &str, prefix: Option<&str>) {
        self.stream_ram.retain(|k, _| {
            if k == exact {
                return false;
            }
            if let Some(p) = prefix {
                if k.starts_with(p) {
                    return false;
                }
            }
            true
        });
        self.stream_lru.lock().unwrap().clear();
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute("DELETE FROM stream_cache WHERE cache_key = ?1", [exact]);
            if let Some(p) = prefix {
                let like = format!("{p}%");
                let _ = conn.execute("DELETE FROM stream_cache WHERE cache_key LIKE ?1", [like]);
            }
        }
    }

    pub fn put_streams(&self, bundle: &CachedStreamBundle) {
        let now = now_unix_secs();
        let ram_exp = now
            .saturating_add(STREAM_RAM_BYPASS_TTL_SECS)
            .min(bundle.expires_at);
        if self.stream_ram.len() > 2048 {
            self.stream_ram.retain(|_, (b, _)| {
                b.expires_at.saturating_add(STREAM_STALE_GRACE_SECS) > now
            });
        }
        self.stream_ram
            .insert(bundle.cache_key.clone(), (bundle.clone(), ram_exp));
        self.stream_lru
            .lock()
            .unwrap()
            .put(bundle.cache_key.clone(), bundle.clone());
        if let Ok(json) = serde_json::to_string(bundle) {
            let cache_key = bundle.cache_key.clone();
            let expires_at = bundle.expires_at as i64;
            self.spawn_db_write(move |conn| {
                let _ = conn.execute(
                    "INSERT INTO stream_cache (cache_key, payload_json, expires_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(cache_key) DO UPDATE SET payload_json = excluded.payload_json, expires_at = excluded.expires_at",
                    params![cache_key, json, expires_at],
                );
            });
        }
    }

    pub fn get_kv(&self, key: &str) -> Option<String> {
        let now = now_unix_secs();
        if let Some(entry) = self.kv_lru.get(key) {
            if entry.value().1 > now {
                return Some(entry.value().0.clone());
            }
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, u64)> = conn
            .query_row(
                "SELECT value, expires_at FROM kv_store WHERE key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((val, exp)) = row {
            if exp > now {
                self.kv_lru.insert(key.to_string(), (val.clone(), exp));
                return Some(val);
            }
        }
        None
    }

    pub fn put_kv(&self, key: &str, value: &str, ttl_secs: u64) {
        let exp = now_unix_secs().saturating_add(ttl_secs);
        self.kv_lru
            .insert(key.to_string(), (value.to_string(), exp));
        let k = key.to_string();
        let v = value.to_string();
        let exp_i = exp as i64;
        self.spawn_db_write(move |conn| {
            let _ = conn.execute(
                "INSERT INTO kv_store (key, value, expires_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, expires_at = excluded.expires_at",
                params![k, v, exp_i],
            );
        });
    }

    /// Register a short-lived target (e.g. HLS/DASH segments & child playlists) strictly inside
    /// the lock-free DashMap RAM cache with zero SQLite writes.
    pub fn register_ephemeral_target(&self, target: RegisteredTarget) {
        if self.targets.len() >= EPHEMERAL_TARGETS_MAX {
            let now = now_unix_secs();
            self.targets.retain(|_, v| v.expires_at > now);
            // If still over cap after purging expired entries, trim oldest ephemeral segment keys.
            if self.targets.len() >= EPHEMERAL_TARGETS_MAX {
                let mut drop_keys = Vec::with_capacity(1024);
                for item in self.targets.iter() {
                    if item.key().starts_with("hls_") || item.key().contains("_dash_") {
                        drop_keys.push(item.key().clone());
                        if drop_keys.len() >= 1024 {
                            break;
                        }
                    }
                }
                for k in drop_keys {
                    self.targets.remove(&k);
                }
            }
        }
        self.targets.insert(target.id.clone(), target);
    }

    /// Register a persistent target in RAM immediately and persist to SQLite off the async runtime.
    pub fn register_target(&self, target: RegisteredTarget) {
        if self.targets.len() >= EPHEMERAL_TARGETS_MAX {
            let now = now_unix_secs();
            self.targets.retain(|_, v| v.expires_at > now);
        }
        let id = target.id.clone();
        let expires_at = target.expires_at as i64;
        let serialized = serde_json::to_string(&target).ok();
        self.targets.insert(id.clone(), target);
        if let Some(json) = serialized {
            self.spawn_db_write(move |conn| {
                let _ = conn.execute(
                    "INSERT INTO registered_targets (id, payload_json, expires_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(id) DO UPDATE SET payload_json = excluded.payload_json, expires_at = excluded.expires_at",
                    params![id, json, expires_at],
                );
            });
        }
    }

    pub fn get_target(&self, id: &str) -> Option<RegisteredTarget> {
        let now = now_unix_secs();
        if let Some(hit) = self.targets.get(id) {
            if hit.expires_at > now {
                return Some(hit.clone());
            }
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, u64)> = conn
            .query_row(
                "SELECT payload_json, expires_at FROM registered_targets WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((json, exp)) = row {
            if exp > now {
                if let Ok(parsed) = serde_json::from_str::<RegisteredTarget>(&json) {
                    self.targets.insert(id.to_string(), parsed.clone());
                    return Some(parsed);
                }
            }
        }
        None
    }

    pub fn sweep_expired(&self) {
        let now = now_unix_secs() as i64;
        let now_u = now as u64;
        let stream_cutoff = now_u.saturating_sub(STREAM_STALE_GRACE_SECS) as i64;
        self.targets.retain(|_, v| v.expires_at > now_u);
        self.stream_ram
            .retain(|_, (b, _)| b.expires_at.saturating_add(STREAM_STALE_GRACE_SECS) > now_u);
        self.kv_lru.retain(|_, v| v.1 > now_u);
        self.spawn_db_write(move |conn| {
            let _ = conn.execute(
                "DELETE FROM stream_cache WHERE expires_at <= ?1",
                params![stream_cutoff],
            );
            let _ = conn.execute("DELETE FROM kv_store WHERE expires_at <= ?1", params![now]);
            let _ = conn.execute(
                "DELETE FROM registered_targets WHERE expires_at <= ?1",
                params![now],
            );
        });
    }
}
