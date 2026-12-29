use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::embed_su::is_turnstile_challenge;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::ollyembed::{extract_iframe_urls, extract_player_streams};
use crate::providers::origin_from_url;
use anyhow::{anyhow, Result};
use regex::Regex;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

/// Native Rust scraper for SmashyStream (`embed.smashystream.com`).
/// Fetches `playere.php?tmdb=...` (or `/embed/{movie|tv}/...`), follows discovered player tab
/// URLs / iframes (max 2 hops), and extracts verified `.m3u8`/`.mp4` streams cleanly.
pub struct SmashyStreamClient {
    client: reqwest::Client,
    hosts: RwLock<Vec<String>>,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

impl SmashyStreamClient {
    pub fn new(
        client: reqwest::Client,
        base_url: String,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        let base = base_url.trim_end_matches('/').to_string();
        Self {
            client,
            hosts: RwLock::new(vec![base]),
            tmdb_api_key,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub fn update_hosts(&self, new_urls: Vec<String>) -> bool {
        let mut cleaned = Vec::new();
        for raw in new_urls {
            let trimmed = raw.trim().trim_end_matches('/').to_string();
            if !trimmed.is_empty() && !cleaned.contains(&trimmed) {
                cleaned.push(trimmed);
            }
        }
        if cleaned.is_empty() {
            return false;
        }
        *self.hosts.write().unwrap() = cleaned;
        true
    }

    pub fn hosts(&self) -> Vec<String> {
        self.hosts.read().unwrap().clone()
    }

    pub async fn fetch_streams(
        &self,
        meta: &CachedImdbMeta,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<ResolvedStream>> {
        let Some(tmdb_id) = resolve_tmdb_id(
            &self.client,
            &self.cache,
            meta,
            self.tmdb_api_key.as_deref(),
        )
        .await
        else {
            return Ok(Vec::new());
        };
        let is_tv = meta.media_type == "series" || season.is_some() || episode.is_some();
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);

        let hosts = self.hosts();
        let mut last_err = None;
        let mut entry_url = String::new();
        let mut html = String::new();
        for base_url in hosts {
            let candidate = if is_tv {
                format!("{base_url}/playere.php?tmdb={tmdb_id}&season={s}&episode={e}")
            } else {
                format!("{base_url}/playere.php?tmdb={tmdb_id}")
            };
            let referer = format!("{base_url}/");
            match self.fetch_html(&candidate, &referer).await {
                Ok(body) if !is_turnstile_challenge(&body) => {
                    entry_url = candidate;
                    html = body;
                    break;
                }
                Ok(_) => {
                    last_err = Some(anyhow!("SmashyStream HTTP 403 Turnstile challenge active"));
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if entry_url.is_empty() {
            return Err(last_err.unwrap_or_else(|| anyhow!("SmashyStream mirrors unavailable")));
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

        // Collect player tab data-url attributes plus standard iframe sources.
        let mut candidates = extract_player_tab_urls(&html, &entry_url);
        for iframe in extract_iframe_urls(&html, &entry_url) {
            if !candidates.contains(&iframe) {
                candidates.push(iframe);
            }
        }

        let mut seen_urls = HashSet::new();
        for tab_url in candidates.into_iter().take(3) {
            if !self.is_allowed_url(&tab_url) {
                continue;
            }
            match self.fetch_html(&tab_url, &entry_url).await {
                Ok(sub_html) => {
                    if is_turnstile_challenge(&sub_html) {
                        debug!("SmashyStream tab hit Turnstile: {tab_url}");
                        continue;
                    }
                    for st in self.extract_streams(&sub_html, &tab_url, &filename) {
                        if seen_urls.insert(st.url.clone()) {
                            streams.push(st);
                        }
                    }
                    if !streams.is_empty() {
                        break;
                    }
                }
                Err(e) => {
                    debug!("SmashyStream tab miss ({tab_url}): {e}");
                }
            }
        }
        Ok(streams)
    }

    fn extract_streams(&self, html: &str, page_url: &str, filename: &str) -> Vec<ResolvedStream> {
        let origin = origin_from_url(page_url);
        let referer = format!("{}/", page_url.trim_end_matches('/'));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (url, is_hls) in extract_player_streams(html, page_url) {
            if !self.is_allowed_url(&url) || !seen.insert(url.clone()) {
                continue;
            }
            out.push(ResolvedStream {
                provider: "SmashyStream".to_string(),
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
                cdn_rank: 89,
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
            return Err(anyhow!("SmashyStream HTTP {code}"));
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

/// Extract SmashyStream server tab endpoints (`data-url="..."` or `data-id="http..."`).
pub fn extract_player_tab_urls(html: &str, page_url: &str) -> Vec<String> {
    static TAB_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAB_RE.get_or_init(|| {
        Regex::new(r#"(?i)data-(?:url|src|link)\s*=\s*["']([^"']+)["']"#).unwrap()
    });
    let base = Url::parse(page_url).ok();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for caps in re.captures_iter(html) {
        let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        if raw.is_empty() || raw.starts_with('#') || raw.starts_with("javascript:") {
            continue;
        }
        let resolved = base
            .as_ref()
            .and_then(|b| b.join(raw).ok())
            .map(|u| u.to_string())
            .unwrap_or_else(|| raw.to_string());
        if (resolved.starts_with("http://") || resolved.starts_with("https://"))
            && seen.insert(resolved.clone())
        {
            out.push(resolved);
        }
    }
    out
}
