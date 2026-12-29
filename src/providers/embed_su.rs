use crate::cache::{CacheStore, CachedImdbMeta, ResolvedStream, ResolvedSubtitle};
use crate::providers::cinemeta::resolve_tmdb_id;
use crate::providers::fourkhdhub::{validate_playback_url, DESKTOP_CHROME_UA};
use crate::providers::origin_from_url;
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as B64_STD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use regex::Regex;
use serde::Deserialize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::debug;
use url::Url;

pub struct EmbedSuClient {
    client: reqwest::Client,
    embed_su_base: String,
    vidsrc_base: String,
    tmdb_api_key: Option<String>,
    cache: Arc<CacheStore>,
    allow_insecure_test_upstream: bool,
}

#[derive(Debug, Deserialize)]
struct EmbedSuApiResponse {
    source: Option<String>,
    #[serde(default)]
    subtitles: Vec<EmbedSuSubtitle>,
}

#[derive(Debug, Deserialize)]
struct EmbedSuSubtitle {
    file: Option<String>,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VidsrcSubtitleTrack {
    file: Option<String>,
    label: Option<String>,
}

impl EmbedSuClient {
    pub fn new(
        client: reqwest::Client,
        embed_su_base: String,
        vidsrc_base: String,
        tmdb_api_key: Option<String>,
        cache: Arc<CacheStore>,
        allow_insecure_test_upstream: bool,
    ) -> Self {
        Self {
            client,
            embed_su_base: embed_su_base.trim_end_matches('/').to_string(),
            vidsrc_base: vidsrc_base.trim_end_matches('/').to_string(),
            tmdb_api_key,
            cache,
            allow_insecure_test_upstream,
        }
    }

    pub async fn fetch_streams_and_subs(
        &self,
        meta: &CachedImdbMeta,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)> {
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

        let mut last_err: Option<anyhow::Error> = None;

        // 1. Primary: Embed.su (window.vConfig -> /api/e/{apiHash})
        if let Some(tid) = tmdb_id {
            let embed_url = if is_tv {
                format!("{}/embed/tv/{tid}/{s}/{e}", self.embed_su_base)
            } else {
                format!("{}/embed/movie/{tid}", self.embed_su_base)
            };
            match self.try_embed_su(&embed_url, meta, is_tv, s, e).await {
                Ok(pair) if !pair.0.is_empty() => return Ok(pair),
                Ok(_) => {}
                Err(err) => {
                    debug!("Embed.su miss ({embed_url}): {err}");
                    last_err = Some(err);
                }
            }
        }

        // 2. Fallback: VidSrc -> cloudnestra.com/rcp/ -> /prorcp/ (honest Turnstile bailout)
        let id_str = tmdb_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| meta.imdb_id.clone());
        let vidsrc_url = if is_tv {
            format!("{}/embed/tv/{id_str}/{s}-{e}", self.vidsrc_base)
        } else {
            format!("{}/embed/movie/{id_str}", self.vidsrc_base)
        };
        match self.try_vidsrc(&vidsrc_url, meta, is_tv, s, e).await {
            Ok(pair) if !pair.0.is_empty() => return Ok(pair),
            Ok(_) => Ok((Vec::new(), Vec::new())),
            Err(err) => {
                debug!("VidSrc fallback miss ({vidsrc_url}): {err}");
                Err(last_err.unwrap_or(err))
            }
        }
    }

