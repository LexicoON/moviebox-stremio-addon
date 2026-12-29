use crate::cache::CacheStore;
use crate::config::AppConfig;
use crate::providers::cinemeta::StremioContentId;
use crate::providers::ranking::{StremioStream, StremioSubtitle};
use crate::providers::ProviderHub;
use crate::proxy::{cors_preflight_response, infer_public_base, ProxyManager};
use crate::security::{constant_time_secret_eq, sanitize_path_for_log, TokenKind};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tower_http::cors::{Any, CorsLayer};
use tracing::{info, warn};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub cache: Arc<CacheStore>,
    pub hub: Arc<ProviderHub>,
    pub proxy: Arc<ProxyManager>,
    /// Watch state from Nuvio tracking events (player/library).
    pub watch: Arc<crate::watch::WatchTracker>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioManifest {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub resources: Vec<serde_json::Value>,
    pub types: Vec<String>,
    pub id_prefixes: Vec<String>,
    pub catalogs: Vec<serde_json::Value>,
    pub behavior_hints: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StreamsResponse {
    pub streams: Vec<StremioStream>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SubtitlesResponse {
    pub subtitles: Vec<StremioSubtitle>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::HEAD, Method::OPTIONS])
        .allow_headers(Any)
        .allow_private_network(true)
        .expose_headers([
            header::CONTENT_LENGTH,
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
        ]);

    let log_state = Arc::clone(&state);

    Router::new()
        .route("/{secret}/manifest.json", get(get_manifest))
        .route("/{secret}/stream/{media_type}/{id}", get(get_streams))
        .route("/{secret}/meta/{media_type}/{id}", get(get_meta))
        .route("/{secret}/subtitles/{media_type}/{id}", get(get_subtitles))
        .route(
            "/{secret}/subtitles/{media_type}/{id}/{extra}",
            get(get_subtitles_with_extra),
        )
        .route(
            "/{secret}/player/{media_type}/{id}/{extra}",
            get(player_event_handler),
        )
        .route(
            "/{secret}/library/{media_type}/{id}/{extra}",
            get(library_event_handler),
        )
        .route("/{secret}/health", get(get_health))
        .route(
            "/play/{token}",
            get(play_handler)
                .head(play_handler)
                .options(|| async { cors_preflight_response() }),
        )
        .route(
            "/sub/{token}",
            get(sub_handler).options(|| async { cors_preflight_response() }),
        )
        .route(
            "/dash/{token}",
            get(dash_root_handler).options(|| async { cors_preflight_response() }),
        )
        .route(
            "/dash/{token}/{*subpath}",
            get(dash_subpath_handler).options(|| async { cors_preflight_response() }),
        )
        .route(
            "/hls/{token}",
            get(hls_handler)
                .head(hls_handler)
                .options(|| async { cors_preflight_response() }),
        )
        .fallback(not_found_handler)
        .layer(middleware::from_fn_with_state(log_state, sanitized_access_log))
        .layer(cors)
        .with_state(state)
}

async fn sanitized_access_log(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let safe_path = sanitize_path_for_log(req.uri().path(), &state.config.secret_key);
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let elapsed_ms = start.elapsed().as_millis();
    info!("{method} {safe_path} -> {status} ({elapsed_ms}ms)");
    resp
}

fn verify_secret_path(provided: &str, state: &AppState) -> Result<(), StatusCode> {
    if constant_time_secret_eq(provided, &state.config.secret_key) {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn not_found_handler() -> StatusCode {
    StatusCode::NOT_FOUND
}

async fn get_manifest(
    State(state): State<Arc<AppState>>,
    Path(secret): Path<String>,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let manifest = StremioManifest {
        id: "org.personal.moviebox.stremio".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        name: "MovieBox Private Debrid".to_string(),
        description: "⚡ Fast private addon | Sub-second cached lookups | Auto-failover bingeGroup | Smarter cache cleanup from Nuvio playback/library events (state stays on this server) | USS subtitle sync"
            .to_string(),
        resources: vec![
            serde_json::json!("stream"),
            serde_json::json!("subtitles"),
            serde_json::json!("meta"),
            serde_json::json!({ "name": "player", "types": ["movie", "series"], "idPrefixes": ["tt"] }),
            serde_json::json!({ "name": "library", "types": ["movie", "series"], "idPrefixes": ["tt"] }),
        ],
        types: vec!["movie".to_string(), "series".to_string()],
        id_prefixes: vec!["tt".to_string()],
        catalogs: vec![],
        behavior_hints: serde_json::json!({
            "configurable": false,
            "configurationRequired": false
        }),
    };
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")],
        Json(manifest),
    )
        .into_response())
}

