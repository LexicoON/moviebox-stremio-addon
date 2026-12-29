use crate::cache::ResolvedStream;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioStream {
    pub name: String,
    pub description: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior_hints: Option<StremioBehaviorHints>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StremioBehaviorHints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binge_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_web_ready: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StremioSubtitle {
    pub id: String,
    pub url: String,
    pub lang: String,
}

pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTier {
    English,
    Original,
    Unknown,
    BannedRegional,
}

/// Classify a stream into the global "English-First, Original-Second" audio matrix:
/// - Tier 1 (English / Dual-Audio English confirmed): +1000
/// - Tier 2 (Original: Japanese, Spanish, French, Korean, or Original): +800
/// - Tier 3 (Unknown / no metadata): +500
/// - Banned regional-only (Hindi, Tamil, Telugu without English): -1000
pub fn classify_audio_tier(stream: &ResolvedStream) -> AudioTier {
    let lang_lower = stream.audio_language.to_ascii_lowercase();
    let fname_lower = stream
        .filename
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let combined = format!("{lang_lower} {fname_lower}");

    let has_token = |tokens: &[&str]| -> bool {
        combined
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| !t.is_empty() && tokens.contains(&t))
    };

    let is_english_confirmed = has_token(&["english", "eng", "en"])
        || combined.contains("eng dub")
        || combined.contains("english dub");
    let is_banned_regional = stream.is_hindi
        || has_token(&["hindi", "hin", "hi", "tamil", "tam", "telugu", "tel"]);
    let is_original = has_token(&[
        "japanese", "jpn", "ja", "spanish", "spa", "es", "french", "fre", "fr", "korean", "kor",
        "ko", "original", "sub", "latino", "latam",
    ]);

    if is_english_confirmed {
        // Tier 1: English or Dual/Multi-Audio with confirmed English track.
        AudioTier::English
    } else if is_banned_regional {
        // Pure regional-only track (no confirmed English).
        AudioTier::BannedRegional
    } else if is_original {
        AudioTier::Original
    } else {
        AudioTier::Unknown
    }
}

/// True when a stream is a fast Tier-1 1080p+ English HLS/MP4 hit suitable for early-exit return.
pub fn is_fast_english_1080p_hit(stream: &ResolvedStream) -> bool {
    if classify_audio_tier(stream) != AudioTier::English || stream.height < 1080 {
        return false;
    }
    let fmt = stream.format.to_ascii_uppercase();
    stream.is_hls || fmt == "HLS" || fmt == "M3U8" || fmt == "MP4"
}

/// True when a stream qualifies to arm the 800ms soft-grace timer:
/// 1080p+ English (Tier 1) or Original (Tier 2) HLS/MP4 stream.
pub fn is_soft_grace_hit(stream: &ResolvedStream) -> bool {
    let tier = classify_audio_tier(stream);
    if !matches!(tier, AudioTier::English | AudioTier::Original) || stream.height < 1080 {
        return false;
    }
    let fmt = stream.format.to_ascii_uppercase();
    stream.is_hls || fmt == "HLS" || fmt == "M3U8" || fmt == "MP4"
}

/// Build the canonical Stremio `bingeGroup` identifier for automatic failover across streams:
/// - Movie:  `moviebox-addon|movie|{imdb_id}`
/// - Series: `moviebox-addon|series|{imdb_id}|{season}|{episode}`
pub fn build_binge_group(
    media_type: &str,
    imdb_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
) -> String {
    match (season, episode) {
        (Some(s), Some(e)) if media_type.eq_ignore_ascii_case("series") => {
            format!("moviebox-addon|series|{imdb_id}|{s}|{e}")
        }
        _ => format!("moviebox-addon|{}|{imdb_id}", media_type.to_ascii_lowercase()),
    }
}

pub fn score_stream_for_webos(stream: &ResolvedStream, preferred_audio: &[String]) -> i32 {
    score_stream_for_webos_with_cap(stream, preferred_audio, Some(DEFAULT_MAX_FILE_SIZE_BYTES))
}

pub fn is_latino_stream(stream: &ResolvedStream) -> bool {
    let lang_lower = stream.audio_language.to_ascii_lowercase();
    let fname_lower = stream
        .filename
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let combined = format!("{lang_lower} {fname_lower}");
    combined.contains("latino")
        || combined.contains("latam")
        || combined.contains("es-la")
        || combined.contains("es_la")
        || combined.contains("esla")
}

