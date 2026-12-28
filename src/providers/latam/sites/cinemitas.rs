//! Cinemitas (cinemitas.org) scraper — DooPlay theme.
//! Ported from latinuvio-V2 `providers/cinemitas.js` (selectors verified live 2026-12-27).
//!
//! lookup   probe /movies/<slug>/ | /tvshows/<slug>/  (slug, slug-year)
//!          fallback GET /?dooplay=search&post_type=<movie|tvshows>&s=<q>
//! tv       /episodes/<series-slug>-<S>x<E>/
//! players  <li class='dooplay_player_option' data-post='..' data-nume='..' data-type='..'><span class='title'>LATINO</span>
//!          POST /wp-admin/admin-ajax.php action=doo_player_ajax -> {"embed_url": "..."} -> shared embed resolver

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as http_get, first_capture, quality_from_str, slugify, unescape_html, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;

const HOST: &str = "https://cinemitas.org";

struct Player {
    post: String,
    nume: String,
    kind: String,
    label: String,
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn slug_of(title: &str) -> String {
    slugify(&title.replace('&', " y "))
}

fn lang_label(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("latino") {
        "Latino".to_string()
    } else if l.contains("castellano") || l.contains("español") || l.contains("espanol") {
        "Spanish".to_string()
    } else if l.contains("sub") {
        "Spanish sub".to_string()
    } else if l.contains("ingl") || l.contains("english") {
        "English".to_string()
    } else {
        "Latino".to_string()
    }
}

/// `<li class='dooplay_player_option' data-type data-post data-nume><span class='title'>LANG</span>`
fn parse_players(html: &str) -> Vec<Player> {
    let mut out = Vec::new();
    let li_re = Regex::new(r##"(?is)<li[^>]*dooplay_player_option[^>]*>[\s\S]{0,400}?</li>"##).unwrap();
    let attr = |tag: &str, name: &str| -> Option<String> {
        first_capture(&format!(r##"(?i){name}=['"]([^'"]*)['"]"##), tag)
    };
    for caps in li_re.captures_iter(html) {
        let block = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let (Some(post), Some(nume), Some(kind)) = (attr(block, "data-post"), attr(block, "data-nume"), attr(block, "data-type")) else {
            continue;
        };
        let raw_lang = first_capture(r##"(?is)<span[^>]*class=['"]title['"][^>]*>([^<]*)<"##, block)
            .or_else(|| first_capture(r##"(?is)<span[^>]*class=['"]title['"][^>]*>([^<]*)</span>"##, block))
            .unwrap_or_default();
        out.push(Player { post, nume, kind, label: lang_label(&unescape_html(&raw_lang)) });
    }
    out
}

/// ajax responses are either a bare URL or an `<iframe src="...">` tag.
fn embed_from_ajax(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let raw = v.get("embed_url")?.as_str()?.trim().to_string();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('<') {
        return first_capture(r##"(?i)src=["']([^"']+)["']"##, &raw).map(|u| unescape_html(&u));
    }
    Some(unescape_html(&raw))
}

async fn ajax_embed(client: &reqwest::Client, page_url: &str, p: &Player) -> Option<String> {
    let res = client
        .post(format!("{HOST}/wp-admin/admin-ajax.php"))
        .timeout(std::time::Duration::from_millis(5000))
        .header("User-Agent", BROWSER_UA)
        .header("Referer", page_url)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Accept", "*/*")
        .form(&[
            ("action", "doo_player_ajax"),
            ("post", p.post.as_str()),
            ("nume", p.nume.as_str()),
            ("type", p.kind.as_str()),
        ])
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let text = res.text().await.ok()?;
    embed_from_ajax(&text)
}

pub async fn fetch(
    client: &reqwest::Client,
    _allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream> {
    let mut titles = vec![meta.title.clone()];
    titles.extend(meta.alt_titles.iter().cloned());
    let is_tv = meta.is_series();
    let mut candidates: Vec<String> = Vec::new();
    for t in titles.iter().take(3) {
        let slug = slug_of(t);
        if slug.is_empty() {
            continue;
        }
        candidates.push(slug.clone());
        if let Some(y) = meta.year {
            candidates.push(format!("{slug}-{y}"));
        }
    }
    candidates.dedup();

    let kind = if is_tv { "tvshows" } else { "movies" };
    let probes: Vec<_> = candidates
        .iter()
        .map(|c| {
            let client = client.clone();
            let url = format!("{HOST}/{kind}/{c}/");
            async move {
                let res = http_get(&client, &url, Some(&format!("{HOST}/")), 5000).await?;
                if res.status == 200 { Some((url, res.text)) } else { None }
            }
        })
        .collect();
    let found: Option<(String, String)> = futures_util::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .next();
    let mut found = found;

    // Fallback: DooPlay search.
    if found.is_none() {
        for t in titles.iter().take(2) {
            let surl = format!("{HOST}/?dooplay=search&post_type={kind}&s={}", urlencode(t));
            let Some(res) = http_get(&client, &surl, Some(&format!("{HOST}/")), 5000).await else { continue };
            if res.status != 200 {
                continue;
            }
            let re = format!(r##"(?i)href="(https://cinemitas\.org/{kind}/[a-z0-9-]+/)""##);
            let Some(link) = first_capture(&re, &res.text) else { continue };
            let Some(page) = http_get(&client, &link, Some(&format!("{HOST}/")), 5000).await else { continue };
            if page.status == 200 {
                found = Some((link, page.text));
                break;
            }
        }
    }
    let Some((mut page_url, mut page_html)) = found else { return Vec::new() };

    if is_tv {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        let slug = first_capture(r##"/tvshows/([^/?]+)"##, &page_url).unwrap_or_default();
        if slug.is_empty() {
            return Vec::new();
        }
        let ep_url = format!("{HOST}/episodes/{slug}-{s}x{e}/");
        match http_get(&client, &ep_url, Some(&format!("{HOST}/")), 5000).await {
            Some(r) if r.status == 200 => {
                page_url = ep_url;
                page_html = r.text;
            }
            _ => {
                // parse the series page for a link ending in -<S>x<E>
                let re = Regex::new(r##"(?i)href="([^"]*/episodes/[^"]*-(\d+)x(\d+)/?)""##).unwrap();
                let mut ep: Option<String> = None;
                for caps in re.captures_iter(&page_html) {
                    let cs: u32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
                    let ce: u32 = caps.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
                    if cs == s && ce == e {
                        ep = Some(unescape_html(caps.get(1).map(|m| m.as_str()).unwrap_or("")));
                        break;
                    }
                }
                let Some(ep) = ep else { return Vec::new() };
                let Some(r) = http_get(&client, &ep, Some(&format!("{HOST}/")), 5000).await else { return Vec::new() };
                if r.status != 200 {
                    return Vec::new();
                }
                page_url = ep;
                page_html = r.text;
            }
        }
    }

    let players = parse_players(&page_html);
    let tasks = players.into_iter().take(4).map(|p| {
        let client = client.clone();
        let page_url = page_url.clone();
        async move {
            let embed = ajax_embed(&client, &page_url, &p).await?;
            let direct = resolve_embed(&client, &embed, Some(&page_url)).await?;
            let q = quality_from_str(&embed).or_else(|| quality_from_str(&p.label));
            Some(resolved_from_direct("Cinemitas", direct, &p.label, q, 80))
        }
    });
    futures_util::future::join_all(tasks).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn players_from_dooplay_html() {
        let html = r##"<ul id='playeroptionsul' class='ajax_mode'>
          <li id='player-option-1' class='dooplay_player_option' data-type='tv' data-post='2209' data-nume='1'><i class='fas fa-play-circle'></i><span class='title'>LATINO</span><span class='loader'></span></li>
          <li id='player-option-2' class='dooplay_player_option' data-type='tv' data-post='2209' data-nume='2'><span class='title'>SUB</span></li>
        </ul>"##;
        let p = parse_players(html);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].post, "2209");
        assert_eq!(p[0].nume, "1");
        assert_eq!(p[0].label, "Latino");
        assert_eq!(p[1].label, "Spanish sub");
    }

    #[test]
    fn ajax_embed_variants_and_slugs() {
        assert_eq!(
            embed_from_ajax(r##"{"embed_url":"https:\/\/vimeus.net\/e\/serie?tmdb=1396","type":"iframe"}"##).unwrap(),
            "https://vimeus.net/e/serie?tmdb=1396"
        );
        assert_eq!(
            embed_from_ajax(r##"{"embed_url":"<iframe src=\"https://voe.sx/e/abc\" width=\"640\"></iframe>"}"##).unwrap(),
            "https://voe.sx/e/abc"
        );
        assert_eq!(slug_of("Rápidos y Furiosos & CIA: 9"), "rapidos-y-furiosos-y-cia-9");
    }
}
