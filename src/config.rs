use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_MOVIEBOX_HOSTS: &[&str] = &[
    "https://apig.inmoviebox.com",
    "https://api6.aoneroom.com",
    "https://api5.aoneroom.com",
    "https://api4.aoneroom.com",
    "https://api4sg.aoneroom.com",
    "https://api3.aoneroom.com",
    "https://api6sg.aoneroom.com",
];

pub const DEFAULT_FOURKHDHUB_HOSTS: &[&str] = &[
    "https://4khdhub.dad",
    "https://4khdhub.fans",
];

pub const DEFAULT_CONSUMET_URLS: &[&str] = &[
    "https://consumet-api.vercel.app",
    "https://api.consumet.org",
];

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("SECRET_KEY is required and must be at least 16 characters (set in .env, config.toml, or env)")]
    MissingOrWeakSecretKey,
    #[error("Invalid configuration value for {0}: {1}")]
    InvalidValue(&'static str, String),
    #[error("Failed to read config file {0}: {1}")]
    Io(String, std::io::Error),
    #[error("Failed to parse TOML config {0}: {1}")]
    Toml(String, toml::de::Error),
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct FileConfig {
    secret_key: Option<String>,
    stream_signing_secret: Option<String>,
    bind_addr: Option<String>,
    port: Option<u16>,
    public_base_url: Option<String>,
    prefetch_workers: Option<usize>,
    chunk_size_kb: Option<usize>,
    chunk_size_mb: Option<usize>,
    ring_buffer_mb: Option<usize>,
    head_prefetch_kb: Option<usize>,
    tail_prefetch_kb: Option<usize>,
    idle_timeout_secs: Option<u64>,
    stream_token_ttl_secs: Option<u64>,
    hls_max_concurrent_segs: Option<usize>,
    soft_grace_ms: Option<u64>,
    provider_cooldown_secs: Option<u64>,
    direct_link_mode: Option<bool>,
    remote_config_url: Option<String>,
    preferred_audio: Option<Vec<String>>,
    hindi_only: Option<bool>,
    english_subtitles_only: Option<bool>,
    max_file_size_gb: Option<f64>,
    prewarm_top_stream: Option<bool>,
    sqlite_path: Option<String>,
    cinemeta_base_url: Option<String>,
    moviebox_hosts: Option<Vec<String>>,
    fourkhdhub_hosts: Option<Vec<String>>,
    fourkhdhub_url: Option<String>,
    dramachi_url: Option<String>,
    enable_fourkhdhub: Option<bool>,
    enable_dramachi: Option<bool>,
    enable_ollyembed: Option<bool>,
    ollyembed_url: Option<String>,
    ollyembed_servers_api: Option<String>,
    enable_kari_upstream: Option<bool>,
    movysx_api_base: Option<String>,
    vidgold_api_base: Option<String>,
    vidgold_player_base: Option<String>,
    enable_embed_su: Option<bool>,
    embed_su_url: Option<String>,
    vidsrc_url: Option<String>,
    enable_consumet: Option<bool>,
    consumet_api_urls: Option<Vec<String>>,
    consumet_api_url: Option<String>,
    enable_aniwatch: Option<bool>,
    aniwatch_api_urls: Option<Vec<String>>,
    aniwatch_api_url: Option<String>,
    enable_superembed: Option<bool>,
    superembed_url: Option<String>,
    enable_smashystream: Option<bool>,
    smashystream_url: Option<String>,
    enable_videasy: Option<bool>,
    videasy_api_base: Option<String>,
    videasy_player_base: Option<String>,
    videasy_cap_pass: Option<String>,
    enable_vidora: Option<bool>,
    vidora_site_base: Option<String>,
    vidora_stream_base: Option<String>,
    vidora_subs_base: Option<String>,
    vidora_content_base: Option<String>,
    enable_catflix: Option<bool>,
    catflix_site_base: Option<String>,
    catflix_sources_base: Option<String>,
    catflix_cdn_base: Option<String>,
    catflix_subs_base: Option<String>,
    catflix_cap_pass: Option<String>,
    enable_miruro: Option<bool>,
    miruro_base: Option<String>,
    tmdb_api_key: Option<String>,
    hedge_delay_ms: Option<u64>,
    stream_cache_ttl_secs: Option<u64>,
    allow_insecure_test_upstream: Option<bool>,
    torrent_enabled: Option<bool>,
    torrent_http_port: Option<u16>,
    torrent_cache_gb: Option<f64>,
    torrent_max_age_hours: Option<u64>,
    torrent_data_dir: Option<String>,
    torrent_readahead_mb: Option<u64>,
    enable_torrentio: Option<bool>,
    torrent_proxy: Option<String>,
    torrent_preflight: Option<bool>,
    enable_precache_next_episode: Option<bool>,
    torrent_idle_cleanup_mins: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub secret_key: String,
    pub stream_signing_secret: Option<String>,
    pub bind_addr: String,
    pub port: u16,
    pub public_base_url: Option<String>,
    pub prefetch_workers: usize,
    pub chunk_size_bytes: usize,
    pub ring_buffer_bytes: usize,
    pub head_prefetch_bytes: usize,
    pub tail_prefetch_bytes: usize,
    pub idle_timeout_secs: u64,
    pub stream_token_ttl_secs: u64,
    pub hls_max_concurrent_segs: usize,
    pub soft_grace_ms: u64,
    pub provider_cooldown_secs: u64,
    pub force_max_quality: bool,
    pub validate_streams_live: bool,
    pub enable_latam: bool,
    pub direct_link_mode: bool,
    pub remote_config_url: Option<String>,
    pub preferred_audio: Vec<String>,
    pub hindi_only: bool,
    pub english_subtitles_only: bool,
    pub max_file_size_bytes: Option<u64>,
    pub prewarm_top_stream: bool,
    pub sqlite_path: PathBuf,
    pub cinemeta_base_url: String,
    pub moviebox_hosts: Vec<String>,
    pub fourkhdhub_hosts: Vec<String>,
    pub dramachi_url: String,
    pub enable_fourkhdhub: bool,
    pub enable_dramachi: bool,
    pub enable_ollyembed: bool,
    pub ollyembed_url: String,
    pub ollyembed_servers_api: String,
    pub enable_kari_upstream: bool,
    pub movysx_api_base: String,
    pub vidgold_api_base: String,
    pub vidgold_player_base: String,
    pub enable_embed_su: bool,
    pub embed_su_url: String,
    pub vidsrc_url: String,
    pub enable_consumet: bool,
    pub consumet_api_urls: Vec<String>,
    pub enable_aniwatch: bool,
    pub aniwatch_api_urls: Vec<String>,
    pub enable_superembed: bool,
    pub superembed_url: String,
    pub enable_smashystream: bool,
    pub smashystream_url: String,
    pub enable_videasy: bool,
    pub videasy_api_base: String,
    pub videasy_player_base: String,
    pub videasy_cap_pass: Option<String>,
    pub enable_vidora: bool,
    pub vidora_site_base: String,
    pub vidora_stream_base: String,
    pub vidora_subs_base: String,
    pub vidora_content_base: String,
    pub enable_catflix: bool,
    pub catflix_site_base: String,
    pub catflix_sources_base: String,
    pub catflix_cdn_base: String,
    pub catflix_subs_base: String,
    pub catflix_cap_pass: Option<String>,
    pub enable_miruro: bool,
    pub miruro_base: String,
    pub tmdb_api_key: Option<String>,
    /// Ultimate Smart Subs manifest URL (private, contains user credentials). Optional.
    pub uss_url: Option<String>,
    /// TMDB read access token (v4 Bearer) for rich metadata enrichment. Optional.
    pub tmdb_access_token: Option<String>,
    pub hedge_delay_ms: u64,
    pub stream_cache_ttl_secs: u64,
    pub allow_insecure_test_upstream: bool,
    /// Embedded torrent streaming (librqbit session is started lazily on first torrent play).
    pub torrent_enabled: bool,
    /// Reserved for rqbit's standalone HTTP API; the addon serves torrent ranges in-process.
    pub torrent_http_port: u16,
    /// Soft cap for downloaded torrent data (`TORRENT_CACHE_GB`).
    pub torrent_cache_gb: f64,
    /// Torrents untouched for longer than this are deleted with their files.
    pub torrent_max_age_hours: u64,
    /// Directory where torrent payloads are written (defaults to `<SQLITE_PATH dir>/torrents`).
    pub torrent_data_dir: PathBuf,
    /// Bytes kept downloaded ahead of the player's read position while a torrent plays.
    pub torrent_readahead_mb: u64,
    /// Torrentio public index → torrent streams served by the embedded engine (default on).
    pub enable_torrentio: bool,
    /// Optional SOCKS5 proxy for all torrent peer/tracker connections (e.g. `socks5://127.0.0.1:9050`).
    pub torrent_proxy: Option<String>,
    /// Probe torrent swarms (metadata-only) before listing them so dead magnets are dropped.
    pub torrent_preflight: bool,
    /// After serving a series episode, warm the stream bundle of the next episode in background.
    pub enable_precache_next_episode: bool,
    /// Torrents not streamed/used for this many minutes are removed by the periodic cleanup.
    pub torrent_idle_cleanup_mins: u64,
}

impl AppConfig {
    /// Load configuration from `.env` (if present), optional `config.toml`, and environment variables.
    pub fn load() -> Result<Self, ConfigError> {
        let _ = dotenvy::dotenv();

        let config_path = env::var("CONFIG_PATH").unwrap_or_else(|_| "config.toml".to_string());
        let file_cfg = if Path::new(&config_path).exists() {
            let raw = fs::read_to_string(&config_path)
                .map_err(|e| ConfigError::Io(config_path.clone(), e))?;
            toml::from_str::<FileConfig>(&raw)
                .map_err(|e| ConfigError::Toml(config_path, e))?
        } else {
            FileConfig::default()
        };

        let secret_key = env_non_empty("SECRET_KEY")
            .or(file_cfg.secret_key)
            .unwrap_or_default()
            .trim()
            .to_string();

        if secret_key.len() < 16 || secret_key.eq_ignore_ascii_case("change_me_to_random_hex") {
            return Err(ConfigError::MissingOrWeakSecretKey);
        }
        if secret_key.contains('/') || secret_key.contains('?') || secret_key.contains('#') {
            return Err(ConfigError::InvalidValue(
                "SECRET_KEY",
                "must be URL-path safe (no /, ?, or #)".to_string(),
            ));
        }

        let stream_signing_secret = env_non_empty("STREAM_SIGNING_SECRET")
            .or(file_cfg.stream_signing_secret);

        let bind_addr = env_non_empty("BIND_ADDR")
            .or_else(|| env_non_empty("HOST"))
            .or(file_cfg.bind_addr)
            .unwrap_or_else(|| "0.0.0.0".to_string());

        let port = parse_env_u16("PORT")?
            .or(file_cfg.port)
            .unwrap_or(7000);

        let public_base_url = env_non_empty("PUBLIC_BASE_URL")
            .or(file_cfg.public_base_url)
            .map(|u| u.trim_end_matches('/').to_string());

        let prefetch_workers = parse_env_usize("PREFETCH_WORKERS")?
            .or(file_cfg.prefetch_workers)
            .unwrap_or(8)
            .clamp(1, 16);

        let chunk_size_kb = if let Some(kb) = parse_env_usize("CHUNK_SIZE_KB")?.or(file_cfg.chunk_size_kb) {
            kb.clamp(64, 16_384)
        } else if let Some(mb) = parse_env_usize("CHUNK_SIZE_MB")?.or(file_cfg.chunk_size_mb) {
            (mb.clamp(1, 16)) * 1024
        } else {
            1024
        };

        let ring_buffer_mb = parse_env_usize("RING_BUFFER_MB")?
            .or(file_cfg.ring_buffer_mb)
            .unwrap_or(64)
            .clamp(4, 512);

        let head_prefetch_kb = parse_env_usize("HEAD_PREFETCH_KB")?
            .or(file_cfg.head_prefetch_kb)
            .unwrap_or(512)
            .clamp(64, 8192);

        let tail_prefetch_kb = parse_env_usize("TAIL_PREFETCH_KB")?
            .or(file_cfg.tail_prefetch_kb)
            .unwrap_or(512)
            .clamp(64, 8192);

        let idle_timeout_secs = parse_env_u64("IDLE_TIMEOUT_SECS")?
            .or(file_cfg.idle_timeout_secs)
            .unwrap_or(45)
            .clamp(10, 600);

        let stream_token_ttl_secs = parse_env_u64("STREAM_TOKEN_TTL_SECS")?
            .or(file_cfg.stream_token_ttl_secs)
            .unwrap_or(14_400)
            .clamp(60, 86_400);

        let hls_max_concurrent_segs = parse_env_usize("HLS_MAX_CONCURRENT_SEGS")?
            .or(file_cfg.hls_max_concurrent_segs)
            .unwrap_or(8)
            .clamp(1, 64);

        let soft_grace_ms = parse_env_u64("SOFT_GRACE_MS")?
            .or(file_cfg.soft_grace_ms)
            .unwrap_or(800)
            .clamp(0, 5000);

        let provider_cooldown_secs = parse_env_u64("PROVIDER_COOLDOWN_SECS")?
            .or(file_cfg.provider_cooldown_secs)
            .unwrap_or(60)
            .clamp(5, 600);

        // Pin HLS playback to the highest-bandwidth variant of master playlists (no ABR downgrade).
        let force_max_quality = parse_env_bool("FORCE_MAX_QUALITY")?.unwrap_or(true);
        // Probe each stream URL before returning it and drop dead links (404/410/5xx/invalid HLS).
        let validate_streams_live = parse_env_bool("VALIDATE_STREAMS_LIVE")?.unwrap_or(true);
        // Spanish-LATAM scraper sites toggle (LATAM_DISABLED=1 turns them off).
        let enable_latam = !parse_env_bool("LATAM_DISABLED")?.unwrap_or(false);

        let direct_link_mode = parse_env_bool("DIRECT_LINK_MODE")?
            .or(file_cfg.direct_link_mode)
            .unwrap_or(false);

        let remote_config_url = env_non_empty("REMOTE_CONFIG_URL").or(file_cfg.remote_config_url);

        let preferred_audio = if let Some(raw) = env_non_empty("PREFERRED_AUDIO") {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        } else if let Some(list) = file_cfg.preferred_audio {
            list.into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            vec!["en".to_string(), "original".to_string()]
        };

        let hindi_only = parse_env_bool("HINDI_ONLY")?
            .or(file_cfg.hindi_only)
            .unwrap_or(false);

        let english_subtitles_only = parse_env_bool("ENGLISH_SUBTITLES_ONLY")?
            .or(file_cfg.english_subtitles_only)
            .unwrap_or(false);

        let max_file_size_gb = parse_env_f64("MAX_FILE_SIZE_GB")?
            .or(file_cfg.max_file_size_gb)
            .unwrap_or(5.0);
        let max_file_size_bytes = if max_file_size_gb <= 0.0 {
            None
        } else {
            let clamped = max_file_size_gb.clamp(0.5, 50.0);
            Some((clamped * 1024.0 * 1024.0 * 1024.0) as u64)
        };

        let prewarm_top_stream = parse_env_bool("PREWARM_TOP_STREAM")?
            .or(file_cfg.prewarm_top_stream)
            .unwrap_or(true);

        let sqlite_path = env_non_empty("SQLITE_PATH")
            .or(file_cfg.sqlite_path)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./data/moviebox_addon.db"));

        let cinemeta_base_url = env_non_empty("CINEMETA_BASE_URL")
            .or(file_cfg.cinemeta_base_url)
            .unwrap_or_else(|| "https://v3-cinemeta.strem.io".to_string())
            .trim_end_matches('/')
            .to_string();

        let moviebox_hosts = parse_host_list(
            env_non_empty("MOVIEBOX_HOSTS"),
            file_cfg.moviebox_hosts,
            DEFAULT_MOVIEBOX_HOSTS,
        );

        let fourkhdhub_hosts = {
            let raw = env_non_empty("FOURKHDHUB_URLS")
                .or_else(|| env_non_empty("FOURKHDHUB_URL"))
                .or_else(|| env_non_empty("MOVIEBOX_FOURKHDHUB_URL"));
            let file_list = file_cfg.fourkhdhub_hosts.or_else(|| {
                file_cfg.fourkhdhub_url.map(|u| vec![u])
            });
            parse_host_list(raw, file_list, DEFAULT_FOURKHDHUB_HOSTS)
                .into_iter()
                .filter(|h| !h.to_ascii_lowercase().contains("4khdhub.one"))
                .collect::<Vec<_>>()
        };
        let fourkhdhub_hosts = if fourkhdhub_hosts.is_empty() {
            DEFAULT_FOURKHDHUB_HOSTS.iter().map(|s| (*s).to_string()).collect()
        } else {
            fourkhdhub_hosts
        };

        let dramachi_url = env_non_empty("DRAMACHI_URL")
            .or(file_cfg.dramachi_url)
            .unwrap_or_else(|| "https://api.nodeobjects.com".to_string())
            .trim_end_matches('/')
            .to_string();

        let enable_fourkhdhub = parse_env_bool("ENABLE_4KHDHUB")?
            .or(file_cfg.enable_fourkhdhub)
            .unwrap_or(true);

        let enable_dramachi = parse_env_bool("ENABLE_DRAMACHI")?
            .or(file_cfg.enable_dramachi)
            .unwrap_or(true);

        let enable_ollyembed = parse_env_bool("ENABLE_OLLYEMBED")?
            .or(file_cfg.enable_ollyembed)
            .unwrap_or(true);

        let ollyembed_url = env_non_empty("OLLYEMBED_URL")
            .or(file_cfg.ollyembed_url)
            .unwrap_or_else(|| "https://ollyembed.pages.dev".to_string())
            .trim_end_matches('/')
            .to_string();

        let ollyembed_servers_api = env_non_empty("OLLYEMBED_SERVERS_API")
            .or(file_cfg.ollyembed_servers_api)
            .unwrap_or_else(|| {
                "https://ollyflix-cloudflare-proxy.rameshkumarsahutmr.workers.dev/api/embed-servers"
                    .to_string()
            })
            .trim_end_matches('/')
            .to_string();

        let enable_kari_upstream = parse_env_bool("ENABLE_KARI_UPSTREAM")?
            .or(file_cfg.enable_kari_upstream)
            .unwrap_or(true);

        let movysx_api_base = env_non_empty("MOVYSX_API_BASE")
            .or(file_cfg.movysx_api_base)
            .unwrap_or_else(|| "https://api.wecollege.net".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidgold_api_base = env_non_empty("VIDGOLD_API_BASE")
            .or(file_cfg.vidgold_api_base)
            .unwrap_or_else(|| "https://g.vidgold.vip".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidgold_player_base = env_non_empty("VIDGOLD_PLAYER_BASE")
            .or(file_cfg.vidgold_player_base)
            .unwrap_or_else(|| "https://player.vidgold.net".to_string())
            .trim_end_matches('/')
            .to_string();

        let enable_embed_su = parse_env_bool("ENABLE_EMBED_SU")?
            .or(file_cfg.enable_embed_su)
            .unwrap_or(false);

        let embed_su_url = env_non_empty("EMBED_SU_URL")
            .or(file_cfg.embed_su_url)
            .unwrap_or_else(|| "https://embed.su".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidsrc_url = env_non_empty("VIDSRC_URL")
            .or(file_cfg.vidsrc_url)
            .unwrap_or_else(|| "https://vidsrc.xyz".to_string())
            .trim_end_matches('/')
            .to_string();

        // Replaced by Aniwatch-API by default (Consumet returns HTTP 451 DMCA upstream).
        let enable_consumet = parse_env_bool("ENABLE_CONSUMET")?
            .or(file_cfg.enable_consumet)
            .unwrap_or(false);

        let consumet_api_urls = {
            let env_raw = env_non_empty("CONSUMET_API_URLS")
                .or_else(|| env_non_empty("CONSUMET_API_URL"));
            let file_list = file_cfg
                .consumet_api_urls
                .or_else(|| file_cfg.consumet_api_url.map(|u| vec![u]));
            parse_host_list(env_raw, file_list, DEFAULT_CONSUMET_URLS)
        };

        let enable_aniwatch = parse_env_bool("ENABLE_ANIWATCH")?
            .or(file_cfg.enable_aniwatch)
            .unwrap_or(true);

        let aniwatch_api_urls = {
            let env_raw = env_non_empty("ANIWATCH_API_URLS")
                .or_else(|| env_non_empty("ANIWATCH_API_URL"));
            let file_list = file_cfg
                .aniwatch_api_urls
                .or_else(|| file_cfg.aniwatch_api_url.map(|u| vec![u]));
            parse_host_list(env_raw, file_list, &[])
        };

        let enable_superembed = parse_env_bool("ENABLE_SUPEREMBED")?
            .or(file_cfg.enable_superembed)
            .unwrap_or(true);

        let superembed_url = env_non_empty("SUPEREMBED_URL")
            .or(file_cfg.superembed_url)
            .unwrap_or_else(|| "https://multiembed.mov".to_string())
            .trim_end_matches('/')
            .to_string();

        let enable_smashystream = parse_env_bool("ENABLE_SMASHYSTREAM")?
            .or(file_cfg.enable_smashystream)
            .unwrap_or(true);

        let smashystream_url = env_non_empty("SMASHYSTREAM_URL")
            .or(file_cfg.smashystream_url)
            .unwrap_or_else(|| "https://embed.smashystream.com".to_string())
            .trim_end_matches('/')
            .to_string();

        let enable_videasy = parse_env_bool("ENABLE_VIDEASY")?
            .or(file_cfg.enable_videasy)
            .unwrap_or(false);

        let videasy_api_base = env_non_empty("VIDEASY_API_BASE")
            .or(file_cfg.videasy_api_base)
            .unwrap_or_else(|| "https://api.videasy.org".to_string())
            .trim_end_matches('/')
            .to_string();

        let videasy_player_base = env_non_empty("VIDEASY_PLAYER_BASE")
            .or(file_cfg.videasy_player_base)
            .unwrap_or_else(|| "https://player.videasy.org".to_string())
            .trim_end_matches('/')
            .to_string();

        let videasy_cap_pass = env_non_empty("VIDEASY_CAP_PASS").or(file_cfg.videasy_cap_pass);

        let enable_vidora = parse_env_bool("ENABLE_VIDORA")?
            .or(file_cfg.enable_vidora)
            .unwrap_or(true);

        let vidora_site_base = env_non_empty("VIDORA_SITE_BASE")
            .or(file_cfg.vidora_site_base)
            .unwrap_or_else(|| "https://vidora.ac".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidora_stream_base = env_non_empty("VIDORA_STREAM_BASE")
            .or(file_cfg.vidora_stream_base)
            .unwrap_or_else(|| "https://stream.hls.lol".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidora_subs_base = env_non_empty("VIDORA_SUBS_BASE")
            .or(file_cfg.vidora_subs_base)
            .unwrap_or_else(|| "https://natsuki.hls.lol".to_string())
            .trim_end_matches('/')
            .to_string();

        let vidora_content_base = env_non_empty("VIDORA_CONTENT_BASE")
            .or(file_cfg.vidora_content_base)
            .unwrap_or_else(|| "https://cdn.hls.lol".to_string())
            .trim_end_matches('/')
            .to_string();

        let enable_catflix = parse_env_bool("ENABLE_CATFLIX")?
            .or(file_cfg.enable_catflix)
            .unwrap_or(false);

        let catflix_site_base = env_non_empty("CATFLIX_SITE_BASE")
            .or(file_cfg.catflix_site_base)
            .unwrap_or_else(|| "https://catflix.mov".to_string())
            .trim_end_matches('/')
            .to_string();

        let catflix_sources_base = env_non_empty("CATFLIX_SOURCES_BASE")
            .or(file_cfg.catflix_sources_base)
            .unwrap_or_else(|| "https://edge.catflix.mov".to_string())
            .trim_end_matches('/')
            .to_string();

        let catflix_cdn_base = env_non_empty("CATFLIX_CDN_BASE")
            .or(file_cfg.catflix_cdn_base)
            .unwrap_or_else(|| "https://zcdn1.cainbradylitq.workers.dev".to_string())
            .trim_end_matches('/')
            .to_string();

        let catflix_subs_base = env_non_empty("CATFLIX_SUBS_BASE")
            .or(file_cfg.catflix_subs_base)
            .unwrap_or_else(|| "https://sub.vdrk.site".to_string())
            .trim_end_matches('/')
            .to_string();

        let catflix_cap_pass = env_non_empty("CATFLIX_CAP_PASS").or(file_cfg.catflix_cap_pass);

        let enable_miruro = parse_env_bool("ENABLE_MIRURO")?
            .or(file_cfg.enable_miruro)
            .unwrap_or(true);

        let miruro_base = env_non_empty("MIRURO_BASE")
            .or(file_cfg.miruro_base)
            .unwrap_or_else(|| "https://miruro.cx".to_string())
            .trim_end_matches('/')
            .to_string();

        let tmdb_api_key = env_non_empty("TMDB_API_KEY").or(file_cfg.tmdb_api_key);
        let uss_url = env_non_empty("USS_URL");
        let tmdb_access_token = env_non_empty("TMDB_ACCESS_TOKEN");

        let hedge_delay_ms = parse_env_u64("HEDGE_DELAY_MS")?
            .or(file_cfg.hedge_delay_ms)
            .unwrap_or(450)
            .clamp(50, 5000);

        let stream_cache_ttl_secs = parse_env_u64("STREAM_CACHE_TTL_SECS")?
            .or(file_cfg.stream_cache_ttl_secs)
            .unwrap_or(3600)
            .clamp(30, 86_400);

        let allow_insecure_test_upstream = parse_env_bool("ALLOW_INSECURE_TEST_UPSTREAM")?
            .or(file_cfg.allow_insecure_test_upstream)
            .unwrap_or(false);

        let torrent_enabled = parse_env_bool("TORRENT_ENABLED")?
            .or(file_cfg.torrent_enabled)
            .unwrap_or(true);
        let torrent_http_port = parse_env_u16("TORRENT_HTTP_PORT")?
            .or(file_cfg.torrent_http_port)
            .unwrap_or(3031);
        let torrent_cache_gb = parse_env_f64("TORRENT_CACHE_GB")?
            .or(file_cfg.torrent_cache_gb)
            .unwrap_or(12.0)
            .clamp(0.5, 1024.0);
        let torrent_max_age_hours = parse_env_u64("TORRENT_MAX_AGE_HOURS")?
            .or(file_cfg.torrent_max_age_hours)
            .unwrap_or(48)
            .clamp(1, 24 * 365);
        let torrent_data_dir = env_non_empty("TORRENT_DATA_DIR")
            .or(file_cfg.torrent_data_dir)
            .map(PathBuf::from)
            .unwrap_or_else(|| sqlite_path_parent_torrents(&sqlite_path));
        let torrent_readahead_mb = parse_env_u64("TORRENT_READAHEAD_MB")?
            .or(file_cfg.torrent_readahead_mb)
            .unwrap_or(64)
            .clamp(0, 512);
        let enable_torrentio = parse_env_bool("ENABLE_TORRENTIO")?
            .or(file_cfg.enable_torrentio)
            .unwrap_or(true);
        let torrent_proxy = env_non_empty("TORRENT_PROXY").or(file_cfg.torrent_proxy);
        let torrent_preflight = parse_env_bool("TORRENT_PREFLIGHT")?
            .or(file_cfg.torrent_preflight)
            .unwrap_or(true);
        let enable_precache_next_episode = parse_env_bool("ENABLE_PRECACHE_NEXT_EPISODE")?
            .or(file_cfg.enable_precache_next_episode)
            .unwrap_or(true);
        let torrent_idle_cleanup_mins = parse_env_u64("TORRENT_IDLE_CLEANUP_MINS")?
            .or(file_cfg.torrent_idle_cleanup_mins)
            .unwrap_or(120)
            .clamp(5, 24 * 60 * 7);

        Ok(Self {
            secret_key,
            stream_signing_secret,
            bind_addr,
            port,
            public_base_url,
            prefetch_workers,
            chunk_size_bytes: chunk_size_kb * 1024,
            ring_buffer_bytes: ring_buffer_mb * 1024 * 1024,
            head_prefetch_bytes: head_prefetch_kb * 1024,
            tail_prefetch_bytes: tail_prefetch_kb * 1024,
            idle_timeout_secs,
            stream_token_ttl_secs,
            hls_max_concurrent_segs,
            soft_grace_ms,
            provider_cooldown_secs,
            force_max_quality,
            validate_streams_live,
            enable_latam,
            direct_link_mode,
            remote_config_url,
            preferred_audio,
            hindi_only,
            english_subtitles_only,
            max_file_size_bytes,
            prewarm_top_stream,
            sqlite_path,
            cinemeta_base_url,
            moviebox_hosts,
            fourkhdhub_hosts,
            dramachi_url,
            enable_fourkhdhub,
            enable_dramachi,
            enable_ollyembed,
            ollyembed_url,
            ollyembed_servers_api,
            enable_kari_upstream,
            movysx_api_base,
            vidgold_api_base,
            vidgold_player_base,
            enable_embed_su,
            embed_su_url,
            vidsrc_url,
            enable_consumet,
            consumet_api_urls,
            enable_aniwatch,
            aniwatch_api_urls,
            enable_superembed,
            superembed_url,
            enable_smashystream,
            smashystream_url,
            enable_videasy,
            videasy_api_base,
            videasy_player_base,
            videasy_cap_pass,
            enable_vidora,
            vidora_site_base,
            vidora_stream_base,
            vidora_subs_base,
            vidora_content_base,
            enable_catflix,
            catflix_site_base,
            catflix_sources_base,
            catflix_cdn_base,
            catflix_subs_base,
            catflix_cap_pass,
            enable_miruro,
            miruro_base,
            tmdb_api_key,
            uss_url,
            tmdb_access_token,
            hedge_delay_ms,
            stream_cache_ttl_secs,
            allow_insecure_test_upstream,
            torrent_enabled,
            torrent_http_port,
            torrent_cache_gb,
            torrent_max_age_hours,
            torrent_data_dir,
            torrent_readahead_mb,
            enable_torrentio,
            torrent_proxy,
            torrent_preflight,
            enable_precache_next_episode,
            torrent_idle_cleanup_mins,
        })
    }

    /// Safe configuration constructor for automated tests.
    pub fn for_test(secret_key: impl Into<String>, sqlite_path: PathBuf) -> Self {
        let torrent_data_dir = sqlite_path_parent_torrents(&sqlite_path);
        Self {
            secret_key: secret_key.into(),
            stream_signing_secret: None,
            bind_addr: "127.0.0.1".to_string(),
            port: 0,
            public_base_url: Some("http://127.0.0.1:7000".to_string()),
            prefetch_workers: 4,
            chunk_size_bytes: 64 * 1024,
            ring_buffer_bytes: 512 * 1024,
            head_prefetch_bytes: 32 * 1024,
            tail_prefetch_bytes: 32 * 1024,
            idle_timeout_secs: 30,
            stream_token_ttl_secs: 3600,
            hls_max_concurrent_segs: 4,
            soft_grace_ms: 800,
            provider_cooldown_secs: 60,
            force_max_quality: true,
            validate_streams_live: false,
            enable_latam: false,
            direct_link_mode: false,
            remote_config_url: None,
            preferred_audio: vec!["en".to_string(), "original".to_string()],
            hindi_only: false,
            english_subtitles_only: false,
            max_file_size_bytes: Some(5 * 1024 * 1024 * 1024),
            prewarm_top_stream: false,
            sqlite_path,
            cinemeta_base_url: "https://v3-cinemeta.strem.io".to_string(),
            moviebox_hosts: DEFAULT_MOVIEBOX_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            fourkhdhub_hosts: DEFAULT_FOURKHDHUB_HOSTS.iter().map(|s| (*s).to_string()).collect(),
            dramachi_url: "https://api.nodeobjects.com".to_string(),
            enable_fourkhdhub: true,
            enable_dramachi: true,
            enable_ollyembed: false,
            ollyembed_url: "https://ollyembed.pages.dev".to_string(),
            ollyembed_servers_api: "https://ollyflix-cloudflare-proxy.rameshkumarsahutmr.workers.dev/api/embed-servers".to_string(),
            enable_kari_upstream: false,
            movysx_api_base: "https://api.wecollege.net".to_string(),
            vidgold_api_base: "https://g.vidgold.vip".to_string(),
            vidgold_player_base: "https://player.vidgold.net".to_string(),
            enable_embed_su: false,
            embed_su_url: "https://embed.su".to_string(),
            vidsrc_url: "https://vidsrc.xyz".to_string(),
            enable_consumet: false,
            consumet_api_urls: Vec::new(),
            enable_aniwatch: false,
            aniwatch_api_urls: Vec::new(),
            enable_superembed: false,
            superembed_url: "https://multiembed.mov".to_string(),
            enable_smashystream: false,
            smashystream_url: "https://embed.smashystream.com".to_string(),
            enable_videasy: false,
            videasy_api_base: "https://api.videasy.org".to_string(),
            videasy_player_base: "https://player.videasy.org".to_string(),
            videasy_cap_pass: None,
            enable_vidora: false,
            vidora_site_base: "https://vidora.ac".to_string(),
            vidora_stream_base: "https://stream.hls.lol".to_string(),
            vidora_subs_base: "https://natsuki.hls.lol".to_string(),
            vidora_content_base: "https://cdn.hls.lol".to_string(),
            enable_catflix: false,
            catflix_site_base: "https://catflix.mov".to_string(),
            catflix_sources_base: "https://edge.catflix.mov".to_string(),
            catflix_cdn_base: "https://zcdn1.cainbradylitq.workers.dev".to_string(),
            catflix_subs_base: "https://sub.vdrk.site".to_string(),
            catflix_cap_pass: None,
            enable_miruro: false,
            miruro_base: "https://miruro.cx".to_string(),
            tmdb_api_key: None,
            uss_url: None,
            tmdb_access_token: None,
            hedge_delay_ms: 250,
            stream_cache_ttl_secs: 3600,
            allow_insecure_test_upstream: true,
            torrent_enabled: false,
            torrent_http_port: 3031,
            torrent_cache_gb: 12.0,
            torrent_max_age_hours: 48,
            torrent_data_dir,
            torrent_readahead_mb: 64,
            enable_torrentio: false,
            torrent_proxy: None,
            torrent_preflight: true,
            enable_precache_next_episode: true,
            torrent_idle_cleanup_mins: 120,
        }
    }
}

fn sqlite_path_parent_torrents(sqlite_path: &Path) -> PathBuf {
    sqlite_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("torrents")
}

fn parse_host_list(
    env_raw: Option<String>,
    file_list: Option<Vec<String>>,
    defaults: &[&str],
) -> Vec<String> {
    if let Some(raw) = env_raw {
        let parsed: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(hosts) = file_list {
        let parsed: Vec<String> = hosts
            .into_iter()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    defaults.iter().map(|s| (*s).to_string()).collect()
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().and_then(|v| {
        let t = v.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    })
}

fn parse_env_u16(name: &'static str) -> Result<Option<u16>, ConfigError> {
    match env_non_empty(name) {
        Some(v) => v.parse::<u16>().map(Some).map_err(|_| ConfigError::InvalidValue(name, v)),
        None => Ok(None),
    }
}

fn parse_env_usize(name: &'static str) -> Result<Option<usize>, ConfigError> {
    match env_non_empty(name) {
        Some(v) => v.parse::<usize>().map(Some).map_err(|_| ConfigError::InvalidValue(name, v)),
        None => Ok(None),
    }
}

fn parse_env_u64(name: &'static str) -> Result<Option<u64>, ConfigError> {
    match env_non_empty(name) {
        Some(v) => v.parse::<u64>().map(Some).map_err(|_| ConfigError::InvalidValue(name, v)),
        None => Ok(None),
    }
}

fn parse_env_f64(name: &'static str) -> Result<Option<f64>, ConfigError> {
    match env_non_empty(name) {
        Some(v) => v.parse::<f64>().map(Some).map_err(|_| ConfigError::InvalidValue(name, v)),
        None => Ok(None),
    }
}

fn parse_env_bool(name: &'static str) -> Result<Option<bool>, ConfigError> {
    match env_non_empty(name) {
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" => Ok(Some(false)),
            _ => Err(ConfigError::InvalidValue(name, v)),
        },
        None => Ok(None),
    }
}
