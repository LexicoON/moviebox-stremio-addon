//! Scraping helpers shared by LATAM sites and embed resolvers.

use base64::Engine;
use regex::Regex;

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct Fetched {
    pub status: u16,
    pub text: String,
    pub url: String,
}

/// Browser-like GET with redirects. Returns None on network error/timeout.
pub async fn fetch(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
    timeout_ms: u64,
) -> Option<Fetched> {
    let mut req = client
        .get(url)
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "es-MX,es;q=0.9,en;q=0.8");
    if let Some(r) = referer {
        if !r.is_empty() {
            req = req.header("Referer", r);
        }
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let final_url = resp.url().to_string();
            let text = match resp.text().await {
                Ok(t) => t,
                Err(_) => String::new(),
            };
            Some(Fetched { status, text, url: final_url })
        }
        Err(_) => None,
    }
}

/// GET with custom headers (for API/JSON endpoints). Header names must be valid HTTP header names.
pub async fn fetch_with_headers(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> Option<Fetched> {
    let mut req = client
        .get(url)
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .header("User-Agent", BROWSER_UA);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let final_url = resp.url().to_string();
            let text = resp.text().await.unwrap_or_default();
            Some(Fetched { status, text, url: final_url })
        }
        Err(_) => None,
    }
}

/// GET returning JSON.
pub async fn fetch_json(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> Option<serde_json::Value> {
    let f = fetch_with_headers(client, url, headers, timeout_ms).await?;
    if f.status < 200 || f.status >= 300 {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&f.text).ok()
}

pub fn unescape_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&#8211;", "-")
        .replace("&#8217;", "'")
        .replace("&Ntilde;", "Ñ")
        .replace("&ntilde;", "ñ")
}

pub fn first_capture(pattern: &str, text: &str) -> Option<String> {
    let re = Regex::new(pattern).ok()?;
    re.captures(text).and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

pub fn first_capture_i(pattern: &str, text: &str) -> Option<String> {
    let re = Regex::new(&format!("(?i){pattern}")).ok()?;
    re.captures(text).and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

pub fn all_captures(pattern: &str, text: &str) -> Vec<Vec<String>> {
    let Ok(re) = Regex::new(pattern) else { return Vec::new() };
    re.captures_iter(text)
        .map(|c| {
            c.iter()
                .map(|m| m.map(|x| x.as_str().to_string()).unwrap_or_default())
                .collect()
        })
        .collect()
}

/// Lowercase, strip accents, collapse non alphanumerics to '-' (for slug comparisons).
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        let mapped = match ch {
            'á' | 'à' | 'ä' | 'â' | 'ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            c => c.to_ascii_lowercase(),
        };
        if mapped.is_ascii_alphanumeric() {
            out.push(mapped);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Lowercase, strip accents, keep letters/digits/spaces collapsed.
pub fn norm_title(s: &str) -> String {
    let slug = slugify(s);
    slug.replace('-', " ").trim().to_string()
}

pub fn quality_from_str(s: &str) -> Option<u32> {
    // Compact alphanumerics so "Full HD", "full-hd", "H.264" or "hd1080" all normalize well.
    let l: String = s
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if l.contains("2160") || l.contains("4k") || l.contains("uhd") {
        return Some(2160);
    }
    if l.contains("1440") {
        return Some(1440);
    }
    if l.contains("1080") || l.contains("fullhd") {
        return Some(1080);
    }
    if l.contains("720") {
        return Some(720);
    }
    if l.contains("480") {
        return Some(480);
    }
    if l.contains("360") {
        return Some(360);
    }
    if l == "hd" || l == "fhd" {
        return Some(720);
    }
    None
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let trimmed = cleaned.trim_end_matches('=');
    let padded = match trimmed.len() % 4 {
        2 => format!("{trimmed}=="),
        3 => format!("{trimmed}="),
        _ => trimmed.to_string(),
    };
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE
                .decode(padded.as_bytes())
        })
        .ok()
}

pub fn b64_decode_str(s: &str) -> Option<String> {
    String::from_utf8(b64_decode(s)?).ok()
}

/// Dean Edwards `p,a,c,k,e,d` packer unpacker. Accepts the full script text containing `eval(function(p,a,c,k,e,d){...})`.
pub fn unpack_packer(script: &str) -> Option<String> {
    // Extract arguments: }('PAYLOAD', RADIX, COUNT, 'K|K|K|...'.split('|')
    let re = Regex::new(
        r##"\}\s*\(\s*'((?:[^'\\]|\\.)*)'\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*'((?:[^'\\]|\\.)*)'\s*\.split\("##,
    )
    .ok()?;
    let caps = re.captures(script)?;
    let payload = caps.get(1)?.as_str().replace("\\'", "'").replace("\\\\", "\\");
    let radix: u32 = caps.get(2)?.as_str().parse().ok()?;
    let count: usize = caps.get(3)?.as_str().parse().ok()?;
    let keywords = caps.get(4)?.as_str().replace("\\'", "'");
    let _ = count;
    let mut k: Vec<String> = keywords.split('|').map(|s| s.to_string()).collect();
    if k.is_empty() {
        return None;
    }
    let chars: Vec<char> = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".chars().collect();

    // When radix > 36 the packer uses a base62 custom alphabet (same table up to 62 in packed.io variants);
    // latinuvio keeps this exact alphabet for base36/base62.
    let decode_word = |word: &str| -> Option<String> {
        let mut val: u64 = 0;
        for c in word.chars() {
            let idx = chars.iter().position(|x| *x == c)? as u64;
            if idx >= radix as u64 {
                return None;
            }
            val = val.checked_mul(radix as u64)?.checked_add(idx)?;
        }
        let idx = val as usize;
        if idx < k.len() && !k[idx].is_empty() {
            return Some(k[idx].clone());
        }
        None
    };

    let word_re = Regex::new(r"\b[0-9a-zA-Z]+\b").ok()?;
    let out = word_re.replace_all(&payload, |caps: &regex::Captures| {
        let w = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        decode_word(w).unwrap_or_else(|| w.to_string())
    });
    let _ = &mut k;
    Some(out.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_quality() {
        assert_eq!(slugify("Película: El Señor de los Anillos"), "pelicula-el-senor-de-los-anillos");
        assert_eq!(norm_title("Rápidos y Furiosos"), "rapidos y furiosos");
        assert_eq!(quality_from_str("PELISP LUS 1080p"), Some(1080));
        assert_eq!(quality_from_str("nada"), None);
    }

    #[test]
    fn b64() {
        assert_eq!(b64_decode_str("aHR0cHM6Ly9leGFtcGxlLmNvbQ==").unwrap(), "https://example.com");
        assert_eq!(b64_decode_str("aHR0cHM6Ly9leGFtcGxlLmNvbQ").unwrap(), "https://example.com");
    }
}