/// Metadata fallback: proxies Cinemeta `meta` (IMDb ids only) with a 6h kv cache so Nuvio still
/// has title/episode metadata for anime & other titles even if its usual meta addon fails.
async fn get_meta(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, raw_id)): Path<(String, String, String)>,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let id = raw_id.trim_end_matches(".json").to_string();
    if !id.starts_with("tt") || (media_type != "movie" && media_type != "series") {
        return Err(StatusCode::NOT_FOUND);
    }
    // v2 key: enriched Cinemeta+TMDB payload.
    let key = format!("meta2:{media_type}:{id}");
    if let Some(raw) = state.cache.get_kv(&key) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            return Ok(Json(v).into_response());
        }
    }
    match crate::meta::fetch_enriched_meta(
        &state.hub.api_client,
        state.config.tmdb_api_key.as_deref(),
        state.config.tmdb_access_token.as_deref(),
        &media_type,
        &id,
    )
    .await
    {
        Some(meta) => {
            let resp = serde_json::json!({ "meta": meta });
            if let Ok(text) = serde_json::to_string(&resp) {
                state.cache.put_kv(&key, &text, 6 * 3600);
            }
            Ok(Json(resp).into_response())
        }
        None => Ok((StatusCode::NOT_FOUND, Json(serde_json::json!({ "meta": null }))).into_response()),
    }
}

async fn get_streams(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, raw_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let Ok(content) = StremioContentId::parse(&media_type, &raw_id) else {
        return Ok(Json(StreamsResponse { streams: vec![] }).into_response());
    };
    let base_url = infer_public_base(&headers, state.config.public_base_url.as_deref());
    match state.hub.resolve_streams_with_top_target(&content, &base_url).await {
        Ok((streams, _cache_hit, top_target_id)) => {
            if state.config.prewarm_top_stream && !state.config.direct_link_mode {
                if let Some(tid) = top_target_id {
                    let proxy = Arc::clone(&state.proxy);
                    tokio::spawn(async move {
                        proxy.prewarm_target_id(&tid).await;
                    });
                }
            }
            let cache_control = if streams.is_empty() {
                "no-store"
            } else {
                "public, max-age=300, stale-while-revalidate=900"
            };
            Ok((
                StatusCode::OK,
                [(header::CACHE_CONTROL, cache_control)],
                Json(StreamsResponse { streams }),
            )
                .into_response())
        }
        Err(e) => {
            warn!("Stream lookup failed for {}: {e}", content.cache_key());
            Ok(Json(StreamsResponse { streams: vec![] }).into_response())
        }
    }
}

async fn get_subtitles(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, raw_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    resolve_subtitles_inner(&state, &media_type, &raw_id, &headers, None).await
}

async fn get_subtitles_with_extra(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, raw_id, extra)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    resolve_subtitles_inner(&state, &media_type, &raw_id, &headers, Some(&extra)).await
}

async fn resolve_subtitles_inner(
    state: &AppState,
    media_type: &str,
    raw_id: &str,
    headers: &HeaderMap,
    extra: Option<&str>,
) -> Result<Response, StatusCode> {
    let Ok(content) = StremioContentId::parse(media_type, raw_id) else {
        return Ok(Json(SubtitlesResponse { subtitles: vec![] }).into_response());
    };
    let base_url = infer_public_base(headers, state.config.public_base_url.as_deref());
    let video_key = content.cache_key();
    // Our own subtitles and USS are resolved concurrently to stay inside Nuvio's 10s budget.
    let (uss_subs, hub_res) = tokio::join!(
        fetch_uss_subtitles(state, media_type, &video_key, extra),
        state.hub.resolve_subtitles_for_stremio(&content, &base_url),
    );
    let mut merged: Vec<serde_json::Value> = Vec::new();
    // USS (synced/aligned) first, then our provider subtitles as fallback.
    merged.extend(uss_subs);
    if let Ok(subs) = hub_res {
        for sub in subs {
            merged.push(serde_json::json!({
                "id": sub.id,
                "url": sub.url,
                "lang": sub.lang,
                "label": format!("{} · addon (sin verificar)", subtitle_lang_label(&sub.lang)),
            }));
        }
    }
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "public, max-age=300")],
        Json(serde_json::json!({ "subtitles": merged })),
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// USS (Ultimate Smart Subs) integration: subtitles proxy + player event forward
// ---------------------------------------------------------------------------

fn subtitle_lang_label(code: &str) -> &'static str {
    let c = code.to_ascii_lowercase();
    match c.as_str() {
        "spa" | "es" | "esp" => "Español",
        "eng" | "en" => "English",
        "por" | "pt" => "Português",
        "fra" | "fr" => "Français",
        _ => "Subtítulo",
    }
}