    async fn try_embed_su(
        &self,
        embed_url: &str,
        meta: &CachedImdbMeta,
        is_tv: bool,
        s: u32,
        e: u32,
    ) -> Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)> {
        let html = self
            .fetch_html(embed_url, &format!("{}/", self.embed_su_base))
            .await?;
        let api_hash = extract_embed_su_api_hash(&html)
            .ok_or_else(|| anyhow!("Embed.su vConfig not found (JS redirect/anti-adblock page)"))?;

        let api_url = format!("{}/api/e/{api_hash}", self.embed_su_base);
        let resp = self
            .client
            .get(&api_url)
            .header("User-Agent", DESKTOP_CHROME_UA)
            .header("Referer", embed_url)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(4))
            .send()
            .await?;
        let code = resp.status().as_u16();
        if code != 200 {
            return Err(anyhow!("Embed.su api HTTP {code}"));
        }
        let payload: EmbedSuApiResponse = resp.json().await?;
        let source = payload
            .source
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty() && self.is_allowed_url(u))
            .ok_or_else(|| anyhow!("Embed.su api returned no valid source URL"))?;

        let is_hls = source.to_ascii_lowercase().contains(".m3u8");
        let referer = format!("{}/", self.embed_su_base);
        let origin = origin_from_url(&self.embed_su_base);
        let filename = format_filename(meta, is_tv, s, e);

        let stream = ResolvedStream {
            provider: "EmbedSu".to_string(),
            url: source,
            format: if is_hls { "HLS".to_string() } else { "MP4".to_string() },
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "Unknown".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height: 1080,
            file_size: None,
            filename: Some(filename),
            referer: Some(referer.clone()),
            origin: origin.clone(),
            user_agent: Some(DESKTOP_CHROME_UA.to_string()),
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls,
            is_torrent: false,
            cdn_rank: 92,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };

        let subs = payload
            .subtitles
            .into_iter()
            .filter_map(|sub| {
                let file = sub.file?.trim().to_string();
                if file.is_empty() || !self.is_allowed_url(&file) {
                    return None;
                }
                let label = sub.label.unwrap_or_else(|| "Unknown".to_string());
                Some(ResolvedSubtitle {
                    provider: "EmbedSu".to_string(),
                    url: file,
                    language: normalize_sub_lang(&label),
                    label,
                    referer: Some(referer.clone()),
                    origin: origin.clone(),
                    user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                    cookie: None,
                })
            })
            .collect();

        Ok((vec![stream], subs))
    }

    async fn try_vidsrc(
        &self,
        start_url: &str,
        meta: &CachedImdbMeta,
        is_tv: bool,
        s: u32,
        e: u32,
    ) -> Result<(Vec<ResolvedStream>, Vec<ResolvedSubtitle>)> {
        let mut current = start_url.to_string();
        let mut referer = format!("{}/", self.vidsrc_base);

        // Follow up to 3 iframe hops to reach cloudnestra.com/rcp/...
        let mut cloud_url: Option<String> = None;
        let mut cloud_html = String::new();
        for _ in 0..3 {
            let html = self.fetch_html(&current, &referer).await?;
            if is_turnstile_challenge(&html) {
                return Err(anyhow!("VidSrc/Cloudnestra HTTP 403 Turnstile challenge active"));
            }
            if current.contains("/rcp/") {
                cloud_url = Some(current.clone());
                cloud_html = html;
                break;
            }
            if let Some(cu) = extract_cloudnestra_rcp_url(&html) {
                if !self.is_allowed_url(&cu) {
                    return Err(anyhow!("Cloudnestra URL rejected by SSRF guard"));
                }
                let body = self.fetch_html(&cu, &current).await?;
                if is_turnstile_challenge(&body) {
                    return Err(anyhow!("VidSrc/Cloudnestra HTTP 403 Turnstile challenge active"));
                }
                cloud_url = Some(cu);
                cloud_html = body;
                break;
            }
            if let Some(next_iframe) = extract_first_iframe(&html, &current) {
                if next_iframe == current || !self.is_allowed_url(&next_iframe) {
                    break;
                }
                referer = current;
                current = next_iframe;
            } else {
                break;
            }
        }

        let Some(rcp_url) = cloud_url else {
            return Err(anyhow!("VidSrc player iframe not found"));
        };
        let rcp_origin = origin_from_url(&rcp_url).unwrap_or_else(|| "https://cloudnestra.com".to_string());
        let prorcp_path = extract_prorcp_path(&cloud_html)
            .ok_or_else(|| anyhow!("VidSrc prorcp path missing"))?;
        let prorcp_url = format!("{rcp_origin}{prorcp_path}");
        let prorcp_html = self.fetch_html(&prorcp_url, &format!("{rcp_origin}/")).await?;
        if is_turnstile_challenge(&prorcp_html) {
            return Err(anyhow!("VidSrc/Cloudnestra HTTP 403 Turnstile challenge active"));
        }

        let m3u8_url = extract_cloudnestra_m3u8(&prorcp_html)
            .ok_or_else(|| anyhow!("VidSrc prorcp yielded no m3u8"))?;
        if !self.is_allowed_url(&m3u8_url) {
            return Err(anyhow!("VidSrc m3u8 rejected by SSRF guard"));
        }

        let rcp_ref = format!("{rcp_origin}/");
        let stream = ResolvedStream {
            provider: "VidSrc".to_string(),
            url: m3u8_url,
            format: "HLS".to_string(),
            codec: "H.264".to_string(),
            audio_codec: "AAC".to_string(),
            audio_language: "Unknown".to_string(),
            is_hindi: false,
            is_dual_audio: false,
            height: 1080,
            file_size: None,
            filename: Some(format_filename(meta, is_tv, s, e)),
            referer: Some(rcp_ref.clone()),
            origin: Some(rcp_origin.clone()),
            user_agent: Some(DESKTOP_CHROME_UA.to_string()),
            cookie: None,
            resource_id: None,
            is_dash: false,
            is_hls: true,
            is_torrent: false,
            cdn_rank: 88,
            known_size: None, extra_headers: Vec::new(),
                visual_tags: Vec::new(),
            };

        let mut subs = Vec::new();
        if let Some(hash) = extract_rcp_hash(&rcp_url) {
            let sub_url = format!("{rcp_origin}/ajax/embed/episode/{hash}/subtitles");
            if let Ok(resp) = self
                .client
                .get(&sub_url)
                .header("User-Agent", DESKTOP_CHROME_UA)
                .header("Referer", &rcp_url)
                .header("X-Requested-With", "XMLHttpRequest")
                .timeout(Duration::from_secs(3))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(tracks) = resp.json::<Vec<VidsrcSubtitleTrack>>().await {
                        for t in tracks {
                            let Some(file) = t.file.filter(|f| !f.is_empty() && self.is_allowed_url(f)) else {
                                continue;
                            };
                            let label = t.label.unwrap_or_else(|| "Unknown".to_string());
                            subs.push(ResolvedSubtitle {
                                provider: "VidSrc".to_string(),
                                url: file,
                                language: normalize_sub_lang(&label),
                                label,
                                referer: Some(rcp_ref.clone()),
                                origin: Some(rcp_origin.clone()),
                                user_agent: Some(DESKTOP_CHROME_UA.to_string()),
                                cookie: None,
                            });
                        }
                    }
                }
            }
        }

        Ok((vec![stream], subs))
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
            return Err(anyhow!("Embed HTTP {code}"));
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

