//! DoramasFlix scraper (GraphQL API at user-api.seriesapi.co).
//! Ported from latinuvio-V2 `providers/doramasflix.js` (live-checked 2026-12-28: GraphQL responds 200).
//!
//! search   POST /graphql searchFullMovies / searchFullDoramas
//! movie    getMovieLinks(movie_id, app)
//! series   detailEpisode(filter:{slug:"<serie>-<S>x<E>"}) -> getEpisodeLinks(episode_id, app) -> links_online[]
//! links are embed URLs resolved via `resolve_embed`.

use super::super::embeds::resolve_embed;
use super::super::http::{fetch as _unused_fetch, slugify, BROWSER_UA};
use super::super::{resolved_from_direct, LatamMeta};
use crate::cache::ResolvedStream;
use regex::Regex;
use serde_json::Value;
use std::time::Duration;

const API: &str = "https://user-api.seriesapi.co/graphql";
const SITE: &str = "https://doramasflix.in";
const APP_ID: &str = "com.asiapp.doramasgo";

const SEARCH_Q: &str = r##"query SearchFullDoramas($input: String!) {
  searchFullDoramas(input: $input, perPage: 12) {
    items { _id slug name name_es original_name first_air_date }
  }
}"##;
const SEARCH_MOVIE_Q: &str = r##"query SearchFullMovies($input: String!) {
  searchFullMovies(input: $input, perPage: 12) {
    items { _id slug name name_es original_name release_date }
  }
}"##;
const EPISODE_Q: &str = r##"query EpisodeDetailSlug($slug: String!) {
  detailEpisode(filter: { slug: $slug }) {
    _id name slug episode_number season_number serie_id serie_slug serie_name count_links
  }
}"##;
const LINKS_Q: &str = r##"query EpisodeLinksOnline($episode_id: ID!) {
  getEpisodeLinks(id: $episode_id, app: "com.asiapp.doramasgo") {
    links_online { server lang link _id is_recommended }
  }
}"##;
const MOVIE_LINKS_Q: &str = r##"query MovieLinks($movie_id: ID!) {
  getMovieLinks(id: $movie_id, app: "com.asiapp.doramasgo") {
    links_online { server lang link _id is_recommended }
  }
}"##;

async fn gql(client: &reqwest::Client, query: &str, variables: Value) -> Option<Value> {
    let body = serde_json::json!({ "query": query, "variables": variables });
    let resp = client
        .post(API)
        .timeout(Duration::from_millis(6000))
        .header("User-Agent", BROWSER_UA)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Origin", SITE)
        .header("Referer", format!("{SITE}/"))
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: Value = resp.json().await.ok()?;
    json.get("data").cloned()
}

