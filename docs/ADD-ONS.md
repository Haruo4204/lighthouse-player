# Add-on setup

Start with a single stream provider. Open its setup page, choose your options, then copy the generated manifest URL into **Settings → Extensions**. If the provider offers a direct manifest, you can paste that URL as-is. Keep configured manifest URLs private when they contain service credentials.

## Starter add-ons in Lighthouse 0.2.1

Torrentio, Comet, MediaFusion, Peerflix, Streaming Catalogs, Anime Kitsu, OpenSubtitles v3, Public Domain Movies, and Internet Archive Movies & Shows are already enabled. You can disable or remove them in **Settings → Extensions**. The rest are available as optional presets, and some need your own account or server.

## Playback and setup

The **Extensions** page lists these add-ons. **Enable** previews a ready-to-install manifest. **Setup** opens the provider’s configuration page. After you enable a stream provider, **Play** tries eligible sources in priority order and can switch if the first source fails to start.

Windows testing confirmed live Torrentio playback with Blender’s *Big Buck Bunny* and automatic recovery from a deliberately broken HTTPS source to a working stream. Streaming availability varies by provider, configuration, and title. Comet returned HTTP 403 for the test title and MediaFusion and Peerflix returned no streams for it. Public Domain Movies returned a source for *The Kid*, but playback did not start in that test. The hosted TMDB add-on manifest timed out.

### Direct playback presets

Eligible HTTPS streams from these presets get the first playback attempt. If the first source fails to start, **Play** can automatically try another eligible source.

| Add-on | Setup |
| --- | --- |
| [Internet Archive Movies & Shows](https://archive-addon.onrender.com/) | Choose **Enable** and confirm the preview. Supplies streams for matching titles from a catalog you already use. |
| [Jellyfin](https://github.com/akarazniewicz/stremio-jellyfin) | Connect your Jellyfin server and install its generated manifest to play from your library. |
| [StremThru Store](https://stremthru.elfhosted.com/stremio/store) | Choose your storage service and install the configured manifest to play files from your account. |

Windows testing confirmed live Internet Archive playback of Blender’s *Big Buck Bunny*. With a deliberately broken HTTPS stream assigned to each of the three presets, the player automatically switched to a working backup and playback advanced. Live playback through a configured Jellyfin server or StremThru account was outside that test.

### Ranked add-ons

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