pub fn is_spanish_stream(stream: &ResolvedStream) -> bool {
    if is_latino_stream(stream) {
        return true;
    }
    let lang_lower = stream.audio_language.to_ascii_lowercase();
    let fname_lower = stream
        .filename
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let combined = format!("{lang_lower} {fname_lower}");
    combined.contains("español")
        || combined.contains("espanol")
        || combined.contains("castellano")
        || combined.contains("es-es")
        || combined.contains("es_es")
        || combined
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| matches!(t, "spanish" | "spa" | "es"))
}

pub fn score_stream_for_webos_with_cap(
    stream: &ResolvedStream,
    preferred_audio: &[String],
    max_file_size_bytes: Option<u64>,
) -> i32 {
    let tier = classify_audio_tier(stream);
    let mut score: i32 = match tier {
        AudioTier::English => 1000,
        AudioTier::Original => 800,
        AudioTier::Unknown => 500,
        AudioTier::BannedRegional => -1000,
    };

    // Spanish/Latino priority boost when PREFERRED_AUDIO includes es / es-la / spa / spanish / latino.
    // Default test configs with ["en", "original"] keep English-First ordering intact.
    let prefer_spanish = preferred_audio.iter().any(|p| {
        let pl = p.trim().to_ascii_lowercase();
        matches!(pl.as_str(), "es" | "es-la" | "es_la" | "es-es" | "spa" | "spanish" | "latino" | "latam")
    });
    if prefer_spanish && tier != AudioTier::BannedRegional {
        if is_latino_stream(stream) {
            score += 400;
        } else if is_spanish_stream(stream) {
            score += 300;
        } else if stream.is_dual_audio {
            score += 40;
        }
    }

    // Aniwatch-API receives +1000 base tier priority across both English Dub and Sub anime streams.
    if stream.provider == "Aniwatch" && tier == AudioTier::Original {
        score += 200;
    }

    // Dual-audio with confirmed English gets a slight tie-break over single-track English.
    if tier == AudioTier::English && stream.is_dual_audio {
        score += 15;
    }

    // Hardware codec & container compatibility
    let vcodec = stream.codec.to_ascii_uppercase();
    let acodec = stream.audio_codec.to_ascii_uppercase();
    let fmt = stream.format.to_ascii_uppercase();

    if vcodec.contains("H.264") || vcodec.contains("AVC") || vcodec.contains("X264") {
        score += 80;
    } else if vcodec.contains("HEVC") || vcodec.contains("H.265") || vcodec.contains("X265") {
        score += 72;
    } else if vcodec.contains("AV1") {
        score -= 60;
    }

    if acodec.contains("AAC") || acodec.contains("AC3") || acodec.contains("EAC3") {
        score += 40;
    } else if acodec.contains("DTS") || acodec.contains("TRUEHD") {
        score -= 35;
    }

    if fmt == "MP4" {
        score += 45;
    } else if fmt == "HLS" || fmt == "M3U8" {
        score += 40;
    } else if fmt == "MKV" {
        score += 32;
    } else if fmt == "DASH" {
        score += 12;
    }

    // Resolution & smart max file-size cap
    score += match stream.height {
        2160.. => 120,
        1080..=2159 => 96,
        720..=1079 => 64,
        _ => 24,
    };
    if let (Some(sz), Some(cap)) = (stream.file_size, max_file_size_bytes) {
        if sz > cap {
            score -= 220;
            if sz > cap.saturating_mul(2) {
                score -= 60;
            }
        } else if sz <= (cap * 7 / 10) && stream.height >= 720 {
            score += 20;
        }
    }

    // Upstream CDN rank
    score += stream.cdn_rank / 4;

    score
}

pub fn rank_streams(streams: Vec<ResolvedStream>, preferred_audio: &[String]) -> Vec<ResolvedStream> {
    rank_streams_with_cap(streams, preferred_audio, Some(DEFAULT_MAX_FILE_SIZE_BYTES))
}

pub fn rank_streams_with_cap(
    mut streams: Vec<ResolvedStream>,
    preferred_audio: &[String],
    max_file_size_bytes: Option<u64>,
) -> Vec<ResolvedStream> {
    streams.sort_by(|a, b| {
        let sb = score_stream_for_webos_with_cap(b, preferred_audio, max_file_size_bytes);
        let sa = score_stream_for_webos_with_cap(a, preferred_audio, max_file_size_bytes);
        sb.cmp(&sa)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.cdn_rank.cmp(&a.cdn_rank))
    });
    streams
}

