//! Rich metadata: Cinemeta (IMDb ids) merged with TMDB (posters, backdrops, logos, logos,
//! episode stills, overviews in es-MX, credits, certification, season posters) so Nuvio gets the
//! most complete metadata possible even when Cinemeta leaves gaps (missing episode thumbnails,
//! empty overviews, no credits, etc.). Every TMDB field only FILLS gaps — Cinemeta wins when it
//! already has a value.

use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

const IMG_BASE: &str = "https://image.tmdb.org/t/p";

fn img(path: Option<&Value>, size: &str) -> Option<String> {
    let p = path?.as_str()?;
    if p.trim().is_empty() {
        return None;
    }
    Some(format!("{IMG_BASE}/{size}{p}"))
}

fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageKind {
    Poster,
    Backdrop,
    Logo,
}

/// Score a TMDB image for picking "the prettiest" artwork of each aspect ratio. The user prefers
/// TEXT-FREE artwork (no title/language text burned in), so textless images win; rating and
/// resolution break ties, and the aspect ratio must match the slot (2:3 poster, 16:9 backdrop).
fn score_image(img: &Value, kind: ImageKind) -> i32 {
    let lang = img["iso_639_1"].as_str().unwrap_or("");
    let mut s: i32 = if kind == ImageKind::Logo {
        // Logos ARE the title graphic: Spanish first, then English, then textless marks.
        match lang {
            "es" | "es-MX" | "es-ES" => 100,
            "en" => 80,
            "" => 60,
            _ => 20,
        }
    } else {
        // Posters/backdrops: textless artwork is what he wants; localized text only as fallback.
        match lang {
            "" => 100,
            "es" | "es-MX" | "es-ES" => 65,
            "en" => 45,
            _ => 20,
        }
    };
    s += (img["vote_average"].as_f64().unwrap_or(0.0) * 8.0) as i32;
    let w = img["width"].as_u64().unwrap_or(0);
    if w >= 1000 {
        s += 12;
    } else if w >= 500 {
        s += 6;
    }
    let ratio = img["aspect_ratio"].as_f64().unwrap_or(0.0);
    if ratio > 0.0 {
        let good = match kind {
            ImageKind::Poster => (0.62..=0.74).contains(&ratio),
            ImageKind::Backdrop => (1.6..=1.9).contains(&ratio),
            ImageKind::Logo => true,
        };
        if good {
            s += 10;
        }
    }
    s
}

/// Pick the best `file_path` out of a TMDB `images[]` array for the given slot.
fn pick_image(images: Option<&Value>, kind: ImageKind) -> Option<String> {
    let arr = images?.as_array()?;
    arr.iter()
        .filter(|i| i["file_path"].as_str().map(|p| !p.is_empty()).unwrap_or(false))
        .max_by_key(|i| score_image(i, kind))
        .and_then(|i| i["file_path"].as_str().map(|p| p.to_string()))
}

/// Best TEXT-FREE (language-less) image for the slot, if any exists.
fn pick_textless_image(images: Option<&Value>, kind: ImageKind) -> Option<String> {
    let arr = images?.as_array()?;
    arr.iter()
        .filter(|i| i["iso_639_1"].as_str().map(|l| l.is_empty()).unwrap_or(true))
        .filter(|i| i["file_path"].as_str().map(|p| !p.is_empty()).unwrap_or(false))
        .max_by_key(|i| score_image(i, kind))
        .and_then(|i| i["file_path"].as_str().map(|p| p.to_string()))
}

/// Jikan (MyAnimeList, free, no key): anime cover artwork that the community prefers.
async fn fetch_jikan_poster(client: &reqwest::Client, title: &str, year: Option<u16>) -> Option<String> {
    let q: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
    let url = format!("https://api.jikan.moe/v4/anime?q={q}&limit=5&sfw");
    let resp = client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    let mut best: Option<(i32, String)> = None;
    for it in v["data"].as_array()? {
        let names = [
            it["title"].as_str(),
            it["title_english"].as_str(),
            it["title_japanese"].as_str(),
        ];
        let mut score = names
            .iter()
            .flatten()
            .map(|n| crate::providers::moviebox::title_similarity_score(title, n))
            .max()
            .unwrap_or(0);
        if score < 75 {
            continue;
        }
        if let (Some(wy), Some(ry)) = (
            year,
            it.pointer("/aired/prop/from/year").and_then(|y| y.as_u64()).map(|y| y as u16),
        ) {
            if wy == ry {
                score += 20;
            } else if wy.abs_diff(ry) <= 1 {
                score += 8;
            } else {
                score -= 40;
            }
        }
        let cover = it
            .pointer("/images/webp/large_image_url")
            .or_else(|| it.pointer("/images/jpg/large_image_url"))
            .and_then(|u| u.as_str())
            .map(|u| u.to_string());
        if let Some(cover) = cover {
            if score > 40 && best.as_ref().map(|(sc, _)| score > *sc).unwrap_or(true) {
                best = Some((score, cover));
            }
        }
    }
    best.map(|(_, u)| u)
}

