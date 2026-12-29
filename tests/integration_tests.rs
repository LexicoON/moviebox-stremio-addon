use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine};
use http_body_util::BodyExt;
use moviebox_stremio_addon::cache::{CacheStore, ResolvedStream};
use moviebox_stremio_addon::config::AppConfig;
use moviebox_stremio_addon::host_pool::HostPool;
use moviebox_stremio_addon::metrics::ProviderMetrics;
use moviebox_stremio_addon::providers::dramachi::{
    extract_leading_season_number, extract_season_rips, parse_episode_number, parse_stream_url,
    thumb_url,
};
use moviebox_stremio_addon::providers::fourkhdhub::{
    decode_greenmotors, extract_greenmotors_payload, normalize_mirror_url, rank_cdn_host,
    rot13_inplace, validate_playback_url,
};
use moviebox_stremio_addon::providers::moviebox::{
    hmac_md5_bytes, is_deprecated_placeholder, md5_hex, resolve_dash_manifest_from_cookie,
    sign_request,
};
use moviebox_stremio_addon::providers::ranking::{
    filter_preferred_hindi_streams, rank_streams, score_stream_for_webos,
};
use moviebox_stremio_addon::providers::ProviderHub;
use moviebox_stremio_addon::proxy::{parse_http_range, ProxyManager};
use moviebox_stremio_addon::security::{
    now_unix_secs, sanitize_path_for_log, sanitize_url_for_log, TokenKind, TokenSigner,
};
use moviebox_stremio_addon::server::{build_router, AppState};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

fn test_db_path(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("mb_addon_test_{name}_{}.db", rand::random::<u64>()));
    p
}

fn build_test_app(secret: &str, mut cfg_mut: impl FnMut(&mut AppConfig)) -> (Router, Arc<AppState>, std::path::PathBuf) {
    let db_path = test_db_path("app");
    let mut cfg = AppConfig::for_test(secret, db_path.clone());
    cfg_mut(&mut cfg);
    let config = Arc::new(cfg);
    let cache = Arc::new(CacheStore::open(&config.sqlite_path).unwrap());
    let signer = TokenSigner::new(&config.secret_key, config.stream_signing_secret.as_deref());
    let api_client = HostPool::build_api_client();
    let stream_client = HostPool::build_stream_client();
    let metrics = Arc::new(ProviderMetrics::new(config.provider_cooldown_secs));
    let hub = Arc::new(ProviderHub::new_with_metrics(
        Arc::clone(&config),
        Arc::clone(&cache),
        signer.clone(),
        api_client.clone(),
        Arc::clone(&metrics),
    ));
    let proxy = ProxyManager::new_with_clients(
        Arc::clone(&config),
        Arc::clone(&cache),
        signer,
        stream_client,
        api_client,
        metrics,
    );
    let state = Arc::new(AppState {
        config,
        cache,
        hub,
        proxy,
        watch: Arc::new(moviebox_stremio_addon::watch::WatchTracker::new()),
    });
    let router = build_router(Arc::clone(&state));
    (router, state, db_path)
}