pub fn is_english_subtitle(lang: &str) -> bool {
    let l = lang.trim().to_ascii_lowercase();
    l == "en"
        || l == "eng"
        || l == "english"
        || l.starts_with("en-")
        || l.starts_with("en_")
        || l.contains("english")
}

/// Filter out banned regional-only streams when global English/Original/Unknown streams exist.
/// When `hindi_only` is explicitly false (global default), regional-only tracks stay out unless
/// nothing else is available; when `hindi_only` is explicitly true, keep Hindi if present.
pub fn filter_preferred_hindi_streams(
    streams: Vec<ResolvedStream>,
    hindi_only: bool,
) -> Vec<ResolvedStream> {
    if hindi_only {
        let has_hindi = streams.iter().any(|s| {
            s.is_hindi || s.audio_language.to_ascii_lowercase().contains("hindi")
        });
        if !has_hindi {
            return streams;
        }
        return streams
            .into_iter()
            .filter(|s| s.is_hindi || s.audio_language.to_ascii_lowercase().contains("hindi"))
            .collect();
    }

    let has_global = streams
        .iter()
        .any(|s| classify_audio_tier(s) != AudioTier::BannedRegional);
    if has_global {
        streams
            .into_iter()
            .filter(|s| classify_audio_tier(s) != AudioTier::BannedRegional)
            .collect()
    } else {
        streams
    }
}

/// Sort subtitles globally so English tracks always lead the Stremio subtitle array.
pub fn sort_subtitles_english_first(mut subs: Vec<StremioSubtitle>) -> Vec<StremioSubtitle> {
    subs.sort_by_key(|s| (!is_english_subtitle(&s.lang), s.lang.to_ascii_lowercase()));
    subs
}

/// Normalizes raw provider dub labels into canonical labels that both the
/// built-in ranking (Latino/Spanish boost) and external aggregators like
/// AIOStreams can recognize. Observed MovieBox dub `lanName` values:
/// "Original Audio", "Spanish sub", "esla dub" (Spanish-LA dub).
pub fn canonical_audio_label(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "Unknown".to_string();
    }
    let has = |needle: &str| lower.contains(needle);
    if has("esla") || has("latino") || has("latam") || has("es-la") || has("es_la") || has("es-419") {
        return "Latino".to_string();
    }
    if has("spanish") && has("sub") {
        return "Spanish sub".to_string();
    }
    if has("espa") || has("castellano") || has("es-es") || has("es_es") || has("spanish") || has("spa") {
        return "Spanish".to_string();
    }
    if has("original") {
        return "Original".to_string();
    }
    if has("hindi") {
        return "Hindi".to_string();
    }
    if has("multi") {
        return "Multi Audio".to_string();
    }
    if has("dual") {
        return "Dual Audio".to_string();
    }
    if has("english") || has("inglés") || has("ingles") {
        return "English".to_string();
    }
    if has("japanese") || has("japon") || has("jpn") {
        return "Japanese".to_string();
    }
    raw.trim().to_string()
}

fn sanitize_title_for_filename(title: &str) -> String {
    let mapped: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '.' })
        .collect();
    mapped
        .split('.')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

fn codec_token(codec: &str) -> String {
    let lower = codec.to_ascii_lowercase().replace(['.', ' ', '-'], "");
    match lower.as_str() {
        "h264" | "avc" | "x264" => "h264".to_string(),
        "hevc" | "h265" | "x265" => "HEVC".to_string(),
        "av1" => "AV1".to_string(),
        "" => String::new(),
        other => other.to_ascii_uppercase(),
    }
}