/// Port of `DecryptEmbedSu` vConfig hash decoding:
/// `window.vConfig = JSON.parse(atob('...'))` -> `hash = p0.p1` -> b64decode each -> reverse both -> concat -> b64decode -> split('.')[0].
pub fn extract_embed_su_api_hash(html: &str) -> Option<String> {
    static VCONFIG_RE: OnceLock<Regex> = OnceLock::new();
    let re = VCONFIG_RE.get_or_init(|| {
        Regex::new(r#"window\.vConfig\s*=\s*JSON\.parse\(atob\(['"]([A-Za-z0-9+/=_-]+)['"]\)\)"#).unwrap()
    });
    let caps = re.captures(html)?;
    let b64 = caps.get(1)?.as_str();
    let cfg_bytes = decode_b64_flex(b64)?;
    let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).ok()?;
    let hash = cfg_json.get("hash")?.as_str()?;
    decode_embed_su_hash(hash)
}

pub fn decode_embed_su_hash(hash: &str) -> Option<String> {
    let (p1_raw, p2_raw) = hash.trim().split_once('.')?;
    let d1 = String::from_utf8(decode_b64_flex(p1_raw)?).ok()?;
    let d2 = String::from_utf8(decode_b64_flex(p2_raw)?).ok()?;
    let combined: String = d1
        .chars()
        .rev()
        .chain(d2.chars().rev())
        .collect();
    let server_hash = String::from_utf8(decode_b64_flex(&combined)?).ok()?;
    let api_hash = server_hash.split('.').next()?.trim();
    if api_hash.is_empty() {
        None
    } else {
        Some(api_hash.to_string())
    }
}