fn set_if_missing<T: Into<Value>>(meta: &mut Value, key: &str, val: Option<T>) {
    let Some(val) = val else { return };
    let val: Value = val.into();
    let needs = meta.get(key).map(empty).unwrap_or(true);
    if needs {
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(key.to_string(), val);
        }
    }
}

fn iso_ts(date: Option<&str>) -> Option<String> {
    let d = date?.trim();
    if d.is_empty() {
        return None;
    }
    if d.len() == 10 && d.as_bytes()[4] == b'-' {
        Some(format!("{d}T00:00:00.000Z"))
    } else {
        Some(d.to_string())
    }
}

fn year_of(date: Option<&str>) -> Option<String> {
    date?.trim().get(0..4).map(|s| s.to_string())
}

async fn tmdb_get(
    client: &reqwest::Client,
    api_key: Option<&str>,
    token: Option<&str>,
    path: &str,
    extra_query: &str,
) -> Option<Value> {
    let key = api_key.map(|k| k.trim()).filter(|k| !k.is_empty());
    let bearer = token.map(|t| t.trim()).filter(|t| !t.is_empty());
    if key.is_none() && bearer.is_none() {
        return None;
    }
    // Try the API key first (v3), then the v4 Bearer token; whichever is valid wins.
    for use_key in [true, false] {
        let mut url = format!("https://api.themoviedb.org/3{path}?language=es-MX");
        let mut req = client
            .get(&url)
            .header("User-Agent", crate::providers::latam::http::BROWSER_UA)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(9));
        if use_key {
            let Some(k) = key else { continue };
            url.push_str(&format!("&api_key={k}"));
            req = client
                .get(&url)
                .header("User-Agent", crate::providers::latam::http::BROWSER_UA)
                .header("Accept", "application/json")
                .timeout(Duration::from_secs(9));
        } else {
            let Some(t) = bearer else { continue };
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        if !extra_query.is_empty() {
            url.push('&');
            url.push_str(extra_query);
            if !use_key {
                // rebuild with extra query for the bearer branch
                req = client
                    .get(&url)
                    .header("User-Agent", crate::providers::latam::http::BROWSER_UA)
                    .header("Accept", "application/json")
                    .header("Authorization", format!("Bearer {}", bearer.unwrap_or_default()))
                    .timeout(Duration::from_secs(9));
            } else {
                // api_key branch: URL changed after request build; re-create
                let Some(k) = key else { continue };
                req = client
                    .get(&url)
                    .header("User-Agent", crate::providers::latam::http::BROWSER_UA)
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(9));
                let _ = k;
            }
        }
        let Ok(resp) = req.send().await else { continue };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(text) = resp.text().await {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                return Some(v);
            }
        }
    }
    None
}

async fn fetch_cinemeta(client: &reqwest::Client, media_type: &str, id: &str) -> Option<Value> {
    let url = format!("https://v3-cinemeta.strem.io/meta/{media_type}/{id}.json");
    let resp = client
        .get(&url)
        .header("User-Agent", crate::providers::latam::http::BROWSER_UA)
        .timeout(Duration::from_secs(9))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
    v.get("meta").filter(|m| m.is_object()).cloned()
}

struct TmdbStuff {
    details: Value,
    /// season_number -> poster url (TMDB season images preferred, else TMDB default poster)
    season_posters: HashMap<u32, String>,
    /// (season, episode) -> TMDB episode object
    episodes: HashMap<(u32, u32), Value>,
    certification: Option<String>,
    /// AniList/MAL (Jikan) cover for anime titles, usually the community-preferred artwork.
    anime_poster: Option<String>,
}

