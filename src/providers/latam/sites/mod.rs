//! Site scrapers. Each module exposes:
//! `pub async fn fetch(client: &reqwest::Client, allow_insecure: bool, meta: &LatamMeta, season: Option<u32>, episode: Option<u32>) -> Vec<ResolvedStream>`

use super::LatamMeta;
use crate::cache::ResolvedStream;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub mod allpeliculas;
pub mod animeav1;
pub mod animeflv;
pub mod areshd;
pub mod cinecalidad;
pub mod cineclasico;
pub mod cinemitas;
pub mod cuevana;
pub mod detodopeliculas;
pub mod doramasflix;
pub mod doramasyt;
pub mod elifilms;
pub mod embed69;
pub mod entrepeliculasyseries;
pub mod hackstore;
pub mod hacktorrent;
pub mod hdfull;
pub mod henaojara;
pub mod homecine;
pub mod jkanime;
pub mod kindor;
pub mod lamovie;
pub mod latanime;
pub mod monoschinos;
pub mod pelis182;
pub mod peliserieshoy;
pub mod pelisforte;
pub mod pelispanda;
pub mod pelispedia;
pub mod pelisplus;
pub mod poseidonhd;
pub mod repelishd;
pub mod seriesflix;
pub mod serieskao;
pub mod seriesmetro;
pub mod sololatino;
pub mod tioanime;
pub mod veronline;
pub mod verpelis;
pub mod xupalace;
pub mod zoowomaniacos;

type SiteTask = Pin<Box<dyn Future<Output = (&'static str, Vec<ResolvedStream>)> + Send>>;

/// Runs all site scrapers concurrently and aggregates results **as they complete** until the
/// global deadline. A slow site never discards the results of the fast ones.
pub async fn run_all(
    client: &reqwest::Client,
    allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
    deadline: Duration,
) -> Vec<ResolvedStream> {
    run_all_with_torrents(client, allow_insecure, meta, season, episode, deadline, true).await
}

/// Same as [`run_all`] but lets the caller disable torrent-only sites (`TORRENT_ENABLED=false`).
pub async fn run_all_with_torrents(
    client: &reqwest::Client,
    allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
    deadline: Duration,
    torrents_enabled: bool,
) -> Vec<ResolvedStream> {
    let per_site = Duration::from_millis(3000);
    // Cap concurrent site scrapes so 40 sites don't thrash a 2-core box / phone (CPU + RAM).
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(14));
    let mut pending: FuturesUnordered<SiteTask> = FuturesUnordered::new();

    macro_rules! add_site {
        ($name:literal, $module:ident) => {{
            let client = client.clone();
            let meta = meta.clone();
            let sem = sem.clone();
            pending.push(Box::pin(async move {
                let Ok(_permit) = sem.acquire().await else {
                    return ($name, Vec::new());
                };
                let streams = match tokio::time::timeout(
                    per_site,
                    $module::fetch(&client, allow_insecure, &meta, season, episode),
                )
                .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        tracing::debug!("latam site {} timed out", $name);
                        Vec::new()
                    }
                };
                if !streams.is_empty() {
                    tracing::info!("latam site {} returned {} streams", $name, streams.len());
                }
                ($name, streams)
            }) as SiteTask);
        }};
    }

    add_site!("allpeliculas", allpeliculas);
    add_site!("animeav1", animeav1);
    add_site!("animeflv", animeflv);
    add_site!("areshd", areshd);
    add_site!("cinecalidad", cinecalidad);
    add_site!("cineclasico", cineclasico);
    add_site!("cinemitas", cinemitas);
    add_site!("cuevana", cuevana);
    add_site!("detodopeliculas", detodopeliculas);
    add_site!("doramasflix", doramasflix);
    add_site!("doramasyt", doramasyt);
    add_site!("elifilms", elifilms);
    add_site!("embed69", embed69);
    add_site!("entrepeliculasyseries", entrepeliculasyseries);
    add_site!("hackstore", hackstore);
    if torrents_enabled {
        add_site!("hacktorrent", hacktorrent);
    }
    add_site!("hdfull", hdfull);
    add_site!("henaojara", henaojara);
    add_site!("homecine", homecine);
    add_site!("jkanime", jkanime);
    add_site!("kindor", kindor);
    add_site!("lamovie", lamovie);
    add_site!("latanime", latanime);
    add_site!("monoschinos", monoschinos);
    add_site!("pelis182", pelis182);
    add_site!("peliserieshoy", peliserieshoy);
    add_site!("pelisforte", pelisforte);
    add_site!("pelispanda", pelispanda);
    add_site!("pelispedia", pelispedia);
    add_site!("pelisplus", pelisplus);
    add_site!("poseidonhd", poseidonhd);
    add_site!("repelishd", repelishd);
    add_site!("seriesflix", seriesflix);
    add_site!("serieskao", serieskao);
    add_site!("seriesmetro", seriesmetro);
    add_site!("sololatino", sololatino);
    add_site!("tioanime", tioanime);
    add_site!("veronline", veronline);
    add_site!("verpelis", verpelis);
    add_site!("xupalace", xupalace);
    add_site!("zoowomaniacos", zoowomaniacos);

    let mut out: Vec<ResolvedStream> = Vec::new();
    let deadline_fut = tokio::time::sleep(deadline);
    tokio::pin!(deadline_fut);

    loop {
        tokio::select! {
            _ = &mut deadline_fut => {
                tracing::info!("latam sites deadline reached with {} streams from completed sites", out.len());
                break;
            }
            next = pending.next() => {
                match next {
                    Some((_name, mut streams)) => out.append(&mut streams),
                    None => break,
                }
            }
        }
    }

    out
}