fn language_token(label: &str) -> Option<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "original"
        || lower == "original audio"
        || lower == "unknown"
        || lower.contains("multi / unknown")
        || lower == "multi audio/unknown"
    {
        if lower.contains("multi") {
            return Some("Multi.Audio".to_string());
        }
        return None;
    }
    if lower.contains("spanish") && lower.contains("sub") {
        return Some("Spanish.sub".to_string());
    }
    if lower.starts_with("latino") || lower.starts_with("esla") || lower.contains("latam") {
        return Some("Latino".to_string());
    }
    if lower.starts_with("spanish") {
        return Some("Spanish".to_string());
    }
    if lower.starts_with("english") {
        return Some("English".to_string());
    }
    if lower.starts_with("multi") {
        return Some("Multi.Audio".to_string());
    }
    if lower.starts_with("dual") {
        return Some("Dual.Audio".to_string());
    }
    if lower.starts_with("hindi") {
        return Some("Hindi".to_string());
    }
    if lower.starts_with("japanese") {
        return Some("Japanese".to_string());
    }
    let token = sanitize_title_for_filename(trimmed);
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Builds an AIOStreams-friendly release-style filename hint so aggregators can
/// parse title / year / SxxExx / resolution / codec / language from streams
/// whose native name+description are not release-shaped (e.g. MovieBox).
/// Clean a provider release name so Nuvio/OpenSubtitles/USS can match subtitles to it.
fn sanitize_behavior_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_matches(|c| c == '/' || c == '\\');
    let base = trimmed.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(trimmed).trim();
    let mut out: String = base.chars().take(180).collect();
    if !out.is_empty() {
        // keep it as a filename: no path traversal
        out = out.replace("..", ".");
    }
    out
}

fn build_parse_hint_filename(
    title: &str,
    year: Option<u16>,
    media_type: &str,
    season: Option<u32>,
    episode: Option<u32>,
    stream: &ResolvedStream,
    provider_code: &str,
) -> Option<String> {
    let t = sanitize_title_for_filename(title);
    if t.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = vec![t];
    if media_type.eq_ignore_ascii_case("series") {
        if let (Some(s), Some(e)) = (season, episode) {
            parts.push(format!("S{:02}E{:02}", s, e));
        }
    } else if let Some(y) = year {
        parts.push(y.to_string());
    }
    if stream.height > 0 {
        parts.push(format!("{}p", stream.height));
    }
    let c = codec_token(&stream.codec);
    if !c.is_empty() {
        parts.push(c);
    }
    if let Some(lang) = language_token(&stream.audio_language) {
        parts.push(lang);
    }
    let mut base = parts.join(".");
    let group: String = provider_code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if !group.is_empty() {
        base.push('-');
        base.push_str(&group);
    }
    let ext = if stream.format.to_ascii_uppercase().contains("MP4") {
        "mp4"
    } else {
        "mkv"
    };
    Some(format!("{base}.{ext}"))
}

pub fn format_stremio_stream(
    stream: &ResolvedStream,
    proxy_play_url: String,
    cache_hit: bool,
) -> StremioStream {
    format_stremio_stream_inner(stream, proxy_play_url, cache_hit, None, None)
}

pub fn format_stremio_stream_for_content(
    stream: &ResolvedStream,
    proxy_play_url: String,
    cache_hit: bool,
    media_type: &str,
    imdb_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
    title_hint: Option<&str>,
    year_hint: Option<u16>,
) -> StremioStream {
    let binge = build_binge_group(media_type, imdb_id, season, episode);
    let hint = title_hint.map(|t| (t, year_hint, media_type, season, episode));
    format_stremio_stream_inner(stream, proxy_play_url, cache_hit, Some(binge), hint)
}

fn hdr_tags_from(is_torrent: bool, filename: &str, visual_tags: &[String]) -> Vec<String> {
    let mut tags = visual_tags.to_vec();
    if !is_torrent {
        return tags;
    }
    let hay = filename
        .to_ascii_uppercase()
        .replace(['.', '_', '-', '[', ']', '(', ')'], " ");
    let mut add = |t: &str| {
        if !tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            tags.push(t.to_string());
        }
    };
    if hay.contains("HDR10+") || hay.contains("HDR10PLUS") {
        add("HDR10+");
    } else if hay.contains("HDR10") {
        add("HDR10");
    } else if hay.contains("HDR") {
        add("HDR");
    }
    if hay.contains("DOLBY VISION") || hay.contains("DOVI") || hay.contains(" DV ") || hay.starts_with("DV ") {
        add("DV");
    }
    tags
}

fn torrent_hdr_tags(stream: &ResolvedStream) -> Vec<String> {
    hdr_tags_from(stream.is_torrent, stream.filename.as_deref().unwrap_or(""), &stream.visual_tags)
}