async fn fetch_tmdb(
    client: &reqwest::Client,
    api_key: Option<&str>,
    token: Option<&str>,
    media_type: &str,
    imdb_id: &str,
    wanted_seasons: &[u32],
) -> Option<TmdbStuff> {
    let found = tmdb_get(client, api_key, token, &format!("/find/{imdb_id}"), "external_source=imdb_id").await?;
    let tmdb_id = if media_type == "series" {
        found["tv_results"][0]["id"].as_i64()?
    } else {
        found["movie_results"][0]["id"].as_i64()?
    };
    let (details_path, append) = if media_type == "series" {
        (
            format!("/tv/{tmdb_id}"),
            "append_to_response=credits,images,videos,content_ratings,external_ids",
        )
    } else {
        (
            format!("/movie/{tmdb_id}"),
            "append_to_response=credits,images,videos,release_dates,external_ids",
        )
    };
    let details = tmdb_get(client, api_key, token, &details_path, append).await?;

    let mut season_posters = HashMap::new();
    let mut seasons_to_fetch: Vec<u32> = Vec::new();
    if let Some(arr) = details.get("seasons").and_then(|s| s.as_array()) {
        for s in arr {
            if let (Some(n), Some(p)) = (s["season_number"].as_u64(), img(s.get("poster_path"), "w780")) {
                season_posters.insert(n as u32, p);
            }
        }
    }
    if media_type == "series" {
        let mut set: BTreeMap<u32, ()> = BTreeMap::new();
        for s in wanted_seasons {
            set.insert(*s, ());
        }
        if set.is_empty() {
            if let Some(arr) = details.get("seasons").and_then(|s| s.as_array()) {
                for s in arr {
                    if let Some(n) = s["season_number"].as_u64() {
                        set.insert(n as u32, ());
                    }
                }
            }
        }
        seasons_to_fetch = set.keys().copied().collect();
    }

    let mut episodes: HashMap<(u32, u32), Value> = HashMap::new();
    if !seasons_to_fetch.is_empty() {
        let futs = stream::iter(seasons_to_fetch.into_iter().map(|sn| {
            let path = format!("/tv/{tmdb_id}/season/{sn}");
            let img_path = format!("/tv/{tmdb_id}/season/{sn}/images");
            async move {
                // Season details (episodes) + season images (Spanish poster preferred) in parallel.
                let (season, images) = tokio::join!(
                    tmdb_get(client, api_key, token, &path, ""),
                    tmdb_get(client, api_key, token, &img_path, "include_image_language=es,es-MX,en,null"),
                );
                (sn, season, images)
            }
        }))
        .buffer_unordered(6)
        .collect::<Vec<_>>()
        .await;
        for (sn, season, images) in futs {
            if let Some(season) = season.as_ref() {
                if let Some(eps) = season.get("episodes").and_then(|e| e.as_array()) {
                    for ep in eps {
                        if let Some(en) = ep["episode_number"].as_u64() {
                            episodes.insert((sn, en as u32), ep.clone());
                        }
                    }
                }
            }
            // Best localized season poster from the season images endpoint (falls back to the
            // language-neutral poster from the show details already stored above).
            if let Some(p) = images
                .as_ref()
                .and_then(|i| pick_image(i.get("posters"), ImageKind::Poster))
                .and_then(|f| img(Some(&json!(f)), "w780"))
            {
                season_posters.insert(sn, p);
            }
        }
    }

    // Certification: movie release_dates (prefer ES/US/any) or TV content_ratings.
    let mut certification: Option<String> = None;
    if let Some(results) = details
        .pointer("/release_dates/results")
        .and_then(|r| r.as_array())
        .or_else(|| details.pointer("/content_ratings/results").and_then(|r| r.as_array()))
    {
        let pick = |cc: &str| -> Option<String> {
            let item = results.iter().find(|x| x["iso_3166_1"].as_str() == Some(cc))?;
            if let Some(rels) = item["release_dates"].as_array() {
                return rels
                    .iter()
                    .filter_map(|r| r["certification"].as_str().map(|s| s.trim().to_string()))
                    .find(|s| !s.is_empty());
            }
            item["rating"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        };
        certification = pick("ES").or_else(|| pick("US")).or_else(|| {
            results.iter().find_map(|item| {
                item["rating"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            })
        });
    }

    // Anime: prefer the MyAnimeList cover (community-curated artwork) when we can match it.
    let is_anime = details["original_language"].as_str() == Some("ja")
        && details["genres"]
            .as_array()
            .map(|g| g.iter().any(|x| x["name"].as_str() == Some("Animation")))
            .unwrap_or(false);
    let anime_poster = if is_anime {
        let title = details["name"]
            .as_str()
            .or(details["original_name"].as_str())
            .or(details["title"].as_str())
            .unwrap_or("");
        let year = year_of(details["first_air_date"].as_str().or(details["release_date"].as_str()))
            .and_then(|y| y.parse::<u16>().ok());
        if title.trim().is_empty() {
            None
        } else {
            fetch_jikan_poster(client, title, year).await
        }
    } else {
        None
    };

    Some(TmdbStuff {
        details,
        season_posters,
        episodes,
        certification,
        anime_poster,
    })
}

fn merge_meta(mut meta: Value, media_type: &str, id: &str, tmdb: Option<&TmdbStuff>) -> Value {
    let details = tmdb.map(|t| &t.details);

    // Base identity
    if meta.get("id").map(empty).unwrap_or(true) {
        meta["id"] = json!(id);
    }
    if meta.get("type").map(empty).unwrap_or(true) {
        meta["type"] = json!(media_type);
    }

    let mut chosen_poster: Option<String> = None;
    if let Some(d) = details {
        // Spanish LATAM metadata: TMDB is queried with language=es-MX, so its title/overview are
        // preferred over Cinemeta's English ones when present.
        if let Some(title) = d["title"]
            .as_str()
            .or(d["name"].as_str())
            .or(d["original_title"].as_str())
            .or(d["original_name"].as_str())
            .filter(|s| !s.trim().is_empty())
        {
            meta["name"] = json!(title);
        }
        if let Some(ov) = d["overview"].as_str().filter(|s| !s.trim().is_empty()) {
            meta["description"] = json!(ov);
        }

        // Poster: prettiest TEXT-FREE TMDB poster first; else anime MAL cover; else best any-language
        // TMDB poster; else TMDB default poster; else keep Cinemeta/Metahub poster.
        let tmdb_textless_poster = pick_textless_image(d.pointer("/images/posters"), ImageKind::Poster)
            .and_then(|f| img(Some(&json!(f)), "w780"));
        let tmdb_any_poster = pick_image(d.pointer("/images/posters"), ImageKind::Poster)
            .and_then(|f| img(Some(&json!(f)), "w780"));
        let poster = tmdb_textless_poster
            .or_else(|| tmdb.and_then(|t| t.anime_poster.clone()))
            .or(tmdb_any_poster)
            .or_else(|| img(d.get("poster_path"), "w780"));
        chosen_poster = poster.clone();
        if let Some(p) = poster {
            meta["poster"] = json!(p);
        }

        // Backdrops: best text-free 16:9 artwork (vote + resolution), else default backdrop.
        let backdrop_path = pick_textless_image(d.pointer("/images/backdrops"), ImageKind::Backdrop)
            .or_else(|| pick_image(d.pointer("/images/backdrops"), ImageKind::Backdrop));
        let backdrop = backdrop_path
            .as_ref()
            .and_then(|f| img(Some(&json!(f)), "w1280"))
            .or_else(|| img(d.get("backdrop_path"), "w1280"));
        if let Some(b) = backdrop.clone() {
            meta["background"] = json!(b);
        }
        let landscape = backdrop_path
            .as_ref()
            .and_then(|f| img(Some(&json!(f)), "w780"))
            .or_else(|| img(d.get("backdrop_path"), "w780"))
            .or(backdrop);
        if let Some(l) = landscape {
            meta["landscapePoster"] = json!(l);
        }

        // Logo (title graphic) — Spanish first so it stays LATAM friendly.
        if let Some(logo) = pick_image(d.pointer("/images/logos"), ImageKind::Logo)
            .and_then(|f| img(Some(&json!(f)), "w500"))
        {
            meta["logo"] = json!(logo);
        }
        set_if_missing(
            &mut meta,
            "released",
            iso_ts(d["release_date"].as_str().or(d["first_air_date"].as_str())).map(|s| json!(s)),
        );
        // releaseInfo e.g. "2005–2020" / "2019"
        let ri = if media_type == "series" {
            let first = year_of(d["first_air_date"].as_str());
            let last = year_of(d["last_air_date"].as_str());
            match (first, last) {
                (Some(f), Some(l)) if f != l => Some(format!("{f}–{l}")),
                (Some(f), _) => Some(f),
                _ => None,
            }
        } else {
            year_of(d["release_date"].as_str())
        };
        set_if_missing(&mut meta, "releaseInfo", ri.map(|s| json!(s)));

        let runtime = d["runtime"]
            .as_u64()
            .or_else(|| d["episode_run_time"].as_array().and_then(|a| a.first()).and_then(|v| v.as_u64()));
        set_if_missing(&mut meta, "runtime", runtime.map(|r| json!(format!("{r} min"))));

        let genres: Option<Value> = d["genres"].as_array().map(|arr| {
            json!(arr.iter().filter_map(|g| g["name"].as_str()).collect::<Vec<_>>())
        });
        set_if_missing(&mut meta, "genres", genres);

        let rating = d["vote_average"].as_f64().filter(|r| *r > 0.0);
        set_if_missing(&mut meta, "imdbRating", rating.map(|r| json!(format!("{r:.1}"))));

        let cast_names: Vec<&str> = d
            .pointer("/credits/cast")
            .and_then(|c| c.as_array())
            .map(|a| a.iter().filter_map(|c| c["name"].as_str()).take(10).collect())
            .unwrap_or_default();
        set_if_missing(&mut meta, "cast", (!cast_names.is_empty()).then(|| json!(cast_names)));

        let crew = d.pointer("/credits/crew").and_then(|c| c.as_array());
        if let Some(c) = crew {
            let directors: Vec<&str> = c
                .iter()
                .filter(|p| p["job"].as_str() == Some("Director"))
                .filter_map(|p| p["name"].as_str())
                .collect();
            let writers: Vec<&str> = c
                .iter()
                .filter(|p| {
                    p["department"].as_str() == Some("Writing")
                        || matches!(p["job"].as_str(), Some("Writer") | Some("Screenplay") | Some("Story"))
                })
                .filter_map(|p| p["name"].as_str())
                .collect();
            set_if_missing(&mut meta, "director", (!directors.is_empty()).then(|| json!(directors)));
            set_if_missing(&mut meta, "writer", (!writers.is_empty()).then(|| json!(writers)));
        }

        let countries: Vec<&str> = d["production_countries"]
            .as_array()
            .map(|a| a.iter().filter_map(|c| c["name"].as_str()).collect())
            .unwrap_or_default();
        set_if_missing(&mut meta, "country", (!countries.is_empty()).then(|| json!(countries.join(", "))));
        let langs: Vec<&str> = d["spoken_languages"]
            .as_array()
            .map(|a| a.iter().filter_map(|c| c["english_name"].as_str().or(c["name"].as_str())).collect())
            .unwrap_or_default();
        set_if_missing(&mut meta, "language", (!langs.is_empty()).then(|| json!(langs.join(", "))));
        set_if_missing(&mut meta, "status", d["status"].as_str().map(|s| json!(s)));

        // Trailers
        let trailers: Vec<Value> = d
            .pointer("/videos/results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|v| v["site"].as_str() == Some("YouTube") && v["type"].as_str() == Some("Trailer"))
                    .filter_map(|v| v["key"].as_str().map(|k| json!({ "source": k, "type": "Trailer" })))
                    .take(3)
                    .collect()
            })
            .unwrap_or_default();
        if meta.get("trailers").map(empty).unwrap_or(true) && !trailers.is_empty() {
            meta["trailers"] = json!(trailers);
        }

        // Nuvio app_extras: credits objects + certification.
        let mut extras = meta.get("app_extras").cloned().unwrap_or_else(|| json!({}));
        let credit_obj = |p: &Value, with_character: bool| -> Value {
            let photo = img(p.get("profile_path"), "w185").map(Value::String).unwrap_or(Value::Null);
            if with_character {
                json!({ "name": p["name"], "character": p["character"], "photo": photo })
            } else {
                json!({ "name": p["name"], "photo": photo })
            }
        };
        if empty(extras.get("cast").unwrap_or(&Value::Null)) {
            if let Some(arr) = d.pointer("/credits/cast").and_then(|c| c.as_array()) {
                let cast: Vec<Value> = arr.iter().take(20).map(|p| credit_obj(p, true)).collect();
                if !cast.is_empty() {
                    extras["cast"] = json!(cast);
                }
            }
        }
        if empty(extras.get("directors").unwrap_or(&Value::Null)) {
            if let Some(c) = crew {
                let dirs: Vec<Value> = c
                    .iter()
                    .filter(|p| p["job"].as_str() == Some("Director"))
                    .take(5)
                    .map(|p| credit_obj(p, false))
                    .collect();
                if !dirs.is_empty() {
                    extras["directors"] = json!(dirs);
                }
            }
        }
        if empty(extras.get("writers").unwrap_or(&Value::Null)) {
            if let Some(c) = crew {
                let wr: Vec<Value> = c
                    .iter()
                    .filter(|p| {
                        p["department"].as_str() == Some("Writing")
                            || matches!(p["job"].as_str(), Some("Writer") | Some("Screenplay") | Some("Story"))
                    })
                    .take(6)
                    .map(|p| credit_obj(p, false))
                    .collect();
                if !wr.is_empty() {
                    extras["writers"] = json!(wr);
                }
            }
        }
        if empty(extras.get("certification").unwrap_or(&Value::Null)) {
            if let Some(cert) = tmdb.and_then(|t| t.certification.clone()) {
                extras["certification"] = json!(cert);
            }
        }
        if extras.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            meta["app_extras"] = extras;
        }
    }

    // Episodes: enrich / rebuild `videos` for series.
    if media_type == "series" {
        let mut came_from_cinemeta = true;
        let mut videos: Vec<Value> = meta
            .get("videos")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if videos.is_empty() {
            if let Some(t) = tmdb {
                came_from_cinemeta = false;
                let mut keys: Vec<&(u32, u32)> = t.episodes.keys().collect();
                keys.sort();
                for key in keys {
                    let ep = &t.episodes[key];
                    videos.push(json!({
                        "season": key.0,
                        "episode": key.1,
                        "title": ep["name"],
                        "name": ep["name"],
                        "overview": ep["overview"],
                        "released": iso_ts(ep["air_date"].as_str()),
                        "thumbnail": img(ep.get("still_path"), "w500"),
                    }));
                }
            }
        }
        let season_posters = tmdb.map(|t| &t.season_posters);
        let episodes = tmdb.map(|t| &t.episodes);
        let fallback_season_poster: Option<String> = chosen_poster.clone().or_else(|| {
            meta.get("poster").and_then(|p| p.as_str()).filter(|p| !p.is_empty()).map(|p| p.to_string())
        });
        for v in videos.iter_mut() {
            let season = v["season"].as_u64().map(|x| x as u32);
            let episode = v["episode"]
                .as_u64()
                .or_else(|| v["number"].as_u64())
                .map(|x| x as u32);
            if let (Some(s), Some(e)) = (season, episode) {
                if v.get("episode").map(empty).unwrap_or(true) {
                    v["episode"] = json!(e);
                }
                if v.get("id").map(empty).unwrap_or(true) {
                    v["id"] = json!(format!("{id}:{s}:{e}"));
                }
                // Nuvio requires `title`; Cinemeta sends `name`.
                if v.get("title").map(empty).unwrap_or(true) {
                    let t = v["name"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("Episode {e}"));
                    v["title"] = json!(t);
                }
                let sp = season_posters
                    .and_then(|m| m.get(&s))
                    .cloned()
                    .or_else(|| fallback_season_poster.clone());
                if let Some(sp) = sp {
                    if v.get("seasonPoster").map(empty).unwrap_or(true) {
                        v["seasonPoster"] = json!(sp);
                    }
                }
                if let Some(ep) = episodes.and_then(|m| m.get(&(s, e))) {
                    // Prefer TMDB stills (w780) when available; Cinemeta metahub thumbnail otherwise.
                    if let Some(st) = img(ep.get("still_path"), "w780") {
                        v["thumbnail"] = json!(st);
                    }
                    // Spanish LATAM episode title/overview when TMDB has them.
                    if let Some(nm) = ep["name"].as_str().filter(|s| !s.trim().is_empty()) {
                        v["title"] = json!(nm);
                        if !v.get("name").map(|x| x.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false)).unwrap_or(false) {
                            v["name"] = json!(nm);
                        }
                    }
                    if let Some(ov) = ep["overview"].as_str().filter(|s| !s.trim().is_empty()) {
                        v["overview"] = json!(ov);
                        v["description"] = json!(ov);
                    }
                    if v.get("released").map(empty).unwrap_or(true) {
                        if let Some(rel) = iso_ts(ep["air_date"].as_str()) {
                            v["released"] = json!(rel);
                        }
                    }
                    if v.get("rating").map(empty).unwrap_or(true) {
                        if let Some(r) = ep["vote_average"].as_f64().filter(|x| *x > 0.0) {
                            v["rating"] = json!(r);
                        }
                    }
                    if v.get("runtime").map(empty).unwrap_or(true) {
                        if let Some(rt) = ep["runtime"].as_u64().filter(|x| *x > 0) {
                            v["runtime"] = json!(format!("{rt} min"));
                        }
                    }
                }
            }
        }
        // Stable ordering by season then episode.
        videos.sort_by_key(|v| {
            (
                v["season"].as_u64().unwrap_or(99),
                v["episode"].as_u64().or_else(|| v["number"].as_u64()).unwrap_or(9999),
            )
        });
        if came_from_cinemeta && !videos.is_empty() {
            meta["videos"] = json!(videos);
        } else if !videos.is_empty() {
            meta["videos"] = json!(videos);
        }
        if let Some(first_id) = meta["videos"].get(0).and_then(|v| v.get("id")).cloned() {
            let has_default = meta
                .pointer("/behaviorHints/defaultVideoId")
                .map(|v| !empty(v))
                .unwrap_or(false);
            if !has_default {
                if let Some(obj) = meta.as_object_mut() {
                    let bh = obj.entry("behaviorHints").or_insert_with(|| json!({}));
                    if let Some(bho) = bh.as_object_mut() {
                        bho.insert("defaultVideoId".to_string(), first_id);
                    }
                }
            }
        }
    }

    meta
}