fn clean_title(t: &str) -> String {
    let re_paren = Regex::new(r"\([^)]*\)").ok();
    let re_brack = Regex::new(r"\[[^\]]*\]").ok();
    let mut s = t.to_string();
    if let Some(re) = &re_paren {
        s = re.replace_all(&s, "").to_string();
    }
    if let Some(re) = &re_brack {
        s = re.replace_all(&s, "").to_string();
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm(s: &str) -> String {
    slugify(s).replace('-', "")
}

fn pick_match(items: &[Value], titles: &[String]) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let field = |it: &Value, k: &str| it.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    for title in titles {
        let nq = norm(&clean_title(title));
        if nq.is_empty() {
            continue;
        }
        for (i, it) in items.iter().enumerate() {
            let cands = [field(it, "name"), field(it, "name_es"), field(it, "original_name")];
            if cands.iter().any(|c| norm(&clean_title(c)) == nq) {
                return Some(i);
            }
        }
    }
    for title in titles {
        let nq = norm(&clean_title(title));
        if nq.is_empty() {
            continue;
        }
        for (i, it) in items.iter().enumerate() {
            let cands = [field(it, "name"), field(it, "name_es"), field(it, "original_name")];
            if cands.iter().any(|c| {
                let cn = norm(&clean_title(c));
                !cn.is_empty() && (cn.contains(&nq) || nq.contains(&cn))
            }) {
                return Some(i);
            }
        }
    }
    Some(0)
}

fn episode_slug_candidates(serie_slug: &str, s: u32, e: u32) -> Vec<String> {
    let mut v = vec![
        format!("{serie_slug}-{s}x{e}"),
        format!("{serie_slug}-{s}x{e:02}"),
        format!("{serie_slug}-{s}x1"),
    ];
    v.dedup();
    v
}

fn lang_label(code: &str) -> &'static str {
    match code {
        "13111" => "Latino",
        "13109" => "Spanish",
        "13113" => "Spanish sub",
        _ => "Latino",
    }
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
    if titles.iter().all(|t| t.trim().is_empty()) {
        return Vec::new();
    }

    let links: Vec<(String, String)> = if meta.is_series() {
        // 1) find series
        let mut items: Vec<Value> = Vec::new();
        for t in &titles {
            if let Some(data) = gql(client, SEARCH_Q, serde_json::json!({ "input": t })).await {
                let arr = data
                    .pointer("/searchFullDoramas/items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if !arr.is_empty() {
                    items = arr;
                    break;
                }
            }
        }
        let Some(idx) = pick_match(&items, &titles) else { return Vec::new() };
        let serie_slug = items[idx]
            .get("slug")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let Some(serie_slug) = (!serie_slug.is_empty()).then_some(serie_slug) else {
            return Vec::new();
        };
        // 2) episode
        let mut ep_id: Option<String> = None;
        for slug in episode_slug_candidates(&serie_slug, season.unwrap_or(1), episode.unwrap_or(1)) {
            if let Some(data) = gql(client, EPISODE_Q, serde_json::json!({ "slug": slug })).await {
                if let Some(id) = data.pointer("/detailEpisode/_id").and_then(|v| v.as_str()) {
                    if !id.is_empty() {
                        ep_id = Some(id.to_string());
                        break;
                    }
                }
            }
        }
        let Some(ep_id) = ep_id else { return Vec::new() };
        let Some(data) = gql(client, LINKS_Q, serde_json::json!({ "episode_id": ep_id })).await else {
            return Vec::new();
        };
        collect_links(data.pointer("/getEpisodeLinks/links_online"))
    } else {
        let mut items: Vec<Value> = Vec::new();
        for t in &titles {
            if let Some(data) = gql(client, SEARCH_MOVIE_Q, serde_json::json!({ "input": t })).await {
                let arr = data
                    .pointer("/searchFullMovies/items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if !arr.is_empty() {
                    items = arr;
                    break;
                }
            }
        }
        let Some(idx) = pick_match(&items, &titles) else { return Vec::new() };
        let Some(movie_id) = items[idx].get("_id").and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        let Some(data) = gql(client, MOVIE_LINKS_Q, serde_json::json!({ "movie_id": movie_id })).await else {
            return Vec::new();
        };
        collect_links(data.pointer("/getMovieLinks/links_online"))
    };

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (lang, link) in links.into_iter().take(8) {
        if out.len() >= 6 {
            break;
        }
        if !seen.insert(link.clone()) {
            continue;
        }
        if let Some(direct) = resolve_embed(&client, &link, Some(SITE)).await {
            let label = lang_label(&lang);
            out.push(resolved_from_direct("DoramasFlix", direct, label, None, 76));
        }
    }
    let _ = _unused_fetch;
    out
}

fn collect_links(v: Option<&Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = v.and_then(|x| x.as_array()) else { return out };
    for l in arr {
        let link = l
            .get("link")
            .and_then(|x| x.as_str())
            .or_else(|| l.get("url").and_then(|x| x.as_str()))
            .unwrap_or("");
        if link.is_empty() {
            continue;
        }
        let lang = l
            .get("lang")
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        out.push((lang, link.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_matching_item_and_labels() {
        let items: Vec<Value> = serde_json::from_str(
            r##"[{"_id":"1","slug":"otra-cosa","name":"Otra Cosa","name_es":null,"original_name":null},
                 {"_id":"2","slug":"temporada-de-amor","name":"Merry Berry Love","name_es":"Temporada de Amor","original_name":null}]"##,
        )
        .unwrap();
        let idx = pick_match(&items, &["Temporada de Amor".to_string()]).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(lang_label("13111"), "Latino");
        assert_eq!(lang_label("13109"), "Spanish");
        assert_eq!(lang_label("13113"), "Spanish sub");
    }

    #[test]
    fn episode_slugs() {
        let v = episode_slug_candidates("amor-sin-variables", 1, 5);
        assert_eq!(v[0], "amor-sin-variables-1x5");
        assert_eq!(v[1], "amor-sin-variables-1x05");
    }

    #[test]
    fn collects_links() {
        let v: Value = serde_json::from_str(
            r##"[{"server":"streamwish","lang":"13111","link":"https://streamwish.to/e/a"},{"lang":"13113","link":"https://voe.sx/e/b"}]"##,
        )
        .unwrap();
        let links = collect_links(Some(&v));
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].0, "13111");
    }
}