pub fn is_turnstile_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("cf-turnstile")
        || lower.contains("/rcp_verify")
        || lower.contains("challenges.cloudflare.com/turnstile")
}

pub fn extract_cloudnestra_rcp_url(html: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:src|href)=["'](?:(?:https?:)?//)?(cloudnestra\.com/rcp/[^"'?#]+)"#).unwrap()
    });
    let m = re.captures(html)?.get(1)?.as_str();
    Some(format!("https://{m}"))
}

pub fn extract_prorcp_path(html: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"src:\s*['"](/prorcp/[^'"]+)['"]"#).unwrap());
    Some(re.captures(html)?.get(1)?.as_str().to_string())
}

pub fn extract_cloudnestra_m3u8(html: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"file:\s*"(https?://[^"]+)""#).unwrap());
    let raw = re.captures(html)?.get(1)?.as_str();
    let mut url = raw.trim().to_string();
    for ph in ["{v1}", "{v2}", "{v3}", "{v4}"] {
        url = url.replace(ph, "cloudnestra.com");
    }
    if let Some((first, _)) = url.split_once(" or ") {
        url = first.trim().to_string();
    }
    if url.to_ascii_lowercase().contains(".m3u8") {
        Some(url)
    } else {
        None
    }
}

fn extract_first_iframe(html: &str, base_url: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?i)<iframe[^>]+src=["']([^"'#]+)["']"#).unwrap()
    });
    let raw = re.captures(html)?.get(1)?.as_str().trim();
    if raw.is_empty() || raw == "about:blank" {
        return None;
    }
    if raw.starts_with("//") {
        return Some(format!("https:{raw}"));
    }
    Url::parse(base_url)
        .and_then(|b| b.join(raw))
        .map(|u| u.to_string())
        .ok()
}

fn extract_rcp_hash(url_str: &str) -> Option<String> {
    let u = Url::parse(url_str).ok()?;
    let segs: Vec<&str> = u.path().trim_matches('/').split('/').collect();
    if segs.len() >= 2 && segs[segs.len() - 2] == "rcp" {
        Some(segs[segs.len() - 1].to_string())
    } else {
        None
    }
}

fn decode_b64_flex(raw: &str) -> Option<Vec<u8>> {
    B64_STD
        .decode(raw.as_bytes())
        .or_else(|_| URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=').as_bytes()))
        .ok()
}

fn normalize_sub_lang(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    if lower.contains("english") || lower == "eng" || lower == "en" {
        "eng".to_string()
    } else if lower.contains("spanish") {
        "spa".to_string()
    } else if lower.contains("french") {
        "fre".to_string()
    } else if lower.contains("japanese") {
        "jpn".to_string()
    } else {
        label.trim().to_string()
    }
}

fn format_filename(meta: &CachedImdbMeta, is_tv: bool, s: u32, e: u32) -> String {
    if is_tv {
        format!("{} S{:02}E{:02}", meta.title, s, e)
    } else {
        meta.title.clone()
    }
}
