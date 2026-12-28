# Guía técnica: fuentes y extractores en Español / Latino (2026)

Referencia técnica para ampliar este fork de `moviebox-stremio-addon` en **Rust puro (`reqwest` + `rustls`, sin navegador/Playwright)** corriendo en **Android / Termux (Galaxy A25 5G)**.

## 1. Extractores y agregadores evaluados

| Nombre | Referencia open-source | Mecanismo de extracción | Headers clave | Estado anti-bot (2026) | Idiomas | Viabilidad en Rust (`Termux`) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **VidHide** | `mosabbir-maruf/Decryptor`, `FxxMorgan/anime1v-api` | JS empaquetado (Dean Edwards `p,a,c,k,e,d`) -> HLS `.m3u8` | `Referer`, `Origin`, `User-Agent` | HTTP plano + unpacker | ES-LA, ES-ES, Sub ES | **Alta** (unpacker ~40–80 líneas en Rust) |
| **StreamWish** (`hlswish`, `hglink`) | `UnHided streamwish.py`, `Pigamer37/animeflv-stremio-addon` | Dean Edwards packed JS -> regex `.m3u8` | `Referer`, `Origin`, `User-Agent` | HTTP plano + **IP-bound** | ES-LA, ES-ES, Sub ES | **Alta** (tu IP residencial en Termux ayuda) |
| **FileMoon** | `walterwhite-69/AllManga.to-API` | Sigue `<iframe>` interno + Dean Edwards packed JS -> `.m3u8` | `Referer`, `Origin`, `User-Agent` | Moderado; rotación frecuente de dominios | ES-LA, ES-ES, Sub ES | **Alta** |
| **MixDrop** | `UnHided mixdrop.py`, `animeflv-stremio-addon` | Dean Edwards base-62 -> `MDCore.wurl` (MP4) | `Referer`, `User-Agent` | Bajo–moderado; **IP-bound** | Multi / ES | **Alta** |
| **OK.ru** | `youtube-dl odnoklassniki.py` | Atributo HTML `data-options` -> JSON `hlsManifestUrl` / `videos` | `Referer: https://ok.ru/`, `User-Agent` | Bajo en embeds públicos; **IP-bound** | Muy popular en ES-LA | **Alta** (solo HTML + `serde_json`) |
| **MP4Upload** | `AllManga.to-API`, `animeflv-stremio-addon` | Escaneo directo `<video>` / `vjs10` -> MP4 | `Referer: https://www.mp4upload.com/` | Bajo | Anime Sub ES / ES-LA | **Alta** |
| **StreamTape** | `UnHided streamtape.py`, `bytedream/stream-bypass` | Parseo JS/HTML de `get_video` + token -> MP4 | `Referer`, `User-Agent` | Bajo–moderado | Multi / ES | **Alta** |
| **VOE** | `Player798xy/nuvio-magyar-http`, `animeflv-stremio-addon` | Redirect + decodificación Base64 -> JSON `{ source }` | `Referer`, `User-Agent` | Moderado; rotación frecuente; **IP-bound** | ES-LA, ES-ES, Sub ES | **Media–Alta** |
| **Embed69** | `Gildedboy/ani-cli-mx`, `webstreamr-masoko` | Lista por idioma (`SUB`/`LAT`/`ESP`); películas usan `dataLink` / AES+PoW | `Referer: https://embed69.org/` | Moderado | ES-LA, ES-ES, Sub ES | **Media** (requiere replicar paso PoW/AES) |
| **Vimeus** | `Kokuuuuuun/Nuvio-Latino-Hub-Providers` | API embed directa por TMDB ID | `Referer`, `User-Agent` | Bajo–moderado | ES-LA | **Media–Alta** (falta inspeccionar JSON exacto) |
| **AnimeFLV / JKAnime** | `Pigamer37/animeflv-stremio-addon` | Enlaza `MP4Upload`, `YourUpload`, `OK.ru`, `StreamWish`, `MixDrop`, `VOE` | `Referer` del sitio + host | Mixto (**JKPlayer** usa cifrado fuerte) | Sub ES / ES-LA | **Media–Alta** (omitir JKPlayer) |
| **DoodStream** | `UnHided doodstream.py`, `darkryh/MoonGetter` | `/pass_md5/` + token | `Referer`, `User-Agent` | **Bloqueado (Cloudflare Turnstile)** | Multi | **Baja — omitir** sin navegador headless |
| **VerHDLink** | `WebStreamrMBG Issues`, `stremify#44` | Agregador comprometido/caído (nov 2026) | — | **Degradado / hackeado** | ES-LA / ES-ES | **Omitir** |

## 2. Qué ya trae MovieBox en este repo

- `src/providers/moviebox.rs` ya consulta **todos** los doblajes devueltos por `/data/subject/dubs` en paralelo y **conserva** los subtítulos en español de `/wefeed-mobile-bff/subject-api/get-ext-captions`.
- `src/providers/ranking.rs` ahora incluye un **boost opt-in** para Español Latino (`+400`) y Español (`+300`) cuando `PREFERRED_AUDIO` contiene `es-la` / `es` / `spa` / `spanish` / `latino` (manteniendo intactas las pruebas unitarias por defecto cuando se usa `en,original`).

## 3. Repositorios comunitarios activos en español/latino (2026)

- `https://github.com/KennethJYS/Nuvio-Providers-Latino` (providers HTTP para Nuvio)
- `https://github.com/latinokodi/latinuvio-V2` (32 providers HTTP ES-LA / ES-ES)
- `https://github.com/Kokuuuuuun/Nuvio-Latino-Hub-Providers`
- `https://github.com/Digitalito/Nuvio-lat-plugin`
- `https://mc.masoko.net/` (`webstreamr-masoko`, activo v0.71.1)