fn format_stremio_stream_inner(
    stream: &ResolvedStream,
    proxy_play_url: String,
    cache_hit: bool,
    explicit_binge_group: Option<String>,
    parse_hint: Option<(&str, Option<u16>, &str, Option<u32>, Option<u32>)>,
) -> StremioStream {
    let res_badge = match stream.height {
        2160.. => "4K 2160p".to_string(),
        1080..=2159 => "1080p".to_string(),
        720..=1079 => "720p".to_string(),
        480..=719 => "480p".to_string(),
        360..=479 => "360p".to_string(),
        h if h > 0 => format!("{h}p"),
        _ => "HD".to_string(),
    };

    let audio_badge: String = if is_latino_stream(stream) {
        "Latino".to_string()
    } else {
        match classify_audio_tier(stream) {
            AudioTier::English if stream.is_dual_audio => "English • Dual-Audio".to_string(),
            AudioTier::English => "English".to_string(),
            AudioTier::Original => {
                if stream.audio_language.is_empty() {
                    "Original".to_string()
                } else {
                    stream.audio_language.clone()
                }
            }
            AudioTier::Unknown => "Multi / Unknown".to_string(),
            AudioTier::BannedRegional => stream.audio_language.clone(),
        }
    };

    let speed_icon = if cache_hit { "⚡" } else { "▶" };
    let short_prov = match stream.provider.as_str() {
        "MovieBox" => "MB",
        "Dramachi" => "DR",
        "4KHDHub" => "4KH",
        "OllyEmbed" => "OE",
        "Kari-MovySX" => "K-MX",
        "Kari-VidGold" => "K-VG",
        "EmbedSu" => "ES",
        "VidSrc" => "VS",
        "Aniwatch" => "AW",
        "SuperEmbed" => "SE",
        "SmashyStream" => "SM",
        "Consumet" => "CN",
        "Videasy" => "VE",
        "Vidora" => "VD",
        "Catflix" => "CF",
        "Miruro" => "MR",
        "HackTorrent" => "HT",
        "Torrentio" => "TIO",
        other => other,
    };

    let torrent_badge = if stream.is_torrent { "🧲 " } else { "" };
    // AIOStreams-style presentation that mirrors the NovaStream custom formatter, so the addon
    // looks identical when used standalone (no AIO in front).
    let aio_res = match stream.height {
        h if h >= 2160 => "✨ 4K".to_string(),
        h if h >= 1440 => "📀 2K".to_string(),
        h if h >= 1080 => "🧿 1080p".to_string(),
        h if h >= 720 => "💿 720p".to_string(),
        _ => res_badge.clone(),
    };
    let flags = language_emojis(stream);
    let name = format!("{torrent_badge}🍿 MovieBox\n{speed_icon} {short_prov} • {aio_res} • {flags}");

    let size_part = stream
        .file_size
        .map(format_size_human)
        .map(|s| format!(" • 📦 {s}"))
        .unwrap_or_default();
    let fmt_upper = stream.format.to_ascii_uppercase();
    let vcodec_upper = stream.codec.to_ascii_uppercase();
    let acodec_upper = stream.audio_codec.to_ascii_uppercase();
    let is_web_ready = (stream.is_hls || matches!(fmt_upper.as_str(), "MP4" | "HLS" | "M3U8"))
        && (vcodec_upper.contains("H.264") || vcodec_upper.contains("AVC") || vcodec_upper.contains("X264"))
        && acodec_upper.contains("AAC");
    let webos_ok = if is_web_ready {
        " • HW✓"
    } else if !vcodec_upper.contains("AV1")
        && !acodec_upper.contains("DTS")
        && !acodec_upper.contains("TRUEHD")
    {
        " • Ext/HW"
    } else {
        ""
    };

    let provider_badge = if stream.is_torrent {
        format!("🧲 {}", stream.provider)
    } else {
        stream.provider.clone()
    };
    let title_line = stream
        .filename
        .clone()
        .unwrap_or_else(|| format!("{} ({})", stream.format, stream.codec));
    let hdr_tags = torrent_hdr_tags(stream);
    let hdr_part = if hdr_tags.is_empty() {
        String::new()
    } else {
        format!(" • {}", hdr_tags.join(" • "))
    };
    let mark_part = upscale_mark(stream)
        .map(|m| format!(" • {m}"))
        .unwrap_or_default();
    let description = format!(
        "🎬 {aio_res} • {}{hdr_part}{size_part}{webos_ok}\n🌍 {flags}\n🏷️ {provider_badge}{mark_part}\n⚡ {title_line}",
        stream.codec,
    );

    let binge_group = explicit_binge_group.unwrap_or_else(|| {
        format!(
            "mb-{}-{}-{}",
            short_prov.to_ascii_lowercase(),
            res_badge.replace(' ', "").to_ascii_lowercase(),
            audio_badge
                .replace([' ', '•'], "")
                .to_ascii_lowercase()
        )
    });

    let synthetic_filename = parse_hint.and_then(|(title, year, media_type, season, episode)| {
        build_parse_hint_filename(title, year, media_type, season, episode, stream, short_prov)
    });

    StremioStream {
        name,
        description,
        url: proxy_play_url,
        behavior_hints: Some(StremioBehaviorHints {
            binge_group: Some(binge_group),
            filename: stream
                .filename
                .as_deref()
                .map(sanitize_behavior_filename)
                .filter(|s| !s.is_empty())
                .or(synthetic_filename),
            video_size: stream.file_size,
            not_web_ready: if is_web_ready { None } else { Some(true) },
        }),
    }
}

