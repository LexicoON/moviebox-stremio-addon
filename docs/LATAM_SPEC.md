# LATAM module spec (fork `moviebox-stremio-addon`, branch `latam-sources`)

Module root: `src/providers/latam/`
- `mod.rs` — `LatamClient`, `LatamMeta { title, alt_titles, year, media_type, imdb_id, tmdb_id }`,
  `resolved_from_direct(provider, direct, label, height: Option<u32>, cdn_rank: i32) -> ResolvedStream`.
- `http.rs` — helpers: `fetch(client, url, referer, timeout_ms) -> Option<Fetched{status,text,url}>`,
  `fetch_with_headers`, `fetch_json`, `unescape_html`, `first_capture`, `first_capture_i`, `all_captures`,
  `slugify`, `norm_title`, `quality_from_str`, `b64_decode`, `b64_decode_str`, `unpack_packer`, `BROWSER_UA`.
- `embeds.rs` — `DirectLink { url, is_hls, referer, user_agent, cookie }`, `classify_host`, `resolve_embed(client, embed_url, referer: Option<&str>) -> Option<DirectLink>`.
- `sites/mod.rs` — registry (`run_all`); each site file exposes:

```rust
pub async fn fetch(
    client: &reqwest::Client,
    allow_insecure: bool,
    meta: &LatamMeta,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<ResolvedStream>
```

References already cloned locally (DO NOT modify them):
- `/tmp/latam/latinokodi_latinuvio-V2/providers/*.js` (each provider = bundled helpers + site-specific code at the end of the file)
- `/tmp/latam/latinokodi_latinuvio-V2/providers/cdn_resolvers.js`, `resolvers/embeds.js`
- `/tmp/latam/genrry/extractors/hosts.py`, `/tmp/latam/genrry/utils/embed69_solver.py`
- `/tmp/latam/Pigamer37_animeflv-stremio-addon/routes/*.js`
- `/tmp/latam/APOLO_REPOS.json`, `/tmp/latam/APOLO_HOSTS.json` (extra repos + host viability notes)
- Template already written: `src/providers/latam/sites/pelisplus.rs`

Conventions:
- Provider name in `ResolvedStream.provider`: short human name of the site (e.g. "CineCalidad").
- `label` (audio language) must be one of `"Latino"`, `"Spanish"`, `"Spanish sub"`, `"English"`, `"Original"` (default "Latino" for Spanish-language sites; sub-only -> "Spanish sub").
- Emit streams via `resolved_from_direct("SiteName", direct, label, quality_from_str(...), cdn_rank)`; cdn_rank ~ 70-85.
- In Rust regex strings that contain `"` use raw strings with double hashes: `r##"..."##` (NOT `r#"..."#`).
- Do NOT edit `sites/mod.rs`, `embeds.rs` (unless you own it), `providers/mod.rs`, `Cargo.toml`.
- Do NOT run `cargo build/check/test` (single 2-core machine, parent compiles centrally). You MAY test scraping logic live with `curl`/`python3` against the real site to validate selectors.
- Sites can be blocked/slow from the PC IP: if a site returns 403/Cloudflare, note it and still implement a best-effort scraper (return empty on non-200).
- Timeouts: each site call must finish well under 4s total (use 5-8s per HTTP call max, few calls).
- Add `#[cfg(test)] mod tests` with at least 1-2 pure-parser unit tests per site using static HTML fixtures.
