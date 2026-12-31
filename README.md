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

No extensions are installed. Lighthouse starts empty and leads you to the page where you add the ones you want.

The installer isn't code-signed, so Windows may say the publisher is unknown. The release lists its
SHA-256, so you can check the file you got.

Lighthouse contains no films or shows and no source of them.

## Closed source

The source code isn't public. This page has the program and its description. See [LICENSE](LICENSE).
The free libraries inside keep their own licences: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
and [the playback library's source](PLAYBACK-SOURCE.md).

The films and shows of a person come from Wikidata.

Lighthouse isn't made or approved by Stremio, TMDB, OpenSubtitles or any other service. It uses the TMDB
API but is not endorsed or certified by TMDB.
