//! Dev probe: run individual LATAM site scrapers against the live network.
//! Usage: cargo run --example latam_probe -- <site[,site...]> <title> <year> <imdb> <movie|series> [tmdb] [season] [episode]

use moviebox_stremio_addon::providers::latam::sites;
use moviebox_stremio_addon::providers::latam::LatamMeta;
use std::time::Instant;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 6 {
        eprintln!("usage: latam_probe <site[,site...]|all> <title> <year> <imdb> <movie|series> [tmdb] [season] [episode]");
        std::process::exit(2);
    }
    let names: Vec<String> = args[1].split(',').map(|s| s.trim().to_string()).collect();
    let meta = LatamMeta {
        title: args[2].clone(),
        alt_titles: vec![],
        year: args[3].parse().ok(),
        media_type: args[4].clone(),
        imdb_id: args[5].clone(),
        tmdb_id: args.get(6).and_then(|s| s.parse().ok()),
    };
    let season: Option<u32> = args.get(7).and_then(|s| s.parse().ok()).filter(|_| meta.is_series());
    let episode: Option<u32> = args.get(8).and_then(|s| s.parse().ok()).filter(|_| meta.is_series());
    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(std::time::Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .unwrap();

    let start = Instant::now();
    let streams = if names.len() == 1 && names[0] == "all" {
        sites::run_all(
            &client,
            false,
            &meta,
            season,
            episode,
            std::time::Duration::from_millis(6000),
        )
        .await
    } else {
        macro_rules! run {
            ($m:ident) => {
                if names.iter().any(|n| n == stringify!($m)) {
                    let t = Instant::now();
                    let r = sites::$m::fetch(&client, false, &meta, season, episode).await;
                    println!(
                        "[{}] {} streams in {} ms",
                        stringify!($m),
                        r.len(),
                        t.elapsed().as_millis()
                    );
                    for s in &r {
                        println!(
                            "    {} | {} | h={} | rank={} | {} | ref={:?} origin={:?} eh={}",
                            s.provider, s.audio_language, s.height, s.cdn_rank, s.url, s.referer, s.origin, s.extra_headers.len()
                        );
                    }
                    r
                } else {
                    Vec::new()
                }
            };
        }
        let mut all = Vec::new();
        all.extend(run!(pelisplus));
        all.extend(run!(cinecalidad));
        all.extend(run!(hackstore));
        all.extend(run!(lamovie));
        all.extend(run!(areshd));
        all.extend(run!(cuevana));
        all.extend(run!(homecine));
        all.extend(run!(cinemitas));
        all.extend(run!(pelis182));
        all.extend(run!(allpeliculas));
        all.extend(run!(verpelis));
        all.extend(run!(pelispedia));
        all.extend(run!(seriesmetro));
        all.extend(run!(seriesflix));
        all.extend(run!(pelispanda));
        all.extend(run!(hdfull));
        all.extend(run!(detodopeliculas));
        all.extend(run!(entrepeliculasyseries));
        all.extend(run!(elifilms));
        all.extend(run!(embed69));
        all.extend(run!(sololatino));
        all.extend(run!(xupalace));
        all.extend(run!(peliserieshoy));
        all.extend(run!(poseidonhd));
        all.extend(run!(serieskao));
        all.extend(run!(pelisforte));
        all.extend(run!(repelishd));
        all.extend(run!(kindor));
        all.extend(run!(cineclasico));
        all.extend(run!(animeflv));
        all.extend(run!(jkanime));
        all.extend(run!(tioanime));
        all.extend(run!(henaojara));
        all.extend(run!(animeav1));
        all.extend(run!(monoschinos));
        all.extend(run!(latanime));
        all.extend(run!(doramasflix));
        all.extend(run!(doramasyt));
        all.extend(run!(veronline));
        all.extend(run!(zoowomaniacos));
        all
    };
    println!(
        "TOTAL {} streams in {} ms",
        streams.len(),
        start.elapsed().as_millis()
    );
    for s in &streams {
        println!(
            "  * {} | {} | {}p | {}",
            s.provider, s.audio_language, s.height, s.url
        );
    }
}