fn uss_api_base(state: &AppState) -> Option<String> {
    let raw = state.config.uss_url.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let trimmed = raw.trim_end_matches('/');
    let base = trimmed.strip_suffix("/manifest.json").unwrap_or(trimmed);
    Some(base.to_string())
}

/// Percent-encode a path/query fragment. When `keep_separators` is true the characters that
/// Nuvio uses to separate extras (`&`, `=`, `,`, ...) are preserved.
fn pct_encode(s: &str, keep_separators: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (keep_separators && matches!(b, b'&' | b'=' | b',' | b':' | b';' | b'+' | b'(' | b')' | b'!' | b'*' | b'$' | b'\'' | b'@'));
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_event_extra(extra: &str) -> std::collections::HashMap<String, String> {
    let cleaned = extra.trim_end_matches(".json");
    cleaned
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn hash_key(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}

async fn fetch_uss_subtitles(
    state: &AppState,
    media_type: &str,
    video_key: &str,
    extra: Option<&str>,
) -> Vec<serde_json::Value> {
    let Some(base) = uss_api_base(state) else {
        return Vec::new();
    };
    let extra_clean = extra.map(|e| e.trim_end_matches(".json")).filter(|e| !e.is_empty());
    let cache_key = format!("uss:subs:{}:{}:{}", media_type, video_key, hash_key(extra_clean.unwrap_or("")));
    if let Some(raw) = state.cache.get_kv(&cache_key) {
        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) {
            return arr;
        }
    }
    let id_enc = pct_encode(video_key, false);
    let url = match extra_clean {
        Some(e) => format!("{base}/subtitles/{media_type}/{id_enc}/{}.json", pct_encode(e, true)),
        None => format!("{base}/subtitles/{media_type}/{id_enc}.json"),
    };
    let req = state
        .hub
        .api_client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(std::time::Duration::from_secs(6))
        .send();
    match tokio::time::timeout(std::time::Duration::from_secs(7), req).await {
        Ok(Ok(resp)) if resp.status().is_success() => {
            if let Ok(text) = resp.text().await {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(arr) = v.get("subtitles").and_then(|x| x.as_array()) {
                        let arr = arr.clone();
                        if let Ok(serialized) = serde_json::to_string(&arr) {
                            state.cache.put_kv(&cache_key, &serialized, 600);
                        }
                        return arr;
                    }
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

async fn forward_player_to_uss(state: &AppState, media_type: &str, id: &str, action: &str, cur_ms: u64, dur_ms: u64) {
    let Some(base) = uss_api_base(state) else {
        return;
    };
    let url = format!(
        "{base}/player/{}/{}/action={}&currentTime={}&duration={}.json",
        pct_encode(media_type, true),
        pct_encode(id, false),
        pct_encode(action, true),
        cur_ms,
        dur_ms
    );
    let req = state
        .hub
        .api_client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(std::time::Duration::from_secs(5))
        .send();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(6), req).await;
}

fn apply_purge(state: &AppState, media_type: &str, video_id: &str, ctx: &str, now: u64) {
    use crate::watch::{PurgeScope, WatchTracker};
    let Some(scope) = state.watch.decide_purge(media_type, video_id, ctx, now) else {
        return;
    };
    match scope {
        PurgeScope::Video => {
            state.cache.purge_streams_matching(video_id, None);
            info!("watch: cache purgada para {video_id} ({ctx})");
        }
        PurgeScope::Series => {
            let title = WatchTracker::title_of(media_type, video_id);
            let prefix = format!("{title}:");
            state.cache.purge_streams_matching(&title, Some(&prefix));
            info!("watch: cache purgada para la serie {title} ({ctx})");
        }
    }
}

async fn player_event_handler(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, id, extra)): Path<(String, String, String, String)>,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let params = parse_event_extra(&extra);
    let action = params.get("action").cloned().unwrap_or_else(|| "start".to_string());
    let cur_ms = params.get("currentTime").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0).max(0.0) as u64;
    let dur_ms = params.get("duration").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0).max(0.0) as u64;
    let now = crate::security::now_unix_secs();
    state.watch.on_player(&media_type, &id, &action, cur_ms, dur_ms, now);
    // Torrent pre-fetch around the position Nuvio reports on pause/seek: resuming or small jumps
    // then start from local disk instead of waiting on peers.
    if dur_ms > 0 && cur_ms > 0 && matches!(action.as_str(), "pause" | "start") {
        state.proxy.prefetch_torrent_at(&id, cur_ms, dur_ms);
    }
    // Prewarm the next episode once playback passes 80%.
    if media_type == "series"
        && dur_ms > 0
        && cur_ms.saturating_mul(10) >= dur_ms.saturating_mul(8)
        && state.watch.take_prewarm_slot(&id, now)
    {
        if let Ok(content) = StremioContentId::parse(&media_type, &id) {
            if let Some(next) = content.next_episode() {
                state.hub.trigger_next_episode_prewarm(next);
            }
        }
    }
    if action == "stop" {
        apply_purge(&state, &media_type, &id, "stop", now);
    }
    forward_player_to_uss(&state, &media_type, &id, &action, cur_ms, dur_ms).await;
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], Json(serde_json::json!({}))).into_response())
}

