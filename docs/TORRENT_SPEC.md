# Torrent streaming on the A25 mini-server (spec for the `torrent` branch)

Goal: the addon (running in Termux on the Galaxy A25, exposed through its existing Cloudflare tunnel)
can also stream torrents on demand, with automatic cleanup so phone storage never fills.

## Hard constraints
- Pure Rust, compiled into the existing binary (CI cross-compiles for `aarch64-linux-android` with NDK).
  **Avoid OpenSSL**; prefer rustls-based features. Keep dependencies minimal.
- Repo already has axum 0.8 + tokio + reqwest(rustls) + tracing + sqlite + hmac tokens.
- Do NOT touch cloudflared or the existing proxy semantics: play tokens stay HMAC-signed
  (`src/security.rs`, `TokenKind::Play`), routes live in `src/server.rs`, token→target resolution is
  `ProxyManager::verify_and_resolve` in `src/proxy.rs` (`RegisteredTarget` in `src/cache.rs`).
- Config via env in `src/config.rs` (parse_env_* helpers): `TORRENT_ENABLED` (default true),
  `TORRENT_HTTP_PORT` (default 3031, bind 127.0.0.1), `TORRENT_CACHE_GB` (default 12),
  `TORRENT_MAX_AGE_HOURS` (default 48).

## Recommended approach: embed `librqbit` (ikatson/rqbit, Rust, streaming-first torrent engine)
- Add crate `librqbit` (check latest API on docs.rs / GitHub; it has `Session`, `AddTorrent`,
  and an `http_api` module with axum routes: add torrent, list, stream file with Range support).
- Start the session lazily (first torrent use) so idle RAM cost is ~0 and existing flows are
  unaffected. Store data in `./data/torrents` (relative to SQLITE_PATH's dir or CWD like the db).
- Mount rqbit's HTTP API router inside our axum router under `/<SECRET_KEY>/_tr` (secret-protected
  like the rest) OR proxy to 127.0.0.1:<port>. Prefer nesting the axum Router directly (no extra port).
- Stream flow used by players: `GET /<public>/play/<token>` where the target URL is a magnet:
  1. Add magnet (dedupe by info-hash; reuse if already in session).
  2. Wait for metadata with a bounded timeout (e.g. 20s); if file index is known use it, else pick
     the largest video file (mp4/mkv/avi/ts/webm/mov/m4v).
  3. Record last-access time for cleanup.
  4. Proxy (or 302 to) rqbit's file stream endpoint so Range requests work (ExoPlayer needs 206).
  5. If metadata fails within timeout return 504 with a clear message (player will show error).
- Cleanup task (tokio interval every 10 min): remove torrents (with files) that:
  - are idle longer than TORRENT_MAX_AGE_HOURS, or
  - push total `TORRENT_CACHE_GB` over the cap (delete oldest-accessed first).
  Log every deletion (tracing::info).

## Stream listing integration
- Add `sites/hacktorrent.rs`: HackTorrent channel (torrents only). Endpoints were researched in
  `/home/alexisb/.hermes/cache/delegation/live/deleg_472a8cf7/task-0.log` (grep hacktorrent);
  reference python source likely under `/tmp/latam/` (alfa-addon channels/hacktorrent.py) and
  `https://hacktorrent.cc/wp-json/wpreact/v1/...` (search + movie/series → `downloads[]` with
  `download_link: magnet:?xt=urn:btih:...`). Series: episode endpoints per the reference.
- New stream flavor: add `#[serde(default)] pub is_torrent: bool` to `ResolvedStream` (defaultserde)
  + `extra_headers` etc. already exist. Fill `url` with the magnet, height from filename/res parsed
  (1080p/720p/...), `format` e.g. "MKV", `audio_language` from channel tags (Latino/Spanish).
- Formatting (`src/providers/ranking.rs`): badge `🧲 HackTorrent` (short code `HT`), filename hint
  with resolution; skip liveness probing for torrents (`src/liveness.rs` `filter_live_streams`
  should pass them through untouched).
- Registration: in `src/providers/mod.rs` `register_and_sign_stream` when `stream.is_torrent`:
  register target with `upstream_url = magnet`, `is_dash=false`, `is_hls=false`, and a flag so
  `handle_play` routes to the torrent handler. Ensure `validate_playback_url` doesn't reject magnets
  for this path.
- Keep MAGNET parsing unit-tested (info-hash v1/v2, display name).

## Tests & quality
- `cargo test --all-targets` must stay green (unit tests for magnet parse, file selection, cleanup
  threshold math).
- `cargo check --tests` clean; keep code style consistent with the repo.
- Do NOT run cargo build for android (CI does). If librqbit fails to build for android due to a
  dependency, document which and pick rustls-only features or a fallback (report in summary).