#[test]
fn test_moviebox_signing_and_dash_vectors() {
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        hex::encode(hmac_md5_bytes(b"Jefe", b"what do ya want for nothing?")),
        "750c783e6ab0b503eaa86e310a5db738"
    );

    let ts = 1_734_000_000_123u64;
    let body = r#"{"keyword":"Jawan","page":1,"perPage":15,"subjectType":0}"#;
    let h1 = sign_request(
        "post",
        "/wefeed-mobile-bff/subject-api/search/v2?z=9&a=1",
        Some(body),
        ts,
        42,
        "0123456789abcdef0123456789abcdef",
        "11111111-2222-3333-4444-555555555555",
    );
    let expected_tok = format!("1734000000123,{}", md5_hex(b"3210000004371"));
    assert_eq!(h1.x_client_token, expected_tok);
    assert!(h1.x_client_build.starts_with("173400000012300042."));
    assert_eq!(h1.x_client_build.len(), 19 + 32);
    assert!(h1.x_client_info.contains(r#""package_name":"com.community.oneroom""#));
    assert!(h1.x_client_info.contains(&h1.x_client_build));
    assert!(h1.x_tr_signature.starts_with("1734000000123|2|"));
    assert_eq!(h1.x_tr_signature.len(), 16 + 24);

    let h2 = sign_request(
        "POST",
        "/wefeed-mobile-bff/subject-api/search/v2?a=1&z=9",
        Some(body),
        ts,
        42,
        "0123456789abcdef0123456789abcdef",
        "11111111-2222-3333-4444-555555555555",
    );
    assert_eq!(h1.x_tr_signature, h2.x_tr_signature);

    // CloudFront-Policy DASH extraction
    let policy_json = r#"{"Statement":[{"Resource":"https://cdn.example.com/media/12345/dash/*"}]}"#;
    let policy_b64 = B64_STD.encode(policy_json.as_bytes());
    let cookie = format!("CloudFront-Policy={policy_b64}; CloudFront-Key-Pair-Id=K123");
    assert_eq!(
        resolve_dash_manifest_from_cookie(&cookie).as_deref(),
        Some("https://cdn.example.com/media/12345/dash/index.mpd")
    );

    assert!(is_deprecated_placeholder("https://cdn.aoneroom.com/notice.mp4"));
    assert!(is_deprecated_placeholder("https://macdn.aoneroom.com/v1/other/clip.mp4"));
    assert!(is_deprecated_placeholder("https://cdn.aoneroom.com/1c7de0bd3393702d9191801f15f88f8d.mp4"));
    assert!(!is_deprecated_placeholder("https://cdn.aoneroom.com/movies/real_1080p.mp4"));
}

#[test]
fn test_dramachi_4khdhub_and_ssrf_guard() {
    assert_eq!(
        thumb_url("poster_42.jpg"),
        "https://static.nodeobjects.com/thumbnail/poster_42.jpg"
    );
    let gf: Value = serde_json::json!({
        "hostInfo": { "host": "cdn7.nodeobjects.com" },
        "fileInfo": [{ "url": "videos/hindi_ep1.mp4" }]
    });
    assert_eq!(
        parse_stream_url(&gf).as_deref(),
        Some("https://cdn7.nodeobjects.com/cdn/videos/hindi_ep1.mp4")
    );

    // 5-stage GreenMotors payload
    let target = "https://hubcloud.dad/drive/abc123xyz";
    let b0 = B64_STD.encode(target.as_bytes());
    let json = format!(r#"{{"o":"{b0}"}}"#);
    let mut b1 = B64_STD.encode(json.as_bytes());
    rot13_inplace(&mut b1);
    let b2 = B64_STD.encode(b1.as_bytes());
    let payload = B64_STD.encode(b2.as_bytes());
    let html = format!("<script>s('o','{payload}',180*1000);</script>");
    assert_eq!(extract_greenmotors_payload(&html).as_deref(), Some(payload.as_str()));
    assert_eq!(decode_greenmotors(&payload).as_deref(), Some(target));

    let seasons_json: Value = serde_json::json!({
        "seasons": {
            "Season 01": {
                "versions": [
                    { "version_name": "Original", "rip": "Season 01", "audio_languages": [] },
                    { "version_name": "Dub", "rip": "Season 01 DUB", "audio_languages": ["Hindi"] }
                ]
            },
            "Season 04": {
                "versions": [
                    { "version_name": "Original", "rip": "Season 04", "audio_languages": [] }
                ]
            }
        }
    });
    assert_eq!(extract_leading_season_number("Season 04"), Some(4));
    assert_eq!(parse_episode_number("Attack on Titan S01E25"), Some(25));
    let rips = extract_season_rips(&seasons_json, Some(1));
    assert_eq!(rips.len(), 2);
    assert_eq!(rips[0].rip, "Season 01");
    assert_eq!(rips[1].rip, "Season 01 DUB");
    assert!(rips[1].is_hindi);

    assert_eq!(
        normalize_mirror_url("https://pixeldrain.dev/u/AbCdEf12").as_deref(),
        Some("https://pixeldrain.dev/api/file/AbCdEf12?download")
    );
    let pages_u = B64_STD.encode(b"https://pub.r2.dev/movie_hindi.mkv");
    assert_eq!(
        normalize_mirror_url(&format!("https://mirror.pages.dev/go?u={pages_u}")).as_deref(),
        Some("https://pub.r2.dev/movie_hindi.mkv")
    );

    assert!(validate_playback_url("https://pixel.hubcloud.foo/video.mkv"));
    assert!(!validate_playback_url("http://pixel.hubcloud.foo/video.mkv"));
    assert!(!validate_playback_url("https://localhost/secret"));
    assert!(!validate_playback_url("https://192.168.1.37/tv"));
    assert!(!validate_playback_url("https://172.16.50.7/internal"));
    assert!(!validate_playback_url("https://[::1]/loopback"));
    assert!(!validate_playback_url("https://cdn.example.com/archive.zip"));
    // `.zip` as a hostname TLD must remain allowed (Vimeos CDN): only .zip *files* are blocked.
    assert!(validate_playback_url("https://p3.vimeos.zip/hls2/x/master.m3u8?t=1"));
    assert!(!validate_playback_url("https://cdn.example.com/files/video.zip?x=1"));
    assert!(!validate_playback_url("https://cdn.example.com/login.php"));
    assert!(
        rank_cdn_host("https://pixel.hubcloud.dad/x")
            > rank_cdn_host("https://pixeldrain.dev/api/file/x")
    );
}

#[test]
fn test_global_english_first_ranking_and_subtitle_sorting() {
    use moviebox_stremio_addon::providers::ranking::{
        classify_audio_tier, sort_subtitles_english_first, AudioTier, StremioSubtitle,
    };

    let pref = vec!["en".to_string(), "original".to_string()];
    let mk = |provider: &str, audio_language: &str, is_hindi: bool, is_dual: bool, height: u32, codec: &str| {
        ResolvedStream {
            provider: provider.to_string(),
            url: format!("https://cdn.example.com/{provider}_{audio_language}.mp4"),
            format: "MP4".to_string(),
            codec: codec.to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: audio_language.to_string(),
            is_hindi,
            is_dual_audio: is_dual,
            height,
            file_size: Some(1_500_000_000),
            filename: None,
            referer: None,
            origin: None,
            user_agent: None,
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls: false,
            is_torrent: false,
            cdn_rank: 95,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            }
    };

    let s_en = mk("MovieBox", "English", false, false, 1080, "H.264");
    let s_dual_en = mk("Kari-MovySX", "English + Hindi Dual Audio", true, true, 1080, "H.264");
    let s_ja = mk("Dramachi", "Japanese", false, false, 1080, "H.264");
    let s_unknown = mk("OllyEmbed", "Unknown", false, false, 1080, "H.264");
    let s_hindi_only = mk("MovieBox", "Hindi", true, false, 2160, "H.264");
    let s_tamil_only = mk("MovieBox", "Tamil", false, false, 2160, "H.264");

    assert_eq!(classify_audio_tier(&s_en), AudioTier::English);
    assert_eq!(classify_audio_tier(&s_dual_en), AudioTier::English);
    assert_eq!(classify_audio_tier(&s_ja), AudioTier::Original);
    assert_eq!(classify_audio_tier(&s_unknown), AudioTier::Unknown);
    assert_eq!(classify_audio_tier(&s_hindi_only), AudioTier::BannedRegional);
    assert_eq!(classify_audio_tier(&s_tamil_only), AudioTier::BannedRegional);

    let sc_dual_en = score_stream_for_webos(&s_dual_en, &pref);
    let sc_en = score_stream_for_webos(&s_en, &pref);
    let sc_ja = score_stream_for_webos(&s_ja, &pref);
    let sc_unk = score_stream_for_webos(&s_unknown, &pref);
    let sc_hi = score_stream_for_webos(&s_hindi_only, &pref);

    assert!(sc_dual_en > sc_en);
    assert!(sc_en > sc_ja);
    assert!(sc_ja > sc_unk);
    assert!(sc_unk > sc_hi);

    let ranked = rank_streams(
        vec![s_hindi_only.clone(), s_unknown.clone(), s_ja.clone(), s_en.clone(), s_dual_en.clone()],
        &pref,
    );
    assert_eq!(classify_audio_tier(&ranked[0]), AudioTier::English);
    assert_eq!(classify_audio_tier(&ranked[1]), AudioTier::English);
    assert_eq!(classify_audio_tier(&ranked[2]), AudioTier::Original);
    assert_eq!(classify_audio_tier(&ranked[3]), AudioTier::Unknown);
    assert_eq!(classify_audio_tier(&ranked[4]), AudioTier::BannedRegional);

    // Global mode strips banned regional-only streams when English/Original exist
    let filtered = filter_preferred_hindi_streams(ranked, false);
    assert_eq!(filtered.len(), 4);
    assert!(filtered.iter().all(|s| classify_audio_tier(s) != AudioTier::BannedRegional));

    // When only regional exists, fallback gracefully so playback still works
    assert_eq!(filter_preferred_hindi_streams(vec![s_hindi_only], false).len(), 1);

    // Global subtitles keep all languages but push English to index 0
    let sorted_subs = sort_subtitles_english_first(vec![
        StremioSubtitle { id: "1".into(), url: "https://x/es.vtt".into(), lang: "es".into() },
        StremioSubtitle { id: "2".into(), url: "https://x/fr.vtt".into(), lang: "fr".into() },
        StremioSubtitle { id: "3".into(), url: "https://x/en.vtt".into(), lang: "eng".into() },
    ]);
    assert_eq!(sorted_subs.len(), 3);
    assert_eq!(sorted_subs[0].lang, "eng");
}

#[test]
fn test_log_redaction_and_range_parser() {
    let secret = "super_secret_path_token_12345";
    assert_eq!(
        sanitize_path_for_log(&format!("/{secret}/manifest.json"), secret),
        "/[SECRET]/manifest.json"
    );
    assert_eq!(
        sanitize_path_for_log("/play/eyJmb28iOiJiYXIifQ.sig123", secret),
        "/play/[TOKEN]"
    );
    assert_eq!(
        sanitize_url_for_log("https://cdn.example.com/private/movie.mp4?Policy=abc&Signature=xyz"),
        "https://cdn.example.com/<redacted>"
    );

    assert_eq!(parse_http_range(Some("bytes=0-99"), 1000), Ok(Some((0, 99))));
    assert_eq!(parse_http_range(Some("bytes=900-"), 1000), Ok(Some((900, 999))));
    assert_eq!(parse_http_range(Some("bytes=-100"), 1000), Ok(Some((900, 999))));
    assert_eq!(parse_http_range(Some("bytes=1000-1050"), 1000), Err(()));
}

#[tokio::test]
async fn test_stremio_manifest_auth_caching_prewarm_and_cors() {
    let cinemeta_hits = Arc::new(AtomicUsize::new(0));
    let mb_hits = Arc::new(AtomicUsize::new(0));

    let cm_hits = Arc::clone(&cinemeta_hits);
    let mb_hits_c = Arc::clone(&mb_hits);

    let mock_app = Router::new()
        .route(
            "/meta/series/tt9999999.json",
            get(move || {
                let cm_hits = Arc::clone(&cm_hits);
                async move {
                    cm_hits.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "meta": {
                            "name": "Sacred Test Show",
                            "releaseInfo": "2024",
                            "videos": [
                                { "season": 1, "episode": 1, "title": "Ep 1" },
                                { "season": 1, "episode": 2, "title": "Ep 2" }
                            ]
                        }
                    }))
                }
            }),
        )
        .route(
            "/wefeed-mobile-bff/user-api/visitor-login",
            post(|| async { Json(serde_json::json!({ "data": { "token": "jwt_mock_123" } })) }),
        )
        .route(
            "/wefeed-mobile-bff/subject-api/search/v2",
            post(|headers: HeaderMap| async move {
                assert!(headers.contains_key("x-tr-signature"));
                assert!(headers.contains_key("x-client-token"));
                assert!(headers.contains_key("x-client-build"));
                assert!(headers.contains_key("x-client-info"));
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer jwt_mock_123")
                );
                Json(serde_json::json!({
                    "data": {
                        "items": [{
                            "subjectId": "sub_orig_100",
                            "title": "Sacred Test Show",
                            "releaseDate": "2024-05-01",
                            "subjectType": 2
                        }]
                    }
                }))
            }),
        )
        .route(
            "/wefeed-mobile-bff/subject-api/get",
            get(|| async {
                Json(serde_json::json!({
                    "data": {
                        "subject": {
                            "subjectId": "sub_orig_100",
                            "dubs": [
                                { "subjectId": "sub_hindi_200", "lanName": "Hindi" }
                            ]
                        }
                    }
                }))
            }),
        )
        .route(
            "/wefeed-mobile-bff/subject-api/play-info/v2",
            get(move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let mb_hits_c = Arc::clone(&mb_hits_c);
                async move {
                    mb_hits_c.fetch_add(1, Ordering::SeqCst);
                    let sid = q.get("subjectId").map(|s| s.as_str()).unwrap_or("");
                    let ep = q.get("ep").map(|s| s.as_str()).unwrap_or("1");
                    let (url, res, size) = if sid == "sub_hindi_200" {
                        (format!("https://cdn.example.com/hindi_ep{ep}_1080p.mp4"), 1080, 1_500_000_000u64)
                    } else {
                        (format!("https://cdn.example.com/orig_ep{ep}_720p.mp4"), 720, 800_000_000u64)
                    };
                    Json(serde_json::json!({
                        "data": {
                            "streams": [{
                                "id": format!("res_{sid}_{ep}"),
                                "url": url,
                                "resolutions": res,
                                "size": size,
                                "format": "MP4",
                                "codecName": "H.264",
                                "audioCodec": "AAC",
                                "signCookie": "CloudFront-Signature=abc"
                            }],
                            "captions": [{
                                "url": format!("https://cdn.example.com/sub_{ep}_en.srt"),
                                "lan": "eng",
                                "lanName": "English"
                            }]
                        }
                    }))
                }
            }),
        )
        .route(
            "/wefeed-mobile-bff/subject-api/resource/v2",
            get(|| async { Json(serde_json::json!({ "data": { "streams": [] } })) }),
        )
        .route(
            "/wefeed-mobile-bff/subject-api/get-ext-captions",
            get(|| async { Json(serde_json::json!({ "data": { "list": [] } })) }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let srv_handle = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let secret = "my_private_high_entropy_secret_key_999";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.cinemeta_base_url = mock_base.clone();
        cfg.moviebox_hosts = vec![mock_base.clone()];
        cfg.enable_dramachi = false;
        cfg.enable_fourkhdhub = false;
    });

    // 1. Unauthenticated / wrong secret requests rejected with 404
    let r_unauth = router
        .clone()
        .oneshot(Request::builder().uri("/manifest.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::NOT_FOUND);

    let r_bad_sec = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/wrong_secret_key/manifest.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bad_sec.status(), StatusCode::NOT_FOUND);

    // 2. Authenticated manifest.json returns valid Stremio schema + CORS
    let r_man = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/manifest.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_man.status(), StatusCode::OK);
    assert_eq!(
        r_man.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(
        r_man.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-cache, no-store, must-revalidate")
    );
    let man_body = r_man.into_body().collect().await.unwrap().to_bytes();
    let man_json: Value = serde_json::from_slice(&man_body).unwrap();
    assert_eq!(man_json["id"], "org.personal.moviebox.stremio");
    assert!(man_json["description"].as_str().unwrap().contains("Fast private addon"));
    assert_eq!(
        man_json["resources"],
        serde_json::json!([
            "stream",
            "subtitles",
            "meta",
            { "name": "player", "types": ["movie", "series"], "idPrefixes": ["tt"] },
            { "name": "library", "types": ["movie", "series"], "idPrefixes": ["tt"] }
        ])
    );
    assert_eq!(man_json["types"], serde_json::json!(["movie", "series"]));
    assert_eq!(man_json["idPrefixes"], serde_json::json!(["tt"]));

    // 3. Stream lookup resolves Original (720p) over banned regional-only Hindi and emits signed /play/{token} URLs
    let r_stream = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/stream/series/tt9999999:1:1.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_stream.status(), StatusCode::OK);
    assert_eq!(
        r_stream.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("public, max-age=300, stale-while-revalidate=900")
    );
    let stream_bytes = r_stream.into_body().collect().await.unwrap().to_bytes();
    let stream_json: Value = serde_json::from_slice(&stream_bytes).unwrap();
    let streams = stream_json["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert!(streams[0]["description"].as_str().unwrap().contains("🇺🇸"));
    assert!(streams[0]["description"].is_string());
    assert!(!streams[0].as_object().unwrap().contains_key("title"));
    assert!(streams[0]["url"].as_str().unwrap().contains("/play/"));
    assert!(!streams[0]["url"].as_str().unwrap().contains("cdn.example.com"));
    assert_eq!(
        streams[0]["behaviorHints"]["bingeGroup"],
        "moviebox-addon|series|tt9999999|1|1"
    );
    assert_eq!(streams[0]["behaviorHints"]["videoSize"], 800_000_000u64);

    // 4. Subtitles endpoint returns signed /sub/{token}
    let r_sub = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/subtitles/series/tt9999999:1:1.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_sub.status(), StatusCode::OK);
    let sub_bytes = r_sub.into_body().collect().await.unwrap().to_bytes();
    let sub_json: Value = serde_json::from_slice(&sub_bytes).unwrap();
    let subs = sub_json["subtitles"].as_array().unwrap();
    assert_eq!(subs.len(), 1);
    assert!(subs[0]["url"].as_str().unwrap().contains("/sub/"));

    // Wait briefly for background S01E02 predictive prewarm to finish
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(state.cache.get_streams("tt9999999:1:2").is_some());

    // 5. Shut down mock server -> cached E1 and prewarmed E2 must both resolve in-memory/SQLite with 0 upstream calls!
    srv_handle.abort();
    let hits_before = cinemeta_hits.load(Ordering::SeqCst) + mb_hits.load(Ordering::SeqCst);

    let r_cached_e2 = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/stream/series/tt9999999:1:2.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_cached_e2.status(), StatusCode::OK);
    let e2_body = r_cached_e2.into_body().collect().await.unwrap().to_bytes();
    let e2_json: Value = serde_json::from_slice(&e2_body).unwrap();
    assert_eq!(e2_json["streams"].as_array().unwrap().len(), 1);
    assert!(e2_json["streams"][0]["name"].as_str().unwrap().contains("⚡"));
    assert_eq!(
        cinemeta_hits.load(Ordering::SeqCst) + mb_hits.load(Ordering::SeqCst),
        hits_before
    );

    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_range_proxy_206_stitching_seek_recovery_and_token_security() {
    // Build deterministic 512 KiB media payload
    let total_size = 512 * 1024usize;
    let payload: Vec<u8> = (0..total_size)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(i >> 8)) & 0xFF) as u8)
        .collect();
    let payload_arc = Arc::new(payload);
    let drop_once = Arc::new(AtomicUsize::new(0));

    // Raw TCP mock upstream server that enforces Referer/Cookie headers, handles HEAD + Range 206,
    // and intentionally drops the TCP connection midway on chunk #2 once to verify exact-byte recovery!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let p_clone = Arc::clone(&payload_arc);
    let drop_clone = Arc::clone(&drop_once);

    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let data = Arc::clone(&p_clone);
            let drop_flag = Arc::clone(&drop_clone);
            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut req_buf).await else { return };
                if n == 0 { return; }
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                if path == "/video/test.mp4" {
                    // Verify server-side injected upstream headers
                    let has_ref = req_str.to_ascii_lowercase().contains("referer: https://sportslive.wine");
                    let has_cookie = req_str.to_ascii_lowercase().contains("cookie: cf_sig=ok");
                    if !has_ref || !has_cookie {
                        let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
                        return;
                    }

                    if method == "HEAD" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }

                    let range_val = req_str
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim()));

                    if let Ok(Some((s, e))) = parse_http_range(range_val, data.len() as u64) {
                        let s_u = s as usize;
                        let e_u = e as usize;
                        let slice = &data[s_u..=e_u];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;

                        // Simulate mid-stream drop on the first request touching offset 131072
                        if s_u == 131_072 && drop_flag.fetch_add(1, Ordering::SeqCst) == 0 {
                            let _ = sock.write_all(&slice[..8192]).await;
                            let _ = sock.shutdown().await;
                            return;
                        }
                        let _ = sock.write_all(slice).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                    }
                } else if path == "/dash/index.mpd" {
                    let mpd = format!(
                        "<MPD><Period><BaseURL>http://{upstream_addr}/dash/</BaseURL><AdaptationSet><SegmentTemplate media=\"seg_$Number$.m4s\"/></AdaptationSet></Period></MPD>"
                    );
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        mpd.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(mpd.as_bytes()).await;
                } else if path == "/dash/seg_1.m4s" {
                    let seg = b"DASH_SEG_1_PAYLOAD";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/iso.segment\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        seg.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(seg).await;
                } else if path == "/dash/decl.mpd" {
                    // Real MovieBox MPDs start with an XML declaration and carry no BaseURL.
                    let mpd = "<?xml version=\"1.0\" encoding=\"utf-8\"?><MPD profiles=\"urn:mpeg:dash:profile:isoff-live:2011\" type=\"static\"><Period id=\"0\"><AdaptationSet id=\"0\"><Representation id=\"1\"><SegmentTemplate media=\"chunk-$Number%05d$.m4s\"/></Representation></AdaptationSet></Period></MPD>";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        mpd.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(mpd.as_bytes()).await;
                } else {
                    let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                }
            });
        }
    });

    let secret = "private_range_proxy_test_secret_777";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.chunk_size_bytes = 64 * 1024;
        cfg.ring_buffer_bytes = 256 * 1024; // 4 chunks max
        cfg.prefetch_workers = 4;
        cfg.head_prefetch_bytes = 32 * 1024;
        cfg.tail_prefetch_bytes = 32 * 1024;
    });

    // Register MP4 target & DASH target server-side
    let mp4_target_id = "play_mock_mp4_1";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: mp4_target_id.to_string(),
        upstream_url: format!("http://{upstream_addr}/video/test.mp4"),
        allowed_host: upstream_addr.ip().to_string(),
        referer: Some("https://sportslive.wine".to_string()),
        origin: None,
        user_agent: Some("TestAgent/1.0".to_string()),
        cookie: Some("cf_sig=ok".to_string()),
        mime_type: "video/mp4".to_string(),
        filename: Some("test.mp4".to_string()),
        is_dash: false,
        is_hls: false,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 3600,
        known_size: None, extra_headers: Vec::new(), });
    let play_token = state.hub.signer.sign(TokenKind::Play, mp4_target_id, 3600);

    // 1. Invalid / Tampered / Expired / Wrong-Kind token rejection (401/403)
    let r_bad = router
        .clone()
        .oneshot(Request::builder().uri("/play/not_a_valid_token").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_bad.status(), StatusCode::UNAUTHORIZED);

    let (p_b64, sig_b64) = play_token.split_once('.').unwrap();
    let tampered_sig = format!("{p_b64}.AAAA{}", &sig_b64[4..]);
    let r_tamper = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/play/{tampered_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_tamper.status(), StatusCode::FORBIDDEN);

    let expired_token = state.hub.signer.sign_at(TokenKind::Play, mp4_target_id, 1_000_000);
    let r_exp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/play/{expired_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_exp.status(), StatusCode::UNAUTHORIZED);

    let sub_tok = state.hub.signer.sign(TokenKind::Sub, mp4_target_id, 3600);
    let r_wrong_kind = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/play/{sub_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wrong_kind.status(), StatusCode::FORBIDDEN);

    // 2. HEAD /play/{token} returns 200 + Accept-Ranges + exact Content-Length
    let r_head = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("/play/{play_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_head.status(), StatusCode::OK);
    assert_eq!(
        r_head.headers().get(header::ACCEPT_RANGES).and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        r_head.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()),
        Some(total_size.to_string().as_str())
    );

    // 3. Multi-chunk Range 206 stitching + mid-stream TCP drop recovery (spans chunks 0, 1, 2, 3)
    let range_req_a = tokio::time::timeout(
        Duration::from_secs(5),
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/play/{play_token}"))
                    .header(header::RANGE, "bytes=1000-220000")
                    .body(Body::empty())
                    .unwrap(),
            ),
    )
    .await
    .expect("step 3 headers timed out")
    .unwrap();
    assert_eq!(range_req_a.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_req_a.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()),
        Some(format!("bytes 1000-220000/{total_size}").as_str())
    );
    let body_a = tokio::time::timeout(Duration::from_secs(5), range_req_a.into_body().collect())
        .await
        .expect("step 3 body timed out")
        .unwrap()
        .to_bytes();
    assert_eq!(body_a.as_ref(), &payload_arc[1000..=220000]);
    assert!(drop_once.load(Ordering::SeqCst) >= 1, "should have recovered from intentional drop");

    // 4. Out-of-order seek handling: tail moov probe, far forward seek, backward seek
    for (s, e) in [(510_000usize, 524_287usize), (410_000, 460_000), (65_000, 140_000)] {
        let r_seek = tokio::time::timeout(
            Duration::from_secs(5),
            router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/play/{play_token}"))
                        .header(header::RANGE, format!("bytes={s}-{e}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
        )
        .await
        .expect("step 4 seek headers timed out")
        .unwrap();
        assert_eq!(r_seek.status(), StatusCode::PARTIAL_CONTENT);
        let bytes = tokio::time::timeout(Duration::from_secs(5), r_seek.into_body().collect())
            .await
            .expect("step 4 seek body timed out")
            .unwrap()
            .to_bytes();
        assert_eq!(bytes.as_ref(), &payload_arc[s..=e]);
    }

    // Verify ring buffer stays strictly bounded below RING_BUFFER_BYTES
    assert!(state.proxy.get_session_buffer_bytes(mp4_target_id).await <= state.config.ring_buffer_bytes);

    // 5. DASH .mpd rewriting + path traversal / open-proxy prevention on /dash/{token}
    let dash_id = "play_mock_dash_1";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: dash_id.to_string(),
        upstream_url: format!("http://{upstream_addr}/dash/index.mpd"),
        allowed_host: upstream_addr.ip().to_string(),
        referer: Some("https://sportslive.wine".to_string()),
        origin: None,
        user_agent: Some("TestAgent/1.0".to_string()),
        cookie: Some("cf_sig=ok".to_string()),
        mime_type: "application/dash+xml".to_string(),
        filename: None,
        is_dash: true,
        is_hls: false,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 3600,
        known_size: None, extra_headers: Vec::new(), });
    let dash_token = state.hub.signer.sign(TokenKind::Play, dash_id, 3600);
    let r_mpd = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/play/{dash_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_mpd.status(), StatusCode::OK);
    let mpd_str = String::from_utf8(r_mpd.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(mpd_str.contains("/dash/"));
    assert!(!mpd_str.contains(&format!("http://{upstream_addr}/dash/")));

    let seg_base = mpd_str
        .split("<BaseURL>")
        .nth(1)
        .unwrap()
        .split("</BaseURL>")
        .next()
        .unwrap();
    let dash_path = seg_base.split("/dash/").nth(1).unwrap().trim_end_matches('/');

    let r_seg = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dash/{dash_path}/seg_1.m4s"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_seg.status(), StatusCode::OK);
    assert_eq!(
        r_seg.into_body().collect().await.unwrap().to_bytes().as_ref(),
        b"DASH_SEG_1_PAYLOAD"
    );

    // 5b. DASH MPD that starts with an XML declaration and has no BaseURL must still get
    // the signed BaseURL injected right after the <MPD ...> tag (real MovieBox layout).
    let decl_id = "play_mock_dash_decl";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: decl_id.to_string(),
        upstream_url: format!("http://{upstream_addr}/dash/decl.mpd"),
        allowed_host: upstream_addr.ip().to_string(),
        referer: Some("https://sportslive.wine".to_string()),
        origin: None,
        user_agent: Some("TestAgent/1.0".to_string()),
        cookie: Some("cf_sig=ok".to_string()),
        mime_type: "application/dash+xml".to_string(),
        filename: None,
        is_dash: true,
        is_hls: false,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 3600,
        known_size: None, extra_headers: Vec::new(), });
    let decl_token = state.hub.signer.sign(TokenKind::Play, decl_id, 3600);
    let r_decl = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/play/{decl_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_decl.status(), StatusCode::OK);
    let decl_str = String::from_utf8(r_decl.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let decl_base = decl_str
        .split("<BaseURL>")
        .nth(1)
        .unwrap_or_else(|| panic!("BaseURL missing in declaration MPD: {decl_str}"))
        .split("</BaseURL>")
        .next()
        .unwrap()
        .to_string();
    assert!(decl_base.contains("/dash/"), "unexpected BaseURL: {decl_base}");
    assert!(!decl_base.contains(&format!("http://{upstream_addr}")));
    assert!(
        decl_str.find("<BaseURL>").unwrap() < decl_str.find("<Period").unwrap(),
        "BaseURL must be injected at MPD level before Period"
    );

    let r_traversal = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dash/{dash_path}/..%2F..%2Fetc%2Fpasswd"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_traversal.status(), StatusCode::FORBIDDEN);

    upstream_task.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_hedged_host_pool_failover_and_idle_reap() {
    use std::sync::atomic::AtomicBool;
    let slow_host_hit = Arc::new(AtomicBool::new(false));
    let sh_c = Arc::clone(&slow_host_hit);

    let pool = HostPool::new(
        vec![
            "https://slow.example".to_string(),
            "https://fast.example".to_string(),
        ],
        40,
    );
    let picked = pool
        .execute_hedged(|host| {
            let sh = Arc::clone(&sh_c);
            async move {
                if host == "https://slow.example" {
                    sh.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    Ok::<_, (anyhow::Error, bool)>(host)
                } else {
                    Ok::<_, (anyhow::Error, bool)>(host)
                }
            }
        })
        .await
        .unwrap();
    assert!(slow_host_hit.load(Ordering::SeqCst));
    assert_eq!(picked, "https://fast.example");

    // Idle session teardown test (timeout = 0s)
    let db_path = test_db_path("reap");
    let mut cfg = AppConfig::for_test("reap_secret_token_12345", db_path.clone());
    cfg.idle_timeout_secs = 0;
    let config = Arc::new(cfg);
    let cache = Arc::new(CacheStore::open(&config.sqlite_path).unwrap());
    let signer = TokenSigner::new(&config.secret_key, None);
    let proxy = ProxyManager::new(
        Arc::clone(&config),
        Arc::clone(&cache),
        signer.clone(),
        HostPool::build_stream_client(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: "reap_t1".to_string(),
        upstream_url: format!("http://{addr}/clip.mp4"),
        allowed_host: addr.ip().to_string(),
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        mime_type: "video/mp4".to_string(),
        filename: None,
        is_dash: false,
        is_hls: false,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 300,
        known_size: None, extra_headers: Vec::new(), });
    let tok = signer.sign(TokenKind::Play, "reap_t1", 300);
    let resp = proxy
        .handle_play(Method::HEAD, &tok, &HeaderMap::new(), "http://127.0.0.1:7000")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(proxy.active_session_count(), 1);

    proxy.reap_idle_sessions().await;
    assert_eq!(proxy.active_session_count(), 0);

    srv.abort();
    drop(proxy);
    drop(cache);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_zero_rtt_known_size_and_concurrent_probe_coalescing() {
    let head_hits = Arc::new(AtomicUsize::new(0));
    let range_hits = Arc::new(AtomicUsize::new(0));
    let payload: Vec<u8> = (0..(128 * 1024usize)).map(|i| (i & 0xFF) as u8).collect();
    let payload_arc = Arc::new(payload);

    let head_c = Arc::clone(&head_hits);
    let range_c = Arc::clone(&range_hits);
    let p_c = Arc::clone(&payload_arc);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let app = Router::new().route(
            "/media.mkv",
            axum::routing::get({
                let range_c = Arc::clone(&range_c);
                let p_c = Arc::clone(&p_c);
                move |headers: HeaderMap| {
                    let range_c = Arc::clone(&range_c);
                    let p_c = Arc::clone(&p_c);
                    async move {
                        range_c.fetch_add(1, Ordering::SeqCst);
                        let rh = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
                        let (s, e) = parse_http_range(rh, p_c.len() as u64)
                            .unwrap()
                            .unwrap_or((0, p_c.len() as u64 - 1));
                        let slice = p_c[s as usize..=e as usize].to_vec();
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                (header::CONTENT_TYPE, "video/x-matroska".to_string()),
                                (header::CONTENT_RANGE, format!("bytes {s}-{e}/{}", p_c.len())),
                                (header::CONTENT_LENGTH, slice.len().to_string()),
                            ],
                            Body::from(slice),
                        )
                    }
                }
            })
            .head(move || {
                let head_c = Arc::clone(&head_c);
                async move {
                    head_c.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "video/x-matroska"),
                            (header::CONTENT_LENGTH, "131072"),
                        ],
                        Body::empty(),
                    )
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    let secret = "coalesce_known_size_test_secret_999";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.chunk_size_bytes = 64 * 1024;
        cfg.ring_buffer_bytes = 256 * 1024;
        cfg.prefetch_workers = 4;
    });

    // Known size skips HEAD probe completely (0 HEAD requests) and coalesces parallel GETs into 1 session
    let tid = "play_known_size_1";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: tid.to_string(),
        upstream_url: format!("http://{addr}/media.mkv"),
        allowed_host: addr.ip().to_string(),
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        mime_type: "video/x-matroska".to_string(),
        filename: Some("ep.mkv".to_string()),
        is_dash: false,
        is_hls: false,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 600,
        known_size: Some(128 * 1024), extra_headers: Vec::new(), });
    let tok = state.hub.signer.sign(TokenKind::Play, tid, 600);

    let (r1, r2, r3) = tokio::join!(
        router.clone().oneshot(
            Request::builder()
                .uri(format!("/play/{tok}"))
                .header(header::RANGE, "bytes=0-1023")
                .body(Body::empty())
                .unwrap()
        ),
        router.clone().oneshot(
            Request::builder()
                .uri(format!("/play/{tok}"))
                .header(header::RANGE, "bytes=0-1023")
                .body(Body::empty())
                .unwrap()
        ),
        router.clone().oneshot(
            Request::builder()
                .uri(format!("/play/{tok}"))
                .header(header::RANGE, "bytes=0-1023")
                .body(Body::empty())
                .unwrap()
        )
    );
    for r in [r1, r2, r3] {
        let resp = r.unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), &payload_arc[0..1024]);
    }
    assert_eq!(head_hits.load(Ordering::SeqCst), 0);
    assert_eq!(state.proxy.active_session_count(), 1);
    assert!(range_hits.load(Ordering::SeqCst) >= 1);

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_global_parsers_cipher_and_worker_scaling() {
    use moviebox_stremio_addon::providers::kari_upstream::{
        decrypt_movysx_payload, detect_global_hls_language, encrypt_movysx_payload, vidgold_dub_key,
    };
    use moviebox_stremio_addon::providers::ollyembed::{extract_iframe_urls, extract_player_streams};

    // 1. Standard JWPlayer / Video.js extraction (no heavy JS unpacker)
    let jw_html = r#"<script>jwplayer("vplayer").setup({file:"https://cdn.example/h/master.m3u8"});</script>"#;
    let streams = extract_player_streams(jw_html, "https://ollyembed.pages.dev/movie/27205");
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].0, "https://cdn.example/h/master.m3u8");
    assert!(streams[0].1);

    let videojs_html = r#"<video><source src="https://cdn.example/clip.mp4" type="video/mp4"></video>"#;
    let v_streams = extract_player_streams(videojs_html, "https://ollyembed.pages.dev/movie/27205");
    assert_eq!(v_streams, vec![("https://cdn.example/clip.mp4".to_string(), false)]);

    // Template/placeholder URLs scraped from JS (like img.rousav.tech/media/{id}/index.m3u8?api_key=...) must be rejected!
    let template_html = r#"<script>const a="https://img.rousav.tech/media/{id}/index.m3u8?api_key=...";const b="https://img.rousav.tech/media/%7Bid%7D/index.m3u8?api_key=...";const c="https://cdn.example/${vid}/master.m3u8";</script>"#;
    assert!(extract_player_streams(template_html, "https://vidout.pages.dev/tv/46298/S1/E1").is_empty());

    let iframes = extract_iframe_urls(
        r#"<iframe src="https://nxsha.space/embed/movie/27205"></iframe><iframe src="https://www.googletagmanager.com/ns.html"></iframe>"#,
        "https://ollyembed.pages.dev/movie/27205",
    );
    assert_eq!(iframes, vec!["https://nxsha.space/embed/movie/27205"]);

    // 2. Kari movysx mvm1 stream cipher round-trip & global HLS language detection (en / ja / es)
    let sample_json = r#"{"sources":[{"url":"https://cdn.movy.sx/master.m3u8","quality":"en"}],"subtitles":[]}"#;
    let enc = encrypt_movysx_payload(sample_json, "59944993.testseed", 27205);
    let dec = decrypt_movysx_payload(&enc, "59944993.testseed", 27205).unwrap();
    assert_eq!(dec, sample_json);
    assert!(decrypt_movysx_payload(&enc, "wrong.seed", 27205).is_err());

    let hls_en = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"ja\",NAME=\"Japanese\",URI=\"ja.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"en\",NAME=\"English\",URI=\"en.m3u8\"\n";
    assert_eq!(detect_global_hls_language(hls_en), Some(("English", true)));
    let hls_ja = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"ja\",NAME=\"Japanese\",URI=\"ja.m3u8\"\n";
    assert_eq!(detect_global_hls_language(hls_ja), Some(("Japanese", false)));
    assert_eq!(vidgold_dub_key("movie", 27205, 1, 1), "bW92aWU6MjcyMDU6Og");
    assert_eq!(vidgold_dub_key("tv", 1429, 1, 5), "dHY6MTQyOToxOjU");

    // 3. Adaptive 12-worker ring buffer scaling for fast global Cloudflare/CDN hosts
    let db_path = test_db_path("workers");
    let mut cfg = AppConfig::for_test("worker_scale_test_secret_123", db_path.clone());
    cfg.chunk_size_bytes = 1024 * 1024;
    cfg.prefetch_workers = 8;
    let cache = Arc::new(CacheStore::open(&cfg.sqlite_path).unwrap());
    let signer = TokenSigner::new(&cfg.secret_key, None);
    let proxy = ProxyManager::new(Arc::new(cfg), cache, signer, HostPool::build_stream_client());

    assert_eq!(proxy.host_tuning_workers_for_host("pub-123.r2.dev", 50_000_000), 12);
    assert_eq!(proxy.host_tuning_workers_for_host("cdn.cloudflare.example", 20_000_000), 12);
    assert_eq!(proxy.host_tuning_workers_for_host("generic-cdn.example", 300_000_000), 12);
    assert_eq!(proxy.host_tuning_workers_for_host("pixeldrain.dev", 50_000_000), 4);
    assert_eq!(proxy.host_tuning_workers_for_host("hub.workers.dev", 50_000_000), 7);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_early_exit_ram_bypass_and_hls_origin_referer_proxy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_base = format!("http://{mock_addr}");

    let mock_app = Router::new()
        .route(
            "/meta/movie/tt1375666.json",
            get(|| async {
                Json(serde_json::json!({
                    "meta": {
                        "name": "Inception",
                        "releaseInfo": "2010",
                        "moviedb_id": 27205
                    }
                }))
            }),
        )
        // Slow legacy scraper (sleeps 5s) must be aborted by biased early-exit!
        .route(
            "/",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Json(serde_json::json!([]))
            }),
        )
        // Fast Tier-1 global OllyEmbed endpoint returns 1080p English HLS immediately
        .route(
            "/movie/27205",
            get({
                let mb = mock_base.clone();
                move || {
                    let mb = mb.clone();
                    async move {
                        axum::response::Html(format!(
                            r#"<script>jwplayer("p").setup({{file:"{mb}/hls/master.m3u8"}});</script>"#
                        ))
                    }
                }
            }),
        )
        .route(
            "/seed",
            get(|| async {
                Json(serde_json::json!({ "seed": "seed_test_1", "ttlMs": 30000 }))
            }),
        )
        .route(
            "/miami/sources",
            get({
                let mb = mock_base.clone();
                move |headers: HeaderMap| {
                    let mb = mb.clone();
                    async move {
                        assert_eq!(headers.get("origin").and_then(|v| v.to_str().ok()), Some("https://www.movy.sx"));
                        assert_eq!(headers.get("referer").and_then(|v| v.to_str().ok()), Some("https://www.movy.sx/"));
                        let body = serde_json::json!({
                            "sources": [{ "url": format!("{mb}/hls/master.m3u8"), "quality": "en" }],
                            "subtitles": []
                        })
                        .to_string();
                        moviebox_stremio_addon::providers::kari_upstream::encrypt_movysx_payload(
                            &body,
                            "seed_test_1",
                            27205,
                        )
                    }
                }
            }),
        )
        .route(
            "/hls/master.m3u8",
            get(|headers: HeaderMap| async move {
                let ref_ok = headers
                    .get(header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.starts_with("http"))
                    .unwrap_or(false);
                let orig_ok = headers
                    .get(header::ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.starts_with("http"))
                    .unwrap_or(false);
                if !ref_ok || !orig_ok {
                    return (StatusCode::FORBIDDEN, "Missing Referer or Origin".to_string()).into_response();
                }
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"en\",NAME=\"English\",URI=\"audio_en.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1500000\nvariant.m3u8\n"))
                    .unwrap()
            }),
        )
        .route(
            "/hls/variant.m3u8",
            get(|headers: HeaderMap| async move {
                let ref_ok = headers
                    .get(header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.starts_with("http"))
                    .unwrap_or(false);
                let orig_ok = headers
                    .get(header::ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.starts_with("http"))
                    .unwrap_or(false);
                if !ref_ok || !orig_ok {
                    return (StatusCode::FORBIDDEN, "Missing Referer or Origin".to_string()).into_response();
                }
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from("#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\nseg_0.ts\n"))
                    .unwrap()
            }),
        )
        .route(
            "/hls/seg_0.ts",
            get(|headers: HeaderMap| async move {
                let orig = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
                let refh = headers.get(header::REFERER).and_then(|v| v.to_str().ok()).unwrap_or("");
                if orig.is_empty() || refh.is_empty() {
                    return (StatusCode::FORBIDDEN, Body::empty()).into_response();
                }
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/mp2t")
                    .body(Body::from(b"TS_SEGMENT_BYTES".as_slice()))
                    .unwrap()
            }),
        );

    let srv = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let secret = "hls_origin_proxy_test_secret_12345";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.cinemeta_base_url = mock_base.clone();
        cfg.moviebox_hosts = vec![mock_base.clone()];
        cfg.dramachi_url = mock_base.clone();
        cfg.enable_dramachi = true; // 5s slow mock — proves early-exit aborts it!
        cfg.enable_fourkhdhub = false;
        cfg.enable_ollyembed = true;
        cfg.ollyembed_url = mock_base.clone();
        cfg.enable_kari_upstream = true;
        cfg.movysx_api_base = mock_base.clone();
        cfg.vidgold_api_base = mock_base.clone();
        cfg.prewarm_top_stream = true;
    });

    // 1. Early-exit finishes well under 1.5s despite slow 5s Dramachi mock
    let t0 = std::time::Instant::now();
    let r = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/stream/movie/tt1375666.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(elapsed < Duration::from_millis(600), "expected aggressive <800ms early-exit to abort immediately, got {elapsed:?}");

    let body = r.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let streams = json["streams"].as_array().unwrap();
    assert!(!streams.is_empty());
    assert!(streams[0]["description"].as_str().unwrap().contains("🇺🇸"));
    assert_eq!(
        streams[0]["behaviorHints"]["bingeGroup"],
        "moviebox-addon|movie|tt1375666"
    );
    let play_url = streams[0]["url"].as_str().unwrap();
    let play_path = play_url.split("7000").nth(1).unwrap();

    // 2. Verify DashMap 15-min RAM cache bypass serves strictly from RAM even after deleting SQLite rows!
    assert!(state.cache.get_streams("tt1375666").is_some());
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let _ = conn.execute("DELETE FROM stream_cache", []);
    }
    assert!(state.cache.get_streams("tt1375666").is_some());

    // 3. /play/{token} rewrites master .m3u8 with Origin+Referer forwarded and returns /hls/{token} links
    let r_m3u8 = router
        .clone()
        .oneshot(Request::builder().uri(play_path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_m3u8.status(), StatusCode::OK);
    let m3u8_text = String::from_utf8(r_m3u8.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(m3u8_text.contains("/hls/"));
    assert!(!m3u8_text.contains("seg_0.ts"));
    assert!(!m3u8_text.contains("variant.m3u8"));

    // master -> child playlist must also be rewritten (context-aware: URI after STREAM-INF is a playlist)
    let var_line = m3u8_text.lines().find(|l| !l.starts_with('#') && l.contains("/hls/")).unwrap();
    let var_path = var_line.split("7000").nth(1).unwrap();
    let r_var = router
        .clone()
        .oneshot(Request::builder().uri(var_path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_var.status(), StatusCode::OK);
    let child_text = String::from_utf8(r_var.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(child_text.contains("/hls/"));
    assert!(!child_text.contains("seg_0.ts"));

    let seg_line = child_text.lines().find(|l| !l.starts_with('#') && l.contains("/hls/")).unwrap();
    let seg_path = seg_line.split("7000").nth(1).unwrap();
    let r_seg = router
        .clone()
        .oneshot(Request::builder().uri(seg_path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_seg.status(), StatusCode::OK);
    assert_eq!(r_seg.into_body().collect().await.unwrap().to_bytes().as_ref(), b"TS_SEGMENT_BYTES");

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_phase1_phase3_zero_copy_hls_ephemeral_ram_and_metrics() {
    let playlist_hits = Arc::new(AtomicUsize::new(0));
    let pl_hits_c = Arc::clone(&playlist_hits);
    let seg_bytes: Arc<Vec<u8>> = Arc::new(b"0123456789ABCDEFGHIJ".to_vec());
    let seg_c = Arc::clone(&seg_bytes);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let mock_base = format!("http://{upstream_addr}");

    let mock_app = Router::new()
        .route(
            "/hls/master.m3u8",
            get(move || {
                let c = Arc::clone(&pl_hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                        .body(Body::from("#EXTM3U\n#EXTINF:6.0,\nchunk_0.ts\n"))
                        .unwrap()
                }
            }),
        )
        .route(
            "/hls/chunk_0.ts",
            get(move |headers: HeaderMap| {
                let data = Arc::clone(&seg_c);
                async move {
                    let rh = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
                    if let Ok(Some((s, e))) = parse_http_range(rh, data.len() as u64) {
                        let slice = data[s as usize..=e as usize].to_vec();
                        axum::response::Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_TYPE, "video/mp2t")
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{}", data.len()))
                            .header(header::CONTENT_LENGTH, slice.len().to_string())
                            .body(Body::from(slice))
                            .unwrap()
                    } else {
                        axum::response::Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp2t")
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, data.len().to_string())
                            .body(Body::from(data.to_vec()))
                            .unwrap()
                    }
                }
            }),
        );

    let srv = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let secret = "phase1_phase3_metrics_secret_12345";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.hls_max_concurrent_segs = 3;
        cfg.soft_grace_ms = 800;
        cfg.provider_cooldown_secs = 60;
    });

    // Register master playlist target
    let master_id = "play_hls_master_p1";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: master_id.to_string(),
        upstream_url: format!("{mock_base}/hls/master.m3u8"),
        allowed_host: upstream_addr.ip().to_string(),
        referer: Some(format!("{mock_base}/")),
        origin: None,
        user_agent: None,
        cookie: None,
        mime_type: "application/vnd.apple.mpegurl".to_string(),
        filename: None,
        is_dash: false,
        is_hls: true,
        is_torrent: false,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 600,
        known_size: None, extra_headers: Vec::new(), });
    let tok = state.hub.signer.sign(TokenKind::Play, master_id, 600);

    // 1. Concurrent playlist fetches coalesce into a single upstream request
    let (p1, p2, p3) = tokio::join!(
        router.clone().oneshot(Request::builder().uri(format!("/play/{tok}")).body(Body::empty()).unwrap()),
        router.clone().oneshot(Request::builder().uri(format!("/play/{tok}")).body(Body::empty()).unwrap()),
        router.clone().oneshot(Request::builder().uri(format!("/play/{tok}")).body(Body::empty()).unwrap()),
    );
    assert_eq!(playlist_hits.load(Ordering::SeqCst), 1, "concurrent playlist fetches must coalesce");
    let m3u8_text = String::from_utf8(p1.unwrap().into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let _ = (p2.unwrap(), p3.unwrap());

    // 2. Zero-copy /hls/{token} passes Range & Content-Range through cleanly
    let seg_line = m3u8_text.lines().find(|l| !l.starts_with('#') && l.contains("/hls/")).unwrap();
    let seg_path = seg_line.split("7000").nth(1).unwrap();
    let r_partial = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(seg_path)
                .header(header::RANGE, "bytes=5-14")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r_partial.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()),
        Some("bytes 5-14/20")
    );
    assert_eq!(
        r_partial.headers().get(header::ACCEPT_RANGES).and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    let partial_bytes = r_partial.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(partial_bytes.as_ref(), &seg_bytes[5..=14]);
    // Concurrency guard permit must be returned after stream finishes
    assert_eq!(state.proxy.hls_available_permits(), 3);

    // 3. Ephemeral HLS segment targets must NEVER be written to SQLite registered_targets
    tokio::time::sleep(Duration::from_millis(120)).await;
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let hls_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM registered_targets WHERE id LIKE 'hls_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hls_rows, 0, "ephemeral HLS segment targets must remain RAM-only");
        let play_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM registered_targets WHERE id = ?1",
                [master_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(play_rows, 1, "top-level /play/ target should persist via spawn_blocking");
    }

    // 4. Circuit breaker + /health telemetry verification
    state.hub.metrics.record_provider_outcome("mb", 120, 2, None, false, false);
    state.hub.metrics.record_provider_outcome("mb", 280, 0, Some(502), false, false);
    assert!(!state.hub.metrics.is_provider_cooling("mb"), "1 failure should not trip breaker");
    state.hub.metrics.record_provider_outcome("mb", 350, 0, Some(502), false, false);
    assert!(state.hub.metrics.is_provider_cooling("mb"), "2 consecutive 5xx must open 60s cooldown");
    // 403/401/429 trips immediately
    state.hub.metrics.record_provider_outcome("videasy", 90, 0, Some(401), false, false);
    assert!(state.hub.metrics.is_provider_cooling("videasy"));

    let r_health = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/health"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_health.status(), StatusCode::OK);
    let h_json: Value = serde_json::from_slice(&r_health.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(h_json["hlsMaxConcurrentSegs"], 3);
    assert_eq!(h_json["hlsAvailablePermits"], 3);
    assert_eq!(h_json["softGraceMs"], 800);
    assert_eq!(h_json["providerCooldownSecs"], 60);
    assert_eq!(h_json["providers"]["mb"]["errorCounts"]["http502"], 2);
    assert_eq!(h_json["providers"]["mb"]["cooling"], true);
    assert!(h_json["providers"]["mb"]["hitRate"].as_f64().unwrap() > 0.3);
    assert!(h_json["providers"]["mb"]["p95LatencyMs"].as_u64().unwrap() >= 280);
    assert_eq!(h_json["fourkhdhubHosts"].as_array().unwrap().len(), 2);
    assert!(h_json["consumetHosts"].is_array());

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_phase2_new_provider_parsers_and_consumet() {
    use moviebox_stremio_addon::cache::CachedImdbMeta;
    use moviebox_stremio_addon::config::DEFAULT_FOURKHDHUB_HOSTS;
    use moviebox_stremio_addon::providers::catflix::parse_hls_variants;
    use moviebox_stremio_addon::providers::consumet::ConsumetClient;
    use moviebox_stremio_addon::providers::embed_su::{
        decode_embed_su_hash, extract_cloudnestra_m3u8, extract_cloudnestra_rcp_url,
        extract_embed_su_api_hash, extract_prorcp_path, is_turnstile_challenge,
    };
    use moviebox_stremio_addon::providers::miruro::{
        is_dead_host, parse_redirect_slug, parse_search_items, parse_watch_tracks,
    };
    use moviebox_stremio_addon::providers::ranking::build_binge_group;
    use moviebox_stremio_addon::providers::vidora::{
        contains_placeholder_marker, first_hls_variant, is_hls_lol_host,
        is_placeholder_media_playlist, is_suspicious_m3u8,
    };
    use std::collections::HashMap;

    // 1. Default 4KHDHub HostPool drops dead .one and keeps .dad / .fans
    assert!(DEFAULT_FOURKHDHUB_HOSTS.contains(&"https://4khdhub.dad"));
    assert!(DEFAULT_FOURKHDHUB_HOSTS.contains(&"https://4khdhub.fans"));
    assert!(DEFAULT_FOURKHDHUB_HOSTS.iter().all(|h| !h.contains(".one")));

    // 2. MovieBox canonical string updated to application/json;charset=UTF-8
    let ts = 1_734_000_000_123u64;
    let body = r#"{"keyword":"Test"}"#;
    let signed = sign_request("POST", "/wefeed-mobile-bff/subject-api/search/v2?host=apig.inmoviebox.com", Some(body), ts, 1, "00000000000000000000000000000000", "11111111-2222-3333-4444-555555555555");
    let key = [
        0xef, 0xa8, 0x91, 0x97, 0x4e, 0xec, 0xd3, 0x14, 0x8d, 0xf6, 0x3a, 0xa6, 0x11, 0x60, 0x2d,
        0xef, 0xd1, 0x01, 0x25, 0x9b, 0xa5, 0x21, 0x02, 0x2c, 0x57, 0xae, 0x05, 0x66, 0xbd, 0x8e,
    ];
    let canon = format!(
        "POST\napplication/json\napplication/json;charset=UTF-8\n{}\n{ts}\n{}\n/wefeed-mobile-bff/subject-api/search/v2?host=apig.inmoviebox.com",
        body.len(),
        md5_hex(body.as_bytes())
    );
    let expected_sig = format!("{ts}|2|{}", B64_STD.encode(hmac_md5_bytes(&key, canon.as_bytes())));
    assert_eq!(signed.x_tr_signature, expected_sig);

    // 3. Stremio bingeGroup format
    assert_eq!(build_binge_group("movie", "tt1375666", None, None), "moviebox-addon|movie|tt1375666");
    assert_eq!(build_binge_group("series", "tt0944947", Some(1), Some(2)), "moviebox-addon|series|tt0944947|1|2");

    // 4. Embed.su vConfig double-base64 reverse hash + VidSrc cloudnestra extraction + Turnstile detection
    let server_b64 = B64_STD.encode(b"myhash42.server1");
    let mid = server_b64.len() / 2;
    let p1: String = server_b64[..mid].chars().rev().collect();
    let p2: String = server_b64[mid..].chars().rev().collect();
    let compound = format!("{}.{}", B64_STD.encode(p1.as_bytes()), B64_STD.encode(p2.as_bytes()));
    assert_eq!(decode_embed_su_hash(&compound).as_deref(), Some("myhash42"));
    let vcfg_b64 = B64_STD.encode(format!(r#"{{"hash":"{compound}"}}"#).as_bytes());
    let embed_html = format!(r#"<script>window.vConfig = JSON.parse(atob('{vcfg_b64}'));</script>"#);
    assert_eq!(extract_embed_su_api_hash(&embed_html).as_deref(), Some("myhash42"));
    assert_eq!(
        extract_cloudnestra_rcp_url(r#"<iframe src="//cloudnestra.com/rcp/abc123"></iframe>"#).as_deref(),
        Some("https://cloudnestra.com/rcp/abc123")
    );
    assert_eq!(
        extract_prorcp_path(r#"src: '/prorcp/xyz789'"#).as_deref(),
        Some("/prorcp/xyz789")
    );
    assert_eq!(
        extract_cloudnestra_m3u8(r#"file: "https://{v1}/pl/master.m3u8 or https://b.m3u8""#).as_deref(),
        Some("https://cloudnestra.com/pl/master.m3u8")
    );
    assert!(is_turnstile_challenge(r#"<div class="cf-turnstile"></div>"#));

    // 5. Vidora & Catflix helpers (including stand-in / placeholder / <1KB m3u8 filter)
    assert!(is_hls_lol_host("https://stream.hls.lol/mbox"));
    assert!(!is_hls_lol_host("https://lyra.example.com/file.mp4"));
    assert_eq!(
        first_hls_variant("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\n720p/index.m3u8\n").as_deref(),
        Some("720p/index.m3u8")
    );
    assert!(contains_placeholder_marker("https://cdn.example/stand-in/master.m3u8"));
    assert!(contains_placeholder_marker("#EXTM3U\n# placeholder clip\n"));
    let placeholder_pl = "#EXTM3U\n#EXTINF:8.0,\nseg0.ts\n#EXTINF:8.0,\nseg1.ts\n";
    assert!(is_placeholder_media_playlist(placeholder_pl));
    assert!(is_suspicious_m3u8(placeholder_pl), "<1KB media playlist must be discarded");
    // Valid short master playlist pointing to a variant must NOT be falsely discarded
    assert!(!is_suspicious_m3u8("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\n1080.m3u8\n"));
    // Real long media playlist (>1KB and >24 segments / >180s) passes cleanly
    let mut real_pl = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:10\n");
    for i in 0..35 {
        real_pl.push_str(&format!("#EXTINF:10.0,\nhttps://cdn.example/seg_{i:04}.ts\n"));
    }
    assert!(real_pl.len() > 1024);
    assert!(!is_suspicious_m3u8(&real_pl));
    let variants = parse_hls_variants(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\n720.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\n1080.m3u8\n",
        "https://edge.example/master.m3u8",
    );
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0].height, 1080);
    assert_eq!(variants[0].url, "https://edge.example/1080.m3u8");

    // 6. Miruro SvelteKit __data.json devalue hydration & dead-host filter
    assert!(is_dead_host("https://megap.shiora.top/pl/master.m3u8"));
    assert!(!is_dead_host("https://cdn.example.com/pl/master.m3u8"));
    let search_doc = r#"{"type":"data","nodes":[{"type":"data","data":[{"items":1},[2],{"id":3,"external_ids":4,"title":5},"show42",{"anilist":6},{"english":7},[8],"Attack on Titan","16498"]}]}"#;
    let items = parse_search_items(search_doc).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].show_id, "show42");
    assert_eq!(items[0].anilist_id.as_deref(), Some("16498"));
    assert_eq!(items[0].title, "Attack on Titan");
    let redir_doc = r#"{"type":"redirect","location":"/watch/show42/attack-on-titan?ep=1"}"#;
    assert_eq!(parse_redirect_slug(redir_doc).as_deref(), Some("attack-on-titan"));
    let watch_doc = r#"{"type":"chunk","id":1,"data":[{"tracks":1},[2],{"track":3,"providers":4},"dub",[5],{"provider":6,"servers":7,"subtitles":8},"kiwi",[9],[],{"server":10,"headers":11,"streams":12},"hls",{"Referer":13},[14],"https://kwik.example/",{"url":15,"format":16,"resolution":17},"https://cdn.example/aot_dub.m3u8","hls","1080p"]}"#;
    let tracks = parse_watch_tracks(watch_doc).unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].track, "dub");
    assert_eq!(tracks[0].streams[0].0, "https://cdn.example/aot_dub.m3u8");
    assert_eq!(tracks[0].streams[0].2, 1080);

    // 7. Consumet Zoro HTTP 451 mirror failover + English Dub & Sub
    let bad_451_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_451_addr = bad_451_listener.local_addr().unwrap();
    let bad_451_base = format!("http://{bad_451_addr}");
    let bad_451_app = Router::new().route(
        "/anime/zoro/{q}",
        get(|| async { (StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS, "DMCA 451") }),
    );
    let bad_451_srv = tokio::spawn(async move {
        axum::serve(bad_451_listener, bad_451_app).await.unwrap();
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = Router::new()
        .route(
            "/anime/zoro/{q}",
            get(|| async {
                Json(serde_json::json!({
                    "results": [{ "id": "attack-on-titan-112", "title": "Attack on Titan", "sub": 25, "dub": 25 }]
                }))
            }),
        )
        .route(
            "/anime/zoro/info",
            get(|| async {
                Json(serde_json::json!({
                    "episodes": [{ "id": "ep-1", "number": 1 }]
                }))
            }),
        )
        .route(
            "/anime/zoro/watch",
            get({
                let b = base.clone();
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let b = b.clone();
                    async move {
                        let cat = q.get("category").map(|s| s.as_str()).unwrap_or("sub");
                        Json(serde_json::json!({
                            "headers": { "Referer": "https://megacloud.example/" },
                            "sources": [{ "url": format!("{b}/{cat}.m3u8"), "isM3U8": true, "quality": "1080p" }],
                            "subtitles": [{ "url": format!("{b}/en.vtt"), "lang": "English" }]
                        }))
                    }
                }
            }),
        );
    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let db_path = test_db_path("consumet");
    let cache = Arc::new(CacheStore::open(&db_path).unwrap());
    let cn = ConsumetClient::new(
        HostPool::build_api_client(),
        vec![bad_451_base, base],
        100,
        cache,
        true,
    );
    let meta = CachedImdbMeta {
        imdb_id: "tt2560140".to_string(),
        media_type: "series".to_string(),
        title: "Attack on Titan".to_string(),
        year: Some(2013),
        tmdb_id: Some(1429),
        anilist_id: Some(16498),
        genres: vec!["Animation".to_string()],
        episode_titles: HashMap::new(),
        updated_at: now_unix_secs(),
    };
    let (streams, subs) = cn.fetch_streams_and_subs(&meta, Some(1), Some(1)).await.unwrap();
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s.audio_language == "English" && s.is_hls));
    assert!(streams.iter().any(|s| s.audio_language == "Japanese" && s.is_hls));
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].language, "eng");

    // 8. Verify default Consumet mirrors & Miruro fallback priority above MovieBox
    assert_eq!(
        moviebox_stremio_addon::config::DEFAULT_CONSUMET_URLS,
        &["https://consumet-api.vercel.app", "https://api.consumet.org"]
    );
    let mr_stream = ResolvedStream {
        provider: "Miruro".to_string(),
        url: "https://cdn.example/aot_mr.m3u8".to_string(),
        format: "HLS".to_string(),
        codec: "H.264".to_string(),
        audio_codec: "AAC".to_string(),
        audio_language: "English".to_string(),
        is_hindi: false,
        is_dual_audio: false,
        height: 1080,
        file_size: None,
        filename: None,
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: None,
        is_dash: false,
        is_hls: true,
        is_torrent: false,
        cdn_rank: 115,
        known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };
    let mut mb_stream = mr_stream.clone();
    mb_stream.provider = "MovieBox".to_string();
    mb_stream.cdn_rank = 95;
    let pref = vec!["en".to_string(), "original".to_string()];
    assert!(score_stream_for_webos(&mr_stream, &pref) > score_stream_for_webos(&mb_stream, &pref));

    bad_451_srv.abort();
    srv.abort();
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_aniwatch_superembed_smashystream_and_direct_link_mode() {
    use moviebox_stremio_addon::cache::{CachedImdbMeta, CachedStreamBundle, ResolvedSubtitle};
    use moviebox_stremio_addon::providers::aniwatch::AniwatchClient;
    use moviebox_stremio_addon::providers::is_direct_link_safe;
    use moviebox_stremio_addon::providers::smashystream::extract_player_tab_urls;
    use moviebox_stremio_addon::providers::superembed::hunter_decode;
    use std::collections::HashMap;

    // 1. Aniwatch-API v2 end-to-end mock (English Dub + Japanese Sub + tracks) + +1000 ranking score
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = Router::new()
        .route(
            "/api/v2/hianime/search",
            get(|| async {
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "animes": [{
                            "id": "demon-slayer-47",
                            "name": "Demon Slayer",
                            "episodes": { "sub": 26, "dub": 26 }
                        }]
                    }
                }))
            }),
        )
        .route(
            "/api/v2/hianime/anime/demon-slayer-47/episodes",
            get(|| async {
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "totalEpisodes": 26,
                        "episodes": [{
                            "number": 1,
                            "title": "Cruelty",
                            "episodeId": "demon-slayer-47?ep=1279",
                            "isFiller": false
                        }]
                    }
                }))
            }),
        )
        .route(
            "/api/v2/hianime/episode/sources",
            get({
                let b = base.clone();
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let b = b.clone();
                    async move {
                        let cat = q.get("category").map(|s| s.as_str()).unwrap_or("sub");
                        Json(serde_json::json!({
                            "success": true,
                            "data": {
                                "headers": { "Referer": "https://megacloud.tv/" },
                                "sources": [{ "url": format!("{b}/{cat}_master.m3u8"), "isM3U8": true, "quality": "1080p" }],
                                "tracks": [{ "file": format!("{b}/en.vtt"), "label": "English", "kind": "captions" }]
                            }
                        }))
                    }
                }
            }),
        );
    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let db_path = test_db_path("aniwatch");
    let cache = Arc::new(CacheStore::open(&db_path).unwrap());
    let aw = AniwatchClient::new(HostPool::build_api_client(), vec![base], 100, cache, true);
    let meta = CachedImdbMeta {
        imdb_id: "tt9335498".to_string(),
        media_type: "series".to_string(),
        title: "Demon Slayer".to_string(),
        year: Some(2019),
        tmdb_id: Some(85937),
        anilist_id: Some(101922),
        genres: vec!["Animation".to_string()],
        episode_titles: HashMap::new(),
        updated_at: now_unix_secs(),
    };
    let (streams, subs) = aw.fetch_streams_and_subs(&meta, Some(1), Some(1)).await.unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].language, "eng");

    let pref = vec!["en".to_string(), "original".to_string()];
    let aw_sub = streams.iter().find(|s| s.audio_language == "Japanese").unwrap();
    let aw_dub = streams.iter().find(|s| s.audio_language == "English").unwrap();
    assert!(score_stream_for_webos(aw_sub, &pref) >= 1000, "Aniwatch sub must hit +1000 tier");
    assert!(score_stream_for_webos(aw_dub, &pref) > score_stream_for_webos(aw_sub, &pref));

    // 2. SuperEmbed hunter decoder + SmashyStream tab URL extraction
    // Encode "Hi" with base=10, charset="0123456789", offset=5, separator='|' (124): 'H'=72->77, 'i'=105->110
    assert_eq!(hunter_decode("77|110|", b'|' as u32, "0123456789", 5, 10), "Hi");
    let tabs = extract_player_tab_urls(
        r#"<div data-url="https://player1.example/e/1"></div><div data-src="/alt/2"></div>"#,
        "https://embed.smashystream.com/playere.php?tmdb=27205",
    );
    assert_eq!(
        tabs,
        vec![
            "https://player1.example/e/1".to_string(),
            "https://embed.smashystream.com/alt/2".to_string()
        ]
    );

    // 3. Zero-Egress DIRECT_LINK_MODE safety filter + proxy 403 block
    let mk_stream = |url: &str, referer: Option<&str>, origin: Option<&str>, cookie: Option<&str>, is_dash: bool| {
        ResolvedStream {
            provider: "DirectCDN".to_string(),
            url: url.to_string(),
            format: if url.ends_with(".m3u8") { "HLS".to_string() } else { "MP4".to_string() },
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "English".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height: 1080,
            file_size: None,
            filename: None,
            referer: referer.map(|s| s.to_string()),
            origin: origin.map(|s| s.to_string()),
            user_agent: None,
            cookie: cookie.map(|s| s.to_string()),
            resource_id: None,
            is_dash,
            is_hls: url.ends_with(".m3u8"),
            is_torrent: false,
            cdn_rank: 95,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            }
    };
    let s_open = mk_stream("https://open-cdn.example/movie.mp4", None, None, None, false);
    let s_ref = mk_stream("https://locked.example/movie.m3u8", Some("https://site.example/"), None, None, false);
    let s_orig = mk_stream("https://locked.example/orig.m3u8", None, Some("https://site.example"), None, false);
    let s_cookie = mk_stream("https://locked.example/c.mp4", None, None, Some("sig=1"), false);
    let s_dash = mk_stream("https://open-cdn.example/index.mpd", None, None, None, true);

    assert!(is_direct_link_safe(&s_open, false));
    assert!(!is_direct_link_safe(&s_ref, false));
    assert!(!is_direct_link_safe(&s_orig, false));
    assert!(!is_direct_link_safe(&s_cookie, false));
    assert!(!is_direct_link_safe(&s_dash, false));

    let secret = "direct_link_zero_egress_secret_12345";
    let (router, state, app_db_path) = build_test_app(secret, |cfg| {
        cfg.direct_link_mode = true;
    });
    state.cache.put_streams(&CachedStreamBundle {
        cache_key: "tt7777777".to_string(),
        streams: vec![s_open.clone(), s_ref, s_orig, s_cookie],
        subtitles: vec![
            ResolvedSubtitle {
                provider: "Open".to_string(),
                url: "https://open-cdn.example/en.vtt".to_string(),
                language: "eng".to_string(),
                label: "English".to_string(),
                referer: None,
                origin: None,
                user_agent: None,
                cookie: None,
            },
            ResolvedSubtitle {
                provider: "Locked".to_string(),
                url: "https://locked.example/en.vtt".to_string(),
                language: "eng".to_string(),
                label: "English".to_string(),
                referer: Some("https://site.example/".to_string()),
                origin: None,
                user_agent: None,
                cookie: None,
            },
        ],
        expires_at: now_unix_secs() + 600,
    });

    let r_st = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/stream/movie/tt7777777.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_st.status(), StatusCode::OK);
    let st_json: Value = serde_json::from_slice(&r_st.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let returned = st_json["streams"].as_array().unwrap();
    assert_eq!(returned.len(), 1, "must drop Referer/Origin/Cookie-gated streams in DIRECT_LINK_MODE");
    assert_eq!(returned[0]["url"], "https://open-cdn.example/movie.mp4");

    let r_sub = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{secret}/subtitles/movie/tt7777777.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sub_json: Value = serde_json::from_slice(&r_sub.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let returned_subs = sub_json["subtitles"].as_array().unwrap();
    assert_eq!(returned_subs.len(), 1);
    assert_eq!(returned_subs[0]["url"], "https://open-cdn.example/en.vtt");

    // Proxy routes must refuse bytes when DIRECT_LINK_MODE=true
    let tok = state.hub.signer.sign(TokenKind::Play, "any_target", 300);
    let r_proxy = router
        .clone()
        .oneshot(Request::builder().uri(format!("/play/{tok}")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_proxy.status(), StatusCode::FORBIDDEN);
    let hls_tok = state.hub.signer.sign(TokenKind::HlsAsset, "any_target", 300);
    let r_hls = router
        .clone()
        .oneshot(Request::builder().uri(format!("/hls/{hls_tok}")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_hls.status(), StatusCode::FORBIDDEN);

    let r_health = router
        .clone()
        .oneshot(Request::builder().uri(format!("/{secret}/health")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let h_json: Value = serde_json::from_slice(&r_health.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(h_json["directLinkMode"], true);
    assert!(h_json["aniwatchHosts"].is_array());

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(app_db_path);
}

#[tokio::test]
async fn test_remote_config_auto_heal_and_ssrf_filter() {
    use moviebox_stremio_addon::remote_config::{filter_safe_base_urls, sync_remote_config_once};

    // Production SSRF guard must reject loopback / LAN / plaintext HTTP Gist entries
    let safe = filter_safe_base_urls(
        &[
            "https://4khdhub.dad".to_string(),
            "http://127.0.0.1:8080".to_string(),
            "https://192.168.1.50".to_string(),
            "https://4khdhub.fans/".to_string(),
        ],
        false,
    );
    assert_eq!(safe, vec!["https://4khdhub.dad", "https://4khdhub.fans"]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = Router::new()
        .route(
            "/ok.json",
            get(|| async {
                Json(serde_json::json!({
                    "fourkhdhub_urls": ["https://4khdhub.fans", "https://4khdhub.dad"],
                    "aniwatch_urls": ["https://aniwatch.example.org"],
                    "smashystream_urls": ["https://alt.smashystream.example"]
                }))
            }),
        )
        .route("/fail.json", get(|| async { (StatusCode::BAD_GATEWAY, "boom") }));
    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let secret = "remote_config_auto_heal_secret_12345";
    let (router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.remote_config_url = Some(format!("{base}/ok.json"));
    });
    assert!(!state.hub.aniwatch.is_configured(), "starts unconfigured before sync");

    let (fkh, aw, sm) = sync_remote_config_once(
        &state.hub.api_client,
        &format!("{base}/ok.json"),
        &state.hub,
        true,
    )
    .await
    .unwrap();
    assert_eq!((fkh, aw, sm), (2, 1, 1));
    assert!(state.hub.aniwatch.is_configured(), "remote config activates Aniwatch live");
    assert_eq!(
        state.hub.fourkhdhub.host_metrics()[0].base_url,
        "https://4khdhub.fans"
    );
    assert_eq!(
        state.hub.smashystream.hosts(),
        vec!["https://alt.smashystream.example"]
    );

    // Failed refresh must leave previously healed hosts intact
    assert!(
        sync_remote_config_once(&state.hub.api_client, &format!("{base}/fail.json"), &state.hub, true)
            .await
            .is_err()
    );
    assert_eq!(
        state.hub.smashystream.hosts(),
        vec!["https://alt.smashystream.example"]
    );

    let r_health = router
        .oneshot(Request::builder().uri(format!("/{secret}/health")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let h_json: Value = serde_json::from_slice(&r_health.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(h_json["remoteConfig"]["configured"], true);
    assert!(h_json["remoteConfig"]["lastError"].is_string());

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_vidora_fail_closed_on_429_worker_quota() {
    use moviebox_stremio_addon::cache::CachedImdbMeta;
    use moviebox_stremio_addon::providers::vidora::VidoraClient;
    use std::collections::HashMap;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = Router::new()
        .route(
            "/mbox",
            get({
                let b = base.clone();
                move || {
                    let b = b.clone();
                    async move {
                        Json(serde_json::json!({
                            "server": "Prism",
                            "tracks": [{
                                "url": format!("{b}/dead_429.m3u8"),
                                "kind": "hls",
                                "quality": "1080p",
                                "lang": "en"
                            }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/dead_429.m3u8",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "error code: 1027") }),
        )
        .route(
            "/content/movie/27205",
            get(|| async { (StatusCode::NOT_FOUND, "") }),
        )
        .route(
            "/subs",
            get(|| async { Json(serde_json::json!({ "subtitles": [] })) }),
        );
    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let db_path = test_db_path("vidora_429");
    let cache = Arc::new(CacheStore::open(&db_path).unwrap());
    let vd = VidoraClient::new(
        HostPool::build_api_client(),
        base.clone(),
        base.clone(),
        base.clone(),
        base,
        None,
        cache,
        true,
    );
    let meta = CachedImdbMeta {
        imdb_id: "tt1375666".to_string(),
        media_type: "movie".to_string(),
        title: "Inception".to_string(),
        year: Some(2010),
        tmdb_id: Some(27205),
        anilist_id: None,
        genres: vec!["Action".to_string(), "Sci-Fi".to_string()],
        episode_titles: HashMap::new(),
        updated_at: now_unix_secs(),
    };
    let err = vd.fetch_streams_and_subs(&meta, None, None).await.unwrap_err();
    assert!(
        err.to_string().contains("429"),
        "expected fail-closed HTTP 429 error so breaker trips, got: {err}"
    );

    srv.abort();
    let _ = std::fs::remove_file(db_path);
}

#[test]
fn test_sanitize_media_url_workers_rank_dramachi_match_and_not_web_ready() {
    use moviebox_stremio_addon::providers::dramachi::dramachi_match_score;
    use moviebox_stremio_addon::providers::fourkhdhub::sanitize_media_url;
    use moviebox_stremio_addon::providers::ranking::format_stremio_stream;

    // 1. Bracket/space sanitization without double-encoding existing %20
    let raw = "https://movies.cdnfileshub.workers.dev/FROM%20S01E01 [Org DDP 5.1].mkv";
    let clean = sanitize_media_url(raw);
    assert_eq!(
        clean,
        "https://movies.cdnfileshub.workers.dev/FROM%20S01E01%20%5BOrg%20DDP%205.1%5D.mkv"
    );
    assert!(!clean.contains('[') && !clean.contains(']') && !clean.contains(' '));
    assert_eq!(sanitize_media_url(&clean), clean, "must be idempotent");

    // 2. pixeldrain ranks above quota-prone workers.dev Google Drive proxies
    assert!(
        rank_cdn_host("https://pixel.hubcloud.dad/x")
            > rank_cdn_host("https://pixeldrain.dev/api/file/x")
    );
    assert!(
        rank_cdn_host("https://pixeldrain.dev/api/file/x")
            > rank_cdn_host("https://movies.cdnfileshub.workers.dev/x")
    );

    // 3. Dramachi short-title prefix guard stops "From" -> "From Dusk Till Dawn"
    assert_eq!(dramachi_match_score("From", Some(2022), "From Dusk Till Dawn", None), 0);
    assert_eq!(dramachi_match_score("From", Some(2022), "From Dusk Till Dawn", Some(2014)), 0);
    assert_eq!(dramachi_match_score("Dark", Some(2017), "Dark Shadows", Some(2012)), 0);
    assert!(dramachi_match_score("From", Some(2022), "From", Some(2022)) >= 100);
    assert!(dramachi_match_score("From", Some(2022), "From (2022)", None) >= 100);
    assert!(dramachi_match_score("Attack on Titan", Some(2013), "Attack on Titan", Some(2013)) >= 100);
    assert!(dramachi_match_score("From", Some(2022), "From", Some(1999)) < 65);

    // 4. Stremio notWebReady behaviorHint flags MKV/EAC3/HEVC accurately
    let mk = |fmt: &str, vcodec: &str, acodec: &str| ResolvedStream {
        provider: "4KHDHub".to_string(),
        url: "https://pixeldrain.dev/api/file/abc?download".to_string(),
        format: fmt.to_string(),
        codec: vcodec.to_string(),
        audio_codec: acodec.to_string(),
        audio_language: "English".to_string(),
        is_hindi: false,
        is_dual_audio: false,
        height: 1080,
        file_size: None,
        filename: None,
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: None,
        is_dash: false,
        is_hls: false,
        is_torrent: false,
        cdn_rank: 84,
        known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };

    let mp4_aac = format_stremio_stream(&mk("MP4", "H.264", "AAC"), "https://x/a.mp4".into(), true);
    assert_eq!(mp4_aac.behavior_hints.as_ref().unwrap().not_web_ready, None);
    assert!(mp4_aac.description.contains("HW✓"));

    let mkv_eac3 = format_stremio_stream(&mk("MKV", "H.264", "EAC3"), "https://x/b.mkv".into(), true);
    assert_eq!(mkv_eac3.behavior_hints.as_ref().unwrap().not_web_ready, Some(true));
    assert!(mkv_eac3.description.contains("Ext/HW"));

    let mkv_hevc = format_stremio_stream(&mk("MKV", "HEVC", "EAC3"), "https://x/c.mkv".into(), true);
    assert_eq!(mkv_hevc.behavior_hints.as_ref().unwrap().not_web_ready, Some(true));
    assert!(mkv_hevc.description.contains("Ext/HW"));
}

#[tokio::test]
async fn test_direct_link_mode_skips_header_locked_providers_and_waits_for_open_stream() {
    use moviebox_stremio_addon::providers::cinemeta::StremioContentId;

    let kari_hits = Arc::new(AtomicUsize::new(0));
    let kh = Arc::clone(&kari_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = Router::new()
        .route(
            "/meta/movie/tt8888888.json",
            get(|| async {
                Json(serde_json::json!({
                    "meta": { "name": "Open Test Movie", "releaseInfo": "2024" }
                }))
            }),
        )
        .route(
            "/seed",
            get(move || {
                let kh = Arc::clone(&kh);
                async move {
                    kh.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "seed": "abc", "ttlMs": 30000 }))
                }
            }),
        )
        .route(
            "/",
            get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                match q.get("interface").map(|s| s.as_str()).unwrap_or("") {
                    "search" => Json(serde_json::json!([{
                        "id": "dr1",
                        "title": "Open Test Movie",
                        "year": 2024
                    }])),
                    "title_v2" => {
                        tokio::time::sleep(Duration::from_millis(180)).await;
                        Json(serde_json::json!({
                            "seasons": {
                                "HD": {
                                    "versions": [{ "version_name": "Original", "rip": "HD", "audio_languages": [] }]
                                }
                            }
                        }))
                    }
                    "eplist" => Json(serde_json::json!({
                        "episode_list": [{ "fid": "f1", "disk": "0", "quality": "1080p", "f_title": "Open Test Movie" }]
                    })),
                    "getFile" => Json(serde_json::json!({
                        "hostInfo": { "host": "cdn.open.example" },
                        "fileInfo": [{ "url": "movies/open_test.mp4", "ext": "mp4" }]
                    })),
                    _ => Json(serde_json::json!({})),
                }
            }),
        );
    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let secret = "direct_mode_skip_locked_secret_12345";
    let (_router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.direct_link_mode = true;
        cfg.soft_grace_ms = 50;
        cfg.cinemeta_base_url = base.clone();
        cfg.enable_kari_upstream = true;
        cfg.movysx_api_base = base.clone();
        cfg.dramachi_url = base.clone();
        cfg.enable_dramachi = true;
        cfg.enable_fourkhdhub = false;
    });

    let content = StremioContentId::parse("movie", "tt8888888").unwrap();
    let (streams, _, _) = state
        .hub
        .resolve_streams_with_top_target(&content, "https://example.com")
        .await
        .unwrap();
    assert_eq!(kari_hits.load(Ordering::SeqCst), 0, "Kari must not waste requests in DIRECT_LINK_MODE");
    assert_eq!(streams.len(), 1, "open Dramachi stream must survive");
    assert_eq!(streams[0].url, "https://cdn.open.example/cdn/movies/open_test.mp4");

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn test_swr_single_dramachi_title_fetch_and_direct_mode_prewarm() {
    use moviebox_stremio_addon::cache::CachedStreamBundle;
    use moviebox_stremio_addon::providers::cinemeta::StremioContentId;

    let title_v2_hits = Arc::new(AtomicUsize::new(0));
    let getfile_hits = Arc::new(AtomicUsize::new(0));
    let tv2 = Arc::clone(&title_v2_hits);
    let gfh = Arc::clone(&getfile_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let app = Router::new()
        .route(
            "/meta/series/tt7777777.json",
            get(|| async {
                Json(serde_json::json!({
                    "meta": {
                        "name": "Speed Test Show",
                        "year": 2024,
                        "moviedb_id": 77777
                    }
                }))
            }),
        )
        .route(
            "/",
            get(move |axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let tv2 = Arc::clone(&tv2);
                let gfh = Arc::clone(&gfh);
                async move {
                    match params.get("interface").map(|s| s.as_str()).unwrap_or("") {
                        "search" => Json(serde_json::json!([
                            { "id": "show77", "title": "Speed Test Show", "year": 2024 }
                        ])),
                        "title_v2" => {
                            tv2.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({
                                "seasons": {
                                    "Season 1": {
                                        "versions": [{ "rip": "Season 01", "version_name": "English Dub" }]
                                    }
                                }
                            }))
                        }
                        "eplist" => Json(serde_json::json!({
                            "episode_list": [
                                { "fid": "f_ep1", "disk": "0", "ep": 1, "quality": "1080p", "f_title": "S01E01" },
                                { "fid": "f_ep2", "disk": "0", "ep": 2, "quality": "1080p", "f_title": "S01E02" }
                            ]
                        })),
                        "getFile" => {
                            let n = gfh.fetch_add(1, Ordering::SeqCst);
                            let fid = params.get("fid").cloned().unwrap_or_default();
                            Json(serde_json::json!({
                                "hostInfo": { "host": "cdn.speed.example" },
                                "fileInfo": [{ "url": format!("shows/{fid}_v{n}.mp4"), "ext": "mp4" }]
                            }))
                        }
                        _ => Json(serde_json::json!({})),
                    }
                }
            }),
        );

    let srv = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let secret = "swr_prewarm_speed_test_secret_12345";
    let (_router, state, db_path) = build_test_app(secret, |cfg| {
        cfg.direct_link_mode = true;
        cfg.cinemeta_base_url = base.clone();
        cfg.dramachi_url = base.clone();
        cfg.enable_dramachi = true;
        cfg.enable_fourkhdhub = false;
        cfg.enable_kari_upstream = false;
        cfg.enable_aniwatch = false;
    });

    // 1. Cold fetch of S01E01 must call title_v2 only ONCE (cached in resolve_match)
    let ep1 = StremioContentId::parse("series", "tt7777777:1:1").unwrap();
    let (streams1, hit1, _) = state
        .hub
        .resolve_streams_with_top_target(&ep1, "https://example.com")
        .await
        .unwrap();
    assert!(!hit1);
    assert_eq!(streams1.len(), 1);
    assert_eq!(
        title_v2_hits.load(Ordering::SeqCst),
        1,
        "Dramachi resolve_match + fetch_streams must not fetch title_v2 twice"
    );

    // 2. Direct-link mode must prewarm S01E02 into RAM cache automatically
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        state.cache.get_streams("tt7777777:1:2").is_some(),
        "DIRECT_LINK_MODE must prewarm next episode S01E02 into RAM"
    );

    // 3. Stale-While-Revalidate: insert an already-expired (within 1h grace) bundle for S01E01
    let stale_bundle = CachedStreamBundle {
        cache_key: "tt7777777:1:1".to_string(),
        streams: vec![ResolvedStream {
            provider: "Dramachi".to_string(),
            url: "https://cdn.speed.example/cdn/shows/stale_old.mp4".to_string(),
            format: "MP4".to_string(),
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "English Dub".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height: 1080,
            file_size: None,
            filename: None,
            referer: None,
            origin: None,
            user_agent: None,
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls: false,
            is_torrent: false,
            cdn_rank: 88,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            }],
        subtitles: Vec::new(),
        expires_at: now_unix_secs().saturating_sub(120),
    };
    state.cache.put_streams(&stale_bundle);

    let t0 = std::time::Instant::now();
    let (swr_streams, swr_hit, _) = state
        .hub
        .resolve_streams_with_top_target(&ep1, "https://example.com")
        .await
        .unwrap();
    assert!(swr_hit, "SWR should return immediately as a cache hit");
    assert!(t0.elapsed() < Duration::from_millis(50), "SWR must serve in <50ms");
    assert_eq!(
        swr_streams[0].url,
        "https://cdn.speed.example/cdn/shows/stale_old.mp4"
    );

    // Background SWR refresh must replace the stale entry with fresh upstream data
    tokio::time::sleep(Duration::from_millis(250)).await;
    let refreshed = state
        .cache
        .get_streams("tt7777777:1:1")
        .expect("SWR background refresh should repopulate fresh bundle");
    assert!(
        refreshed.streams[0].url.contains("f_ep1"),
        "refreshed URL should come from live upstream"
    );

    srv.abort();
    drop(state);
    let _ = std::fs::remove_file(db_path);
}

#[test]
fn test_canonical_audio_labels_and_aio_filename_hint() {
    use moviebox_stremio_addon::providers::ranking::{
        canonical_audio_label, format_stremio_stream_for_content,
    };

    assert_eq!(canonical_audio_label("esla dub"), "Latino");
    assert_eq!(canonical_audio_label("Latino"), "Latino");
    assert_eq!(canonical_audio_label("Spanish sub"), "Spanish sub");
    assert_eq!(canonical_audio_label("Spanish dub"), "Spanish");
    assert_eq!(canonical_audio_label("Original Audio"), "Original");
    assert_eq!(canonical_audio_label("español latino"), "Latino");
    assert_eq!(canonical_audio_label("Hindi dub"), "Hindi");
    assert_eq!(canonical_audio_label("Multi Audio"), "Multi Audio");

    let mk = |lang: &str, h: u32, codec: &str, fmt: &str| ResolvedStream {
        provider: "MovieBox".to_string(),
        url: "https://example.invalid/play/x".to_string(),
        format: fmt.to_string(),
        codec: codec.to_string(),
        audio_codec: "AAC".to_string(),
        audio_language: lang.to_string(),
        is_hindi: false,
        is_dual_audio: false,
        height: h,
        file_size: None,
        filename: None,
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: None,
        is_dash: fmt == "DASH",
        is_hls: false,
        is_torrent: false,
        cdn_rank: 95,
        known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };

    // Series: SxxExx + resolution + codec + Latino language token
    let ep = format_stremio_stream_for_content(
        &mk("Latino", 1080, "hevc", "DASH"),
        "https://x/play/ep".into(),
        true,
        "series",
        "tt0460681",
        Some(1),
        Some(19),
        Some("Supernatural"),
        Some(2005),
    );
    let fname = ep.behavior_hints.as_ref().unwrap().filename.clone().unwrap();
    assert_eq!(fname, "Supernatural.S01E19.1080p.HEVC.Latino-MB.mkv");
    assert!(ep.description.contains("🇲🇽"), "badge should show mexican flag: {}", ep.description);

    // Movie: year + resolution + Spanish sub
    let mv = format_stremio_stream_for_content(
        &mk("Spanish sub", 480, "h264", "MP4"),
        "https://x/play/mv".into(),
        false,
        "movie",
        "tt15398776",
        None,
        None,
        Some("Oppenheimer"),
        Some(2023),
    );
    let fname = mv.behavior_hints.as_ref().unwrap().filename.clone().unwrap();
    assert_eq!(fname, "Oppenheimer.2023.480p.h264.Spanish.sub-MB.mp4");

    // Original audio: no language token
    let orig = format_stremio_stream_for_content(
        &mk("Original", 480, "hevc", "DASH"),
        "https://x/play/o".into(),
        true,
        "movie",
        "tt15398776",
        None,
        None,
        Some("Oppenheimer"),
        Some(2023),
    );
    let fname = orig.behavior_hints.as_ref().unwrap().filename.clone().unwrap();
    assert_eq!(fname, "Oppenheimer.2023.480p.HEVC-MB.mkv");

    // Legacy cached bundles may still carry raw MovieBox dub labels like "esla dub":
    // the formatter must canonicalize them as if they came normalized.
    let legacy = format_stremio_stream_for_content(
        &mk("esla dub", 360, "h264", "MP4"),
        "https://x/play/legacy".into(),
        false,
        "series",
        "tt0460681",
        Some(1),
        Some(19),
        Some("Supernatural"),
        Some(2005),
    );
    let lf = legacy.behavior_hints.as_ref().unwrap().filename.clone().unwrap();
    assert_eq!(lf, "Supernatural.S01E19.360p.h264.Latino-MB.mp4");
    assert!(legacy.description.contains("🇲🇽"), "legacy esla dub badge: {}", legacy.description);

    // Without a title hint it must fall back to the provider filename / none
    let no_hint = format_stremio_stream_for_content(
        &mk("Latino", 1080, "hevc", "DASH"),
        "https://x/play/n".into(),
        true,
        "movie",
        "tt1",
        None,
        None,
        None,
        None,
    );
    assert!(no_hint.behavior_hints.as_ref().unwrap().filename.is_none());
}

#[tokio::test]
async fn torrent_play_target_routes_to_torrent_engine_and_503_when_disabled() {
    let secret = "torrent_route_test_secret_9999";
    let (router, state, db_path) = build_test_app(secret, |_cfg| {});
    let target_id = "play_magnet_route_1";
    state.cache.register_target(moviebox_stremio_addon::cache::RegisteredTarget {
        id: target_id.to_string(),
        upstream_url: "magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16&dn=Movie.1080p.mkv".to_string(),
        allowed_host: String::new(),
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        mime_type: "video/x-matroska".to_string(),
        filename: Some("Movie.1080p.mkv".to_string()),
        is_dash: false,
        is_hls: false,
        is_torrent: true,
        torrent_file_index: None,
        media_key: None,
        season: None,
        episode: None,
        expires_at: now_unix_secs() + 3600,
        known_size: None,
        extra_headers: Vec::new(),
    });
    let token = state.hub.signer.sign(TokenKind::Play, target_id, 3600);
    let resp = router
        .clone()
        .oneshot(Request::builder().uri(format!("/play/{token}")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    // The test app has no TorrentManager attached (TORRENT_ENABLED=false) and must not try to
    // HTTP-proxy the magnet as if it were a media URL.
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("Torrent streaming is disabled"));

    // Torrent streams must never be emitted as direct links (magnets are not playable by players).
    let torrent_stream = ResolvedStream {
        provider: "HackTorrent".to_string(),
        url: "magnet:?xt=urn:btih:452A779504892333BCE4270819A5910653292C16".to_string(),
        format: "MKV".to_string(),
        codec: "H.264".to_string(),
        audio_codec: "AAC".to_string(),
        audio_language: "Latino".to_string(),
        is_hindi: false,
        is_dual_audio: true,
        height: 1080,
        file_size: Some(9_000_000_000),
        filename: Some("Movie.1080p.mkv".to_string()),
        referer: None,
        origin: None,
        user_agent: None,
        cookie: None,
        resource_id: None,
        is_dash: false,
        is_hls: false,
        is_torrent: true,
        cdn_rank: 70,
        known_size: Some(9_000_000_000),
        extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };
    assert!(!moviebox_stremio_addon::providers::is_direct_link_safe(&torrent_stream, true));
    let formatted = moviebox_stremio_addon::providers::ranking::format_stremio_stream_for_content(
        &torrent_stream,
        "https://x/play/tok".into(),
        false,
        "movie",
        "tt0133093",
        None,
        None,
        Some("Matrix"),
        Some(1999),
    );
    assert!(formatted.name.contains("🍿 MovieBox") && formatted.name.contains("🧲"), "torrent badge name: {}", formatted.name);
    assert!(formatted.description.contains("1080p"), "res in description: {}", formatted.description);
    assert!(
        formatted.description.contains("🧲 HackTorrent"),
        "torrent badge description: {}",
        formatted.description
    );
    let fname = formatted.behavior_hints.as_ref().unwrap().filename.clone().unwrap();
    // v0.9.1: behaviorHints.filename carries the REAL release name (better subtitle matching/USS).
    assert_eq!(fname, "Movie.1080p.mkv", "filename hint should be the real release name: {fname}");
    let _ = std::fs::remove_file(&db_path);
}