/// Marks streams that are likely AI-upscaled / fake-HDR (Torrentio & co. tag them in the name) or
/// HTTP HLS "4K" in H.264 from re-encoding sites (almost always upscaled from 1080p). They are
/// kept as manual fallback, only labelled.
fn upscale_mark(stream: &ResolvedStream) -> Option<&'static str> {
    let fname = stream.filename.as_deref().unwrap_or("").to_ascii_lowercase();
    let suspicious = ["upscal", "ai upsc", "ai-upsc", "ai.upsc", "fake hdr", "fakehdr", "hdr fake", "ia upsc", "ai-enhanced", "ai enhanced", "ai hdr", "ai-hdr"];
    let mut hay = fname.clone();
    hay.push(' ');
    hay.push_str(&stream.url.to_ascii_lowercase());
    if suspicious.iter().any(|t| hay.contains(t)) || hay.contains(".ai.") || hay.contains("-ai.") || hay.contains(" aienhance") {
        return Some("🤖 IA/reesc");
    }
    let vc = stream.codec.to_ascii_uppercase();
    if stream.height >= 2160 && !stream.is_torrent && (vc.contains("H.264") || vc.contains("AVC") || vc.contains("X264")) {
        return Some("⚠️ reesc. probable");
    }
    None
}

/// Flag emojis for the stream audio (same spirit as AIOStreams `stream.languageEmojis`).
fn language_emojis(stream: &ResolvedStream) -> String {
    let mut out = String::new();
    if is_latino_stream(stream) {
        out.push_str("🇲🇽");
    } else {
        match classify_audio_tier(stream) {
            AudioTier::English | AudioTier::Original => out.push_str("🇺🇸"),
            AudioTier::Unknown | AudioTier::BannedRegional => {
                let l = stream.audio_language.to_ascii_lowercase();
                if l.contains("spanish") || l.contains("castellano") || l.contains("español") || l.contains("espanol") {
                    out.push_str("🇪🇸");
                } else if l.contains("latino") || l.contains("latam") {
                    out.push_str("🇲🇽");
                } else if l.contains("japanese") {
                    out.push_str("🇯🇵");
                } else {
                    out.push_str("🌐");
                }
            }
        }
    }
    if is_latino_stream(stream) && stream.is_dual_audio && !out.contains("🇺🇸") {
        out.push_str("🇺🇸");
    }
    out
}

fn format_size_human(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else {
        format!("{:.0} MB", b / MIB)
    }
}


#[cfg(test)]
mod torrent_tag_tests {
    use super::*;

    #[test]
    fn torrent_hdr_tags_detects_hdr10plus_and_dv() {
        let tags = hdr_tags_from(true, "El Drama (2026) [4k 2160p HDR10+ DV][Esp]", &[]);
        assert!(tags.iter().any(|x| x == "HDR10+"));
        assert!(tags.iter().any(|x| x == "DV"));
        let sdr = hdr_tags_from(true, "El Drama (2026) [4k 2160p SDR][Esp]", &[]);
        assert!(sdr.is_empty());
        let http = hdr_tags_from(false, "something HDR10+", &["HDR10".to_string()]);
        assert_eq!(http, vec!["HDR10".to_string()]);
    }
}
