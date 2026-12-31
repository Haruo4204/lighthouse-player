# Lighthouse

A desktop media center for Windows: films, shows and anime from different catalogs in one library,
with its own player. I designed and built it as a personal project.

![Home](docs/home.png)

## What it does

- **One library** for titles from several catalogs, with watch progress, collections, history and statistics.
- **Search** over every catalog at once. Answers appear as they arrive, and Enter shows every match on one page.
- **People.** Search for an actor or director, or choose a name on a details page, to see their films and shows.
- **A Home page that adapts.** It learns what you like from what you watch. This happens on the
  computer; there is no Lighthouse account or server.
- **A built-in player** with subtitles, audio tracks, playback speed, episodes and resume.
- **Extensions** that follow the open Stremio add-on protocol.

| | |
|---|---|
| ![Search results](docs/search.png) | ![Details](docs/details.png) |

The pictures show made-up sample titles. The photos in them come from Pexels and NASA.

## How it is built

| Part | Made with |
|---|---|
| Program | Rust and Tauri 2, split into core, database, extensions, metadata and player |
| Interface | React 19, TypeScript, TanStack Query and Vite |
| Playback | libmpv, loaded as a separate library |
| Storage | SQLite on the computer |

Some of the parts I spent the most time on:

- **Glass interface.** One material for every panel, with animations that can turn round halfway.
- **Slow or broken services.** Each has its own time limit, saved answers are shown meanwhile, and one
  failing catalog doesn't hold up the others.
- **Testing.** More than 1,100 automated tests, and scripts that drive the real program through playback,
  stalled streams and updates.

## Try it

**[Download the installer](https://github.com/Haruo4204/lighthouse-player/releases/latest)** for 64-bit Windows 10 or 11.
It installs for you only, without an administrator.

![The installer](docs/installer.png)

Lighthouse starts without extensions. Open **Settings → Extensions** to add the ones you want.

The installer isn't code-signed, so Windows may say the publisher is unknown. The release lists its
SHA-256, so you can check the file you got.

Lighthouse contains no films or shows and no source of them.

## Add-on setup

Start with a single stream provider. Open its setup page, choose your options, then copy the generated manifest URL into **Settings → Extensions**. If the provider offers a direct manifest, you can paste that URL as-is. Keep configured manifest URLs private when they contain service credentials.

The table is the recommended setup order for the **0.1.0** download.

### In development

The development branch adds this ranked list to **Extensions**. **Enable** previews a ready-to-install manifest. **Setup** opens the provider’s configuration page. After you enable a stream provider, **Play** tries eligible sources in priority order and can switch if the first source fails to start. These changes are pending a packaged release.

Windows testing confirmed live Torrentio playback with Blender’s *Big Buck Bunny* and automatic recovery from a deliberately broken HTTPS source to a working stream. Streaming availability varies by provider, configuration, and title. Comet returned HTTP 403 for the test title and MediaFusion and Peerflix returned no streams for it. Public Domain Movies returned a source for *The Kid*, but playback did not start in that test. The hosted TMDB add-on manifest timed out.

| Priority | Add-on | Purpose and setup |
| --- | --- | --- |
| 1 | [Torrentio](https://torrentio.strem.fun/configure) | Streams. Choose providers and copy your configured manifest. |
| 2 | [Comet](https://github.com/g0ldyy/comet) | Streams. Choose a hosted instance or self-host, then configure the instance. |
| 3 | [MediaFusion](https://github.com/mhdzumair/MediaFusion) | Streams. Choose an instance and generate a manifest for your playback options. |
| 4 | [AIOStreams](https://github.com/Viren070/AIOStreams) | Unified stream providers. Configure provider order in one place and avoid adding the same providers twice. |
| 5 | [KnightCrawler](https://github.com/knightcrawler-stremio/knightcrawler) | Additional streams. Upstream documents self-hosting and a debrid service. |
| 6 | [Knaben](https://github.com/selmi2/stremio-knaben) | Additional torrent sources. Follow the project’s setup instructions or use a configured aggregator. |
| 7 | [Peerflix](https://addon.peerflix.mov/) | Backup streams. Configure the full add-on for service-backed playback. The [basic manifest](https://peerflix.mov/manifest.json) returns Spanish-language torrent sources. |
| 8 | [AIOMetadata](https://docs.elfhosted.com/app/aiometadata/) | Unified metadata and catalogs. Choose the sources you want in the instance’s configurator. |
| 9 | [The Movie Database Addon](https://github.com/mrcanelas/tmdb-addon) | Posters and descriptions. Use the project’s hosted manifest or configure your language and catalogs. |
| 10 | [Streaming Catalogs](https://7a82163c306e-stremio-netflix-catalog-addon.baby-beamup.club/configure) | Browse catalogs by service, including Netflix, HBO, Disney+ and Prime Video. Playback comes from a separate source. |
| 11 | [TMDB Discover+](https://tmdb-discover-plus.elfhosted.com/) | Build personalized discovery catalogs. The hosted configurator asks for a TMDB API key. |
| 12 | [Anime Kitsu](https://anime-kitsu.strem.fun/manifest.json) | Anime catalogs and metadata. Paste the manifest directly. |
| 13 | [OpenSubtitles v3](https://opensubtitles-v3.strem.io/manifest.json) | Multilingual subtitles. Paste the manifest directly. |
| 14 | [OpenSubtitles](https://opensubtitles.strem.io/stremio/v1) | Backup subtitles. Stremio lists this as a legacy endpoint. Use v3 first. |
| 15 | [Public Domain Movies](https://caching.stremio.net/publicdomainmovies.now.sh/manifest.json) | Public-domain film catalog. The add-on delivers movies as torrents. |

## Build it yourself

You need 64-bit Windows, [Rust](https://rustup.rs) with the Visual Studio C++ build tools, and Node.js 22 or newer.

```powershell
npm --prefix ui ci
npm --prefix ui run build
cargo build -p lighthouse-tauri --features custom-protocol
```

The program is then `target/debug/lighthouse.exe`. For playback, `packaging/windows/Get-Libmpv.ps1 -Execute -Download` fetches the
reviewed `libmpv-2.dll`; put it beside the program. Set `CHEZ_HARUO_CINEMA_SAMPLE=1` to look around with made-up titles.

| | |
|---|---|
| Tests | `cargo test --workspace` |
| Installer | `node packaging/windows/installer.mjs --empty` |
| Tests that drive the real program | `node tests/desktop/playback.mjs`, see [tests/desktop](tests/desktop/README.md) |

| Folder | What is in it |
|---|---|
| `crates/lighthouse-core` | Types and rules, without files or network |
| `crates/lighthouse-db` | The library in SQLite, migrations and backups |
| `crates/lighthouse-addon` | The extension protocol and safe fetching |
| `crates/lighthouse-metadata` | Catalogs, search, details and choosing a source |
| `crates/lighthouse-player` | Playback with libmpv |
| `src-tauri` | The desktop program around them |
| `ui` | The interface |

This is the current source without its earlier history. Some comments mention design notes that aren't published.

## Licence

[MIT](LICENSE). The libraries, fonts and photos inside keep their own licences: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md),
[assets/fonts](assets/fonts), [assets/fixtures](assets/fixtures/README.md) and [the playback library's source](PLAYBACK-SOURCE.md).

The films and shows of a person come from Wikidata.

Lighthouse isn't made or approved by Stremio, TMDB, OpenSubtitles or any other service. It uses the TMDB
API but is not endorsed or certified by TMDB.
