<div align="center">

<img src="assets/icons/icon.svg" width="88" alt="">

# Lighthouse

One quiet place for your films, shows and anime.<br>
A media center for Windows with its own player. No account, no Lighthouse server.

**[Download](https://github.com/Haruo4204/lighthouse-player/releases/latest)** ·
[Set up add-ons](docs/ADD-ONS.md) ·
[Build it yourself](docs/BUILDING.md)

</div>

![Home](docs/page/home.png)

**Home** highlights a film and puts your movie shelves within reach. It learns what you like
from what you watch, and that stays on your computer.

## Download

**[Get the newest version](https://github.com/Haruo4204/lighthouse-player/releases/latest)** for 64-bit Windows 10 or 11.
It installs for you only, without an administrator.

If you use v0.1.0, close Lighthouse and install the new version over it. Future signed releases appear under **Settings → Updates**. [How updates work](docs/UPDATES.md)

The installer isn't code-signed, so Windows may say the publisher is unknown. The release lists its
SHA-256, so you can check the file you got.

## A look around

### Library

![Library](docs/page/library.png)

Everything in one place: your list, what you finished, what you didn't, collections, history and statistics.

### Search and details

| | |
|---|---|
| ![Search results](docs/page/search.png) | ![Details](docs/page/details.png) |
| **Search** asks every catalog at once. Look for a title, an actor or a director. | **Details** has one big Play button. Save a title for later or mark it as watched. |

<sub>Demo catalog shown in screenshots. Film artwork via [Cinemeta](https://v3-cinemeta.strem.io/manifest.json) and MetaHub belongs to its respective rights holders.</sub>

### Extensions

![Extensions](docs/page/extensions.png)

Lighthouse comes with starter catalog, playback, and subtitle extensions already enabled. Manage them or add your own:

1. Open **Settings → Extensions**.
2. Copy an add-on's setup address and choose your options in the browser.
3. Paste the manifest address you get, and press **Add**.

It follows the open Stremio add-on protocol. [Which add-ons to start with](docs/ADD-ONS.md)

Lighthouse 0.2.0 adds direct playback presets with automatic fallback. [See what was tested](docs/ADD-ONS.md#direct-playback-presets).

### Player

Subtitles, audio tracks, playback speed, episodes, and it carries on where you stopped.

The pictures show made-up titles. The photos in them come from Pexels and NASA.

## Good to know

- Lighthouse does not host films or shows. Its extensions connect to third-party catalogs and playback providers.
- Your library, history and settings are kept on your computer.
- It's made with Rust, Tauri, React and libmpv. [How it is built](docs/BUILDING.md#how-it-is-built)

Something wrong? [Tell us here](https://github.com/Haruo4204/lighthouse-player/issues).

## Licence

[MIT](LICENSE). The libraries, fonts and photos inside keep their own licences: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md),
[assets/fonts](assets/fonts), [assets/fixtures](assets/fixtures/README.md) and [the playback library's source](PLAYBACK-SOURCE.md).

The films and shows of a person come from Wikidata.

Lighthouse isn't made or approved by Stremio, TMDB, OpenSubtitles or any other service. It uses the TMDB
API but is not endorsed or certified by TMDB.