async fn library_event_handler(
    State(state): State<Arc<AppState>>,
    Path((secret, media_type, id, extra)): Path<(String, String, String, String)>,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let params = parse_event_extra(&extra);
    let action = params.get("action").cloned().unwrap_or_default();
    let video_ids: Vec<String> = params
        .get("videoId")
        .map(|v| v.split(',').filter(|s| !s.is_empty()).map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();
    let now = crate::security::now_unix_secs();
    state.watch.on_library(&media_type, &id, &action, &video_ids, now);
    match action.as_str() {
        "libraryRemove" => apply_purge(&state, &media_type, &id, "libraryRemove", now),
        "watched" => {
            if video_ids.is_empty() {
                apply_purge(&state, &media_type, &id, "watched", now);
            } else {
                for vid in &video_ids {
                    apply_purge(&state, "series", vid, "watched", now);
                }
            }
        }
        _ => {}
    }
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], Json(serde_json::json!({}))).into_response())
}

async fn get_health(
    State(state): State<Arc<AppState>>,
    Path(secret): Path<String>,
) -> Result<Response, StatusCode> {
    verify_secret_path(&secret, &state)?;
    let map_hosts = |metrics: Vec<crate::host_pool::HostMetrics>| -> Vec<serde_json::Value> {
        metrics
            .into_iter()
            .map(|m| {
                serde_json::json!({
                    "host": m.base_url,
                    "ewmaMs": m.ewma_ms.round(),
                    "successes": m.successes,
                    "failures": m.failures,
                    "cooling": m.cooldown_until.is_some()
                })
            })
            .collect()
    };
    let mb_hosts = map_hosts(state.hub.moviebox.host_metrics());
    let fkh_hosts = map_hosts(state.hub.fourkhdhub.host_metrics());
    let aniwatch_hosts = map_hosts(state.hub.aniwatch.host_metrics());
    let consumet_hosts = map_hosts(state.hub.consumet.host_metrics());
    let providers = state.hub.metrics.snapshot_providers();
    let proxy_hosts = state.proxy.metrics.snapshot_proxy_hosts();
    let phone = crate::phone::snapshot().await;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "phone": phone,
        "directLinkMode": state.config.direct_link_mode,
        "remoteConfig": state.hub.remote_config.snapshot(),
        "activeSessions": state.proxy.active_session_count(),
        "torrent": state.proxy.torrent_snapshot(),
        "hlsMaxConcurrentSegs": state.config.hls_max_concurrent_segs,
        "hlsAvailablePermits": state.proxy.hls_available_permits(),
        "softGraceMs": state.config.soft_grace_ms,
        "providerCooldownSecs": state.config.provider_cooldown_secs,
        "providers": providers,
        "proxyHosts": proxy_hosts,
        "movieboxHosts": mb_hosts,
        "fourkhdhubHosts": fkh_hosts,
        "aniwatchHosts": aniwatch_hosts,
        "consumetHosts": consumet_hosts,
        "watch": state.watch.snapshot(),
    }))
    .into_response())
}

async fn play_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    if method == Method::GET {
        if let Ok(claims) = state.hub.signer.verify(&token, TokenKind::Play) {
            if let Some(target) = state.cache.get_target(&claims.target_id) {
                if let (Some(imdb), Some(s), Some(e)) = (target.media_key, target.season, target.episode) {
                    let next = StremioContentId {
                        media_type: "series".to_string(),
                        imdb_id: imdb,
                        season: Some(s),
                        episode: Some(e + 1),
                    };
                    state.hub.trigger_next_episode_prewarm(next);
                }
            }
        }
    }
    let public_base = infer_public_base(&headers, state.config.public_base_url.as_deref());
    state
        .proxy
        .handle_play(method, &token, &headers, &public_base)
        .await
}

async fn sub_handler(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Response {
    state.proxy.handle_subtitle(&token).await
}

async fn dash_root_handler(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    state.proxy.handle_dash_asset(&token, None, &headers).await
}

async fn dash_subpath_handler(
    State(state): State<Arc<AppState>>,
    Path((token, subpath)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    state
        .proxy
        .handle_dash_asset(&token, Some(&subpath), &headers)
        .await
}

async fn hls_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    let public_base = infer_public_base(&headers, state.config.public_base_url.as_deref());
    state
        .proxy
        .handle_hls_asset(method, &token, &headers, &public_base)
        .await
}
