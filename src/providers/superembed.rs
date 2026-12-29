use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::embed_su::is_turnstile_challenge;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::ollyembed::{extract_iframe_urls, extract_player_streams};
use crate::providers::origin_from_url;
use anyhow::{anyhow, Result};
use regex::Regex;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

/// Native Rust scraper for SuperEmbed (`multiembed.mov`), supporting the `eval(function(h,u,n,t,e,r)...)`
/// hunter-packed script decoder ported from `luffy/core/decrypt.go` plus direct `.m3u8`/`.mp4` extraction.
/// Reports HTTP 403 / Turnstile blocks cleanly without bypassing bot checks.
pub struct SuperEmbedClient {
    client: reqwest::Client,
    base_url: String,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

impl SuperEmbedClient {
    pub fn new(
        client: reqwest::Client,
        base_url: String,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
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

        let entry_url = match (tmdb_id, is_tv) {
            (Some(tid), true) => format!("{}/?video_id={tid}&tmdb=1&s={s}&e={e}", self.base_url),
            (Some(tid), false) => format!("{}/?video_id={tid}&tmdb=1", self.base_url),
            (None, true) => format!("{}/?video_id={}&s={s}&e={e}", self.base_url, meta.imdb_id),
            (None, false) => format!("{}/?video_id={}", self.base_url, meta.imdb_id),
        };

        let referer = format!("{}/", self.base_url);
        let html = self.fetch_html(&entry_url, &referer).await?;
        if is_turnstile_challenge(&html) {
            return Err(anyhow!("SuperEmbed HTTP 403 Turnstile challenge active"));
        }

        let filename = if is_tv {
            format!("{} S{:02}E{:02}", meta.title, s, e)
        } else {
            meta.title.clone()
        };

        let mut streams = self.extract_streams(&html, &entry_url, &filename);
        if !streams.is_empty() {
            return Ok(streams);
        }

        // Follow at most 1 nested player iframe hop.
        for iframe in extract_iframe_urls(&html, &entry_url).into_iter().take(2) {
            if !self.is_allowed_url(&iframe) {
                continue;
            }
            match self.fetch_html(&iframe, &entry_url).await {
                Ok(sub_html) => {
                    if is_turnstile_challenge(&sub_html) {
                        debug!("SuperEmbed iframe hit Turnstile: {iframe}");
                        continue;
                    }
                    streams.extend(self.extract_streams(&sub_html, &iframe, &filename));
                    if !streams.is_empty() {
                        break;
                    }
                }
                Err(e) => {
                    debug!("SuperEmbed iframe miss ({iframe}): {e}");
                }
            }
        }
        Ok(streams)
    }

    fn extract_streams(&self, html: &str, page_url: &str, filename: &str) -> Vec<ResolvedStream> {
        let mut combined = html.to_string();
        if let Some(decoded) = extract_and_decode_hunter(html) {
            combined.push('\n');
            combined.push_str(&decoded);
        }
        let origin = origin_from_url(page_url);
        let referer = format!("{}/", page_url.trim_end_matches('/'));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (url, is_hls) in extract_player_streams(&combined, page_url) {
            if !self.is_allowed_url(&url) || !seen.insert(url.clone()) {
                continue;
            }
            out.push(ResolvedStream {
                provider: "SuperEmbed".to_string(),
                url,
                format: if is_hls { "HLS".to_string() } else { "MP4".to_string() },
                codec: "H.264".to_string(),
                audio_codec: "AAC".to_string(),
                audio_language: "Unknown".to_string(),
                is_hindi: false,
                is_dual_audio: false,
                height: 1080,
                file_size: None,
                filename: Some(filename.to_string()),
                referer: Some(referer.clone()),
                origin: origin.clone(),
                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                cookie: None,
                resource_id: None,
                is_dash: false,
                is_hls,
                is_torrent: false,
                cdn_rank: 90,
                known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            });
        }
        out
    }

    async fn fetch_html(&self, url: &str, referer: &str) -> Result<String> {
        let resp = self
            .client
            .get(url)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", referer)
            .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8")
            .timeout(Duration::from_secs(4))
            .send()
            .await?;
        let code = resp.status().as_u16();
        if code != 200 {
            return Err(anyhow!("SuperEmbed HTTP {code}"));
        }
        Ok(resp.text().await?)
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

/// Extract and decode `eval(function(h,u,n,t,e,r)...}('encoded', sep, 'charset', offset, base1, base2))`.
pub fn extract_and_decode_hunter(html: &str) -> Option<String> {
    static HUNTER_RE: OnceLock<Regex> = OnceLock::new();
    let re = HUNTER_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)eval\(function\(h,u,n,t,e,r\).*?\}\('(.+?)',\s*(\d+),\s*'(.+?)',\s*(\d+),\s*(\d+),\s*(\d+)\)"#,
        )
        .unwrap()
    });
    let caps = re.captures(html)?;
    let encoded = caps.get(1)?.as_str();
    let separator: u32 = caps.get(2)?.as_str().parse().ok()?;
    let charset = caps.get(3)?.as_str();
    let offset: i64 = caps.get(4)?.as_str().parse().ok()?;
    let base1: i64 = caps.get(5)?.as_str().parse().ok()?;
    let _base2: i64 = caps.get(6)?.as_str().parse().ok()?;
    if base1 <= 0 || charset.is_empty() {
        return None;
    }
    Some(hunter_decode(encoded, separator, charset, offset, base1))
}

pub fn hunter_decode(
    encoded: &str,
    separator: u32,
    charset: &str,
    offset: i64,
    base1: i64,
) -> String {
    let sep_char = char::from_u32(separator).unwrap_or(' ');
    let mut out = String::new();
    for chunk in encoded.split(sep_char) {
        if chunk.is_empty() {
            continue;
        }
        let mut val: i64 = 0;
        for ch in chunk.chars() {
            if let Some(pos) = charset.chars().position(|c| c == ch) {
                val = val.saturating_mul(base1).saturating_add(pos as i64);
            }
        }
        let code = val - offset;
        if code > 0 && code < 0x11_0000 {
            if let Some(c) = char::from_u32(code as u32) {
                out.push(c);
            }
        }
    }
    out
}