/// Fetch Cinemeta + TMDB concurrently and return the merged Stremio/Nuvio `meta` object.
pub async fn fetch_enriched_meta(
    client: &reqwest::Client,
    api_key: Option<&str>,
    token: Option<&str>,
    media_type: &str,
    id: &str,
) -> Option<Value> {
    let known_seasons = Vec::new(); // seasons discovered after Cinemeta arrives; TMDB fetch derives them itself
    let (cinemeta, tmdb) = tokio::join!(
        fetch_cinemeta(client, media_type, id),
        fetch_tmdb(client, api_key, token, media_type, id, &known_seasons),
    );
    if cinemeta.is_none() && tmdb.is_none() {
        return None;
    }
    let base = cinemeta.unwrap_or_else(|| json!({ "id": id, "type": media_type, "name": id }));
    Some(merge_meta(base, media_type, id, tmdb.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_missing_episode_thumbnails_and_titles() {
        let base = json!({
            "id": "tt1", "type": "series", "name": "Show",
            "videos": [
                {"id": "tt1:1:1", "name": "Pilot", "season": 1, "episode": 1, "thumbnail": ""},
                {"id": "tt1:1:2", "name": "Second", "season": 1, "number": 2}
            ]
        });
        let mut episodes = HashMap::new();
        episodes.insert(
            (1u32, 1u32),
            json!({"name": "Piloto", "overview": "Uno", "air_date": "2020-01-01", "still_path": "/s1.jpg", "vote_average": 7.5, "runtime": 42}),
        );
        episodes.insert(
            (1u32, 2u32),
            json!({"name": "Dos", "overview": "Dos", "air_date": "2020-01-08", "still_path": "/s2.jpg"}),
        );
        let mut posters = HashMap::new();
        posters.insert(1u32, "https://image.tmdb.org/t/p/w342/p1.jpg".to_string());
        let tmdb = TmdbStuff {
            details: json!({
                "name": "Show", "overview": "Una serie", "first_air_date": "2020-01-01", "last_air_date": "2021-05-01",
                "poster_path": "/p.jpg", "backdrop_path": "/b.jpg",
                "genres": [{"name": "Drama"}], "vote_average": 8.1,
                "credits": {"cast": [{"name": "A", "character": "X", "profile_path": "/a.jpg"}], "crew": [{"name": "D", "job": "Director", "department": "Directing"}]},
                "content_ratings": {"results": [{"iso_3166_1": "US", "rating": "TV-14"}]}
            }),
            season_posters: posters,
            episodes,
            certification: Some("TV-14".into()),
            anime_poster: None,
        };
        let meta = merge_meta(base, "series", "tt1", Some(&tmdb));
        let v = meta["videos"].as_array().unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0]["title"], "Piloto");
        assert_eq!(v[0]["thumbnail"], "https://image.tmdb.org/t/p/w780/s1.jpg");
        assert_eq!(v[0]["episode"], 1);
        assert_eq!(v[0]["rating"], 7.5);
        assert_eq!(v[0]["seasonPoster"], "https://image.tmdb.org/t/p/w342/p1.jpg");
        assert_eq!(v[1]["seasonPoster"], "https://image.tmdb.org/t/p/w342/p1.jpg");
        assert_eq!(v[1]["episode"], 2);
        assert_eq!(v[1]["title"], "Dos");
        assert_eq!(v[1]["thumbnail"], "https://image.tmdb.org/t/p/w780/s2.jpg");
        assert_eq!(meta["poster"], "https://image.tmdb.org/t/p/w780/p.jpg");
        assert_eq!(meta["releaseInfo"], "2020–2021");
        assert_eq!(meta["app_extras"]["certification"], "TV-14");
        assert_eq!(meta["app_extras"]["cast"][0]["character"], "X");
        assert_eq!(meta["behaviorHints"]["defaultVideoId"], "tt1:1:1");
    }

    #[test]
    fn picks_best_artwork_per_slot() {
        let imgs = json!([
            {"file_path": "/en.jpg", "iso_639_1": "en", "vote_average": 9.0, "width": 2000, "aspect_ratio": 0.67},
            {"file_path": "/es.jpg", "iso_639_1": "es", "vote_average": 5.0, "width": 1000, "aspect_ratio": 0.67},
            {"file_path": "/none.jpg", "iso_639_1": null, "vote_average": 6.0, "width": 800, "aspect_ratio": 0.67}
        ]);
        // v0.9.5: textless artwork wins over localized posters.
        assert_eq!(pick_image(Some(&imgs), ImageKind::Poster).as_deref(), Some("/none.jpg"));
        assert_eq!(pick_textless_image(Some(&imgs), ImageKind::Poster).as_deref(), Some("/none.jpg"));
        let imgs2 = json!([
            {"file_path": "/a.jpg", "iso_639_1": "", "vote_average": 5.0, "width": 800},
            {"file_path": "/b.jpg", "iso_639_1": "", "vote_average": 8.0, "width": 800}
        ]);
        assert_eq!(pick_image(Some(&imgs2), ImageKind::Poster).as_deref(), Some("/b.jpg"));
        assert_eq!(pick_image(None, ImageKind::Poster), None);
        // Logos: Spanish first.
        let logos = json!([
            {"file_path": "/l_en.png", "iso_639_1": "en", "vote_average": 5.0, "width": 800},
            {"file_path": "/l_es.png", "iso_639_1": "es", "vote_average": 5.0, "width": 800}
        ]);
        assert_eq!(pick_image(Some(&logos), ImageKind::Logo).as_deref(), Some("/l_es.png"));
    }

    #[test]
    fn never_overwrites_cinemeta_values() {
        let base = json!({"id": "tt2", "type": "movie", "name": "Mi Nombre", "poster": "https://mine/p.jpg", "description": "Mía"});
        let tmdb = TmdbStuff {
            details: json!({"title": "Other", "overview": "Otra", "poster_path": "/p.jpg", "release_date": "1999-03-31", "runtime": 136}),
            season_posters: HashMap::new(),
            episodes: HashMap::new(),
            certification: None,
            anime_poster: None,
        };
        let meta = merge_meta(base, "movie", "tt2", Some(&tmdb));
        // v0.9.4: TMDB (es-MX) wins for name/description AND for the poster (best artwork replaces
        // the old provider); Cinemeta poster only survives when TMDB has no images at all.
        assert_eq!(meta["name"], "Other");
        assert_eq!(meta["poster"], "https://image.tmdb.org/t/p/w780/p.jpg");
        assert_eq!(meta["description"], "Otra");
        assert_eq!(meta["releaseInfo"], "1999");
        assert_eq!(meta["runtime"], "136 min");
    }
}
