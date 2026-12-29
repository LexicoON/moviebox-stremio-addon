use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::{extract_media_urls, origin_from_url, parse_hls_audio_tracks};
use anyhow::Result;
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

const SERVERS_CACHE_KEY: &str = "ollyembed_global_servers";

pub struct OllyEmbedClient {
    client: reqwest::Client,
    base_url: String,
    servers_api: String,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

impl OllyEmbedClient {
    pub fn new(
        client: reqwest::Client,
        base_url: String,
        servers_api: String,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            servers_api: servers_api.trim_end_matches('/').to_string(),
            tmdb_api_key,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub async fn fetch_streams(
        &self,
        meta: &CachedImdbMeta,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<ResolvedStream>> {
        let tmdb_id = resolve_tmdb_id(
            &self.client,
            &self.cache,
            meta,
            self.tmdb_api_key.as_deref(),
        )
        .await;

        let is_tv = meta.media_type == "series" || season.is_some() || episode.is_some();
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);

        let mut entry_urls: Vec<String> = Vec::new();
        if let Some(tid) = tmdb_id {
            // Default global OllyEmbed route (no ?server=Hindi forcing).
            let primary = if is_tv {
                format!("{}/tv/{tid}/{s}/{e}", self.base_url)
            } else {
                format!("{}/movie/{tid}", self.base_url)
            };
            entry_urls.push(primary);
        }

        let is_local = self.base_url.contains("127.0.0.1") || self.base_url.contains("localhost");
        if !is_local {
            for tpl in self.get_global_templates(is_tv).await {
                if let Some(url) = expand_template(&tpl, &meta.imdb_id, tmdb_id, s, e) {
                    if !entry_urls.contains(&url) {
                        entry_urls.push(url);
                    }
                }
            }
        }

        if entry_urls.is_empty() {
            return Ok(Vec::new());
        }

        let origin = origin_from_url(&self.base_url);
        let referer = format!("{}/", self.base_url);
        let futs = entry_urls
            .into_iter()
            .take(4)
            .map(|url| self.scrape_embed_entry(url, referer.clone(), origin.clone(), meta, is_tv, s, e));

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for batch in futures_util::future::join_all(futs).await {
            for stream in batch {
                if seen.insert(stream.url.clone()) {
                    out.push(stream);
                }
            }
        }
        Ok(out)
    }

    async fn get_global_templates(&self, is_tv: bool) -> Vec<String> {
        let key = format!("{SERVERS_CACHE_KEY}:{}", if is_tv { "tv" } else { "movie" });
        if let Some(raw) = self.cache.get_kv(&key) {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
                if !list.is_empty() {
                    return list;
                }
            }
        }

        let mut fetched = Vec::new();
        if let Ok(resp) = self
            .client
            .get(&self.servers_api)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", format!("{}/", self.base_url))
            .header("Origin", &self.base_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(json) = resp.json::<Value>().await {
                    if let Some(arr) = json.get("servers").and_then(|v| v.as_array()) {
                        for srv in arr {
                            let label = format!(
                                "{} {}",
                                srv.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                srv.get("displayName").and_then(|v| v.as_str()).unwrap_or(""),
                            )
                            .to_ascii_lowercase();
                            // Skip regional-locked dub servers; pick fast global CDN routes.
                            if label.contains("hindi") || label.contains("tamil") || label.contains("telugu") {
                                continue;
                            }
                            let field = if is_tv { "tv_url" } else { "movie_url" };
                            if let Some(u) = srv.get(field).and_then(|v| v.as_str()) {
                                if u.starts_with("https://") {
                                    fetched.push(u.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        if !fetched.is_empty() {
            if let Ok(json) = serde_json::to_string(&fetched) {
                self.cache.put_kv(&key, &json, 6 * 3600);
            }
        }
        fetched
    }

    #[allow(clippy::too_many_arguments)]
    async fn scrape_embed_entry(
        &self,
        entry_url: String,
        referer: String,
        origin: Option<String>,
        meta: &CachedImdbMeta,
        is_tv: bool,
        season: u32,
        episode: u32,
    ) -> Vec<ResolvedStream> {
        if !self.is_allowed_url(&entry_url) {
            return Vec::new();
        }
        let html = match self.fetch_html(&entry_url, &referer, origin.as_deref()).await {
            Ok(h) => h,
            Err(e) => {
                debug!("OllyEmbed fetch miss ({entry_url}): {e}");
                return Vec::new();
            }
        };

        let page_origin = origin_from_url(&entry_url);
        let mut streams = self
            .build_and_verify_streams_from_html(
                &html,
                &entry_url,
                &entry_url,
                page_origin.clone(),
                meta,
                is_tv,
                season,
                episode,
            )
            .await;
        if !streams.is_empty() {
            return streams;
        }

        // Follow at most 1 nested player iframe hop (no heavy JS unpacking).
        for iframe_url in extract_iframe_urls(&html, &entry_url).into_iter().take(2) {
            if !self.is_allowed_url(&iframe_url) {
                continue;
            }
            if let Ok(sub_html) = self
                .fetch_html(&iframe_url, &entry_url, page_origin.as_deref())
                .await
            {
                let sub_origin = origin_from_url(&iframe_url);
                streams.extend(
                    self.build_and_verify_streams_from_html(
                        &sub_html,
                        &iframe_url,
                        &iframe_url,
                        sub_origin,
                        meta,
                        is_tv,
                        season,
                        episode,
                    )
                    .await,
                );
                if !streams.is_empty() {
                    break;
                }
            }
        }
        streams
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_and_verify_streams_from_html(
        &self,
        html: &str,
        page_url: &str,
        referer: &str,
        origin: Option<String>,
        meta: &CachedImdbMeta,
        is_tv: bool,
        season: u32,
        episode: u32,
    ) -> Vec<ResolvedStream> {
        let extracted: Vec<(String, bool)> = extract_player_streams(html, page_url)
            .into_iter()
            .filter(|(u, _)| self.is_allowed_url(u))
            .take(4)
            .collect();
        if extracted.is_empty() {
            return Vec::new();
        }
        let filename = if is_tv {
            format!("{} S{:02}E{:02}", meta.title, season, episode)
        } else {
            meta.title.clone()
        };

        // Preflight-verify candidates concurrently so fake/template/403 URLs never trigger early-exit
        // or poison the Stremio stream list.
        let checks = extracted.into_iter().map(|(url, is_hls)| {
            let referer_owned = referer.to_string();
            let origin_owned = origin.clone();
            async move {
                let (audio_language, is_dual) = self
                    .preflight_verify(&url, is_hls, &referer_owned, origin_owned.as_deref())
                    .await?;
                Some((url, is_hls, audio_language, is_dual))
            }
        });

        let mut out = Vec::new();
        for (url, is_hls, audio_language, is_dual) in futures_util::future::join_all(checks)
            .await
            .into_iter()
            .flatten()
        {
            out.push(ResolvedStream {
                provider: "OllyEmbed".to_string(),
                url,
                format: if is_hls { "HLS".to_string() } else { "MP4".to_string() },
                codec: "H.264".to_string(),
                audio_codec: "AAC".to_string(),
                audio_language,
                is_hindi: false,
                is_dual_audio: is_dual,
                height: 1080,
                file_size: None,
                filename: Some(filename.clone()),
                referer: Some(referer.to_string()),
                origin: origin.clone(),
                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                cookie: None,
                resource_id: None,
                is_dash: false,
                is_hls,
                is_torrent: false,
                cdn_rank: 96,
                known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            });
        }
        out
    }

    async fn preflight_verify(
        &self,
        url: &str,
        is_hls: bool,
        referer: &str,
        origin: Option<&str>,
    ) -> Option<(String, bool)> {
        let mut req = self
            .client
            .get(url)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", referer)
            .timeout(Duration::from_secs(2));
        if let Some(orig) = origin {
            req = req.header("Origin", orig);
        }
        if !is_hls {
            req = req.header("Range", "bytes=0-2047");
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            debug!("OllyEmbed rejected {url} (HTTP {})", resp.status());
            return None;
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = resp.bytes().await.ok()?;
        if bytes.is_empty() {
            return None;
        }
        if is_hls {
            let text = String::from_utf8_lossy(&bytes);
            if !text.trim_start().starts_with("#EXTM3U") {
                debug!("OllyEmbed rejected non-M3U8 body at {url}");
                return None;
            }
            let tracks = parse_hls_audio_tracks(&text);
            if tracks.is_empty() {
                return Some(("Unknown".to_string(), false));
            }
            let is_dual = tracks.len() >= 2;
            let has_en = tracks.iter().any(|(l, n)| {
                let nl = n.to_ascii_lowercase();
                matches!(l.as_str(), "en" | "eng" | "english")
                    || l.starts_with("en-")
                    || nl.contains("english")
            });
            if has_en {
                return Some(("English".to_string(), is_dual));
            }
            for (l, _) in &tracks {
                if matches!(l.as_str(), "ja" | "jpn" | "japanese") {
                    return Some(("Japanese".to_string(), is_dual));
                }
                if matches!(l.as_str(), "es" | "spa" | "spanish") {
                    return Some(("Spanish".to_string(), is_dual));
                }
                if matches!(l.as_str(), "fr" | "fre" | "french") {
                    return Some(("French".to_string(), is_dual));
                }
                if matches!(l.as_str(), "ko" | "kor" | "korean") {
                    return Some(("Korean".to_string(), is_dual));
                }
            }
            return Some(("Original".to_string(), is_dual));
        }
        if ct.contains("text/html") || ct.contains("application/json") || ct.starts_with("image/") {
            return None;
        }
        let first = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
        if matches!(first, Some(b'<') | Some(b'{')) {
            return None;
        }
        Some(("Unknown".to_string(), false))
    }

    async fn fetch_html(&self, url: &str, referer: &str, origin: Option<&str>) -> Result<String> {
        let mut req = self
            .client
            .get(url)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", referer)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(Duration::from_secs(3));
        if let Some(orig) = origin {
            req = req.header("Origin", orig);
        }
        Ok(req.send().await?.error_for_status()?.text().await?)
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

fn expand_template(
    tpl: &str,
    imdb_id: &str,
    tmdb_id: Option<u64>,
    season: u32,
    episode: u32,
) -> Option<String> {
    let mut s = tpl.to_string();
    if s.contains("{tmdb_id}") {
        s = s.replace("{tmdb_id}", &tmdb_id?.to_string());
    }
    if s.contains("{imdb_id}") {
        s = s.replace("{imdb_id}", imdb_id);
    }
    s = s
        .replace("{season}", &season.to_string())
        .replace("{episode}", &episode.to_string());
    Some(s)
}

/// Extract standard `.m3u8`/`.mp4` URLs from `<source>`, `<video>`, and JWPlayer/Video.js setups.
pub fn extract_player_streams(html: &str, page_url: &str) -> Vec<(String, bool)> {
    static PLAYER_FILE_RE: OnceLock<Regex> = OnceLock::new();
    let player_re = PLAYER_FILE_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:file|src|source)\s*[:=]\s*["']([^"']+\.(?:m3u8|mp4)[^"']*)["']"#).unwrap()
    });

    let base = Url::parse(page_url).ok();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_url = |raw: &str| {
        let cleaned = raw.replace(r"\/", "/").replace("&amp;", "&");
        let resolved = base
            .as_ref()
            .and_then(|b| b.join(&cleaned).ok())
            .map(|u| u.to_string())
            .unwrap_or(cleaned);
        let is_placeholder = resolved.contains('{')
            || resolved.contains('}')
            || resolved.contains("...")
            || resolved.contains("${")
            || {
                let low = resolved.to_ascii_lowercase();
                low.contains("%7b") || low.contains("%7d") || low.contains("example.invalid")
            };
        if is_placeholder || !(resolved.starts_with("http://") || resolved.starts_with("https://")) {
            return;
        }
        let is_hls = resolved.to_ascii_lowercase().contains(".m3u8");
        if seen.insert(resolved.clone()) {
            out.push((resolved, is_hls));
        }
    };

    {
        let doc = Html::parse_document(html);
        let sel = Selector::parse("source[src], video[src]").unwrap();
        for el in doc.select(&sel) {
            if let Some(src) = el.value().attr("src") {
                push_url(src);
            }
        }
    }

    for caps in player_re.captures_iter(html) {
        if let Some(m) = caps.get(1) {
            push_url(m.as_str());
        }
    }
    let (m3u8s, mp4s) = extract_media_urls(html);
    for u in m3u8s {
        push_url(&u);
    }
    for u in mp4s {
        push_url(&u);
    }

    out
}

pub fn extract_iframe_urls(html: &str, page_url: &str) -> Vec<String> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("iframe[src]").unwrap();
    let base = Url::parse(page_url).ok();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for el in doc.select(&sel) {
        let Some(src) = el.value().attr("src").map(str::trim) else { continue };
        if src.is_empty() || src == "about:blank" || src.starts_with("javascript:") {
            continue;
        }
        let resolved = base
            .as_ref()
            .and_then(|b| b.join(src).ok())
            .map(|u| u.to_string())
            .unwrap_or_else(|| src.to_string());
        let lower = resolved.to_ascii_lowercase();
        if lower.contains("googletagmanager")
            || lower.contains("doubleclick")
            || lower.contains("facebook.com")
        {
            continue;
        }
        if (lower.starts_with("http://") || lower.starts_with("https://")) && seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }
    out
}
