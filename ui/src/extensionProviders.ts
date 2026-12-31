interface ExtensionProvider {
  name: string;
  category: string;
  setup: string;
  description: string;
  supportsManifest: boolean;
  publicManifest?: string;
}

export const extensionProviders: ExtensionProvider[] = [
  {
    name: "AIOStreams", category: "Sources", setup: "https://aiostreams.org/configuration/setup/",
    description: "Import the direct manifest URL for your configuration. Lighthouse can play supported HTTP streams.",
    supportsManifest: true,
  },
  {
    name: "Torrentio", category: "Sources", setup: "https://torrentio.strem.fun/configure",
    description: "Import the manifest for your Torrentio configuration.",
    supportsManifest: true,
  },
  {
    name: "Comet", category: "Sources", setup: "https://comet.elfhosted.com/",
    description: "Import your configured manifest from this host or your own instance. HTTP sources use the existing playback flow.",
    supportsManifest: true,
  },
  {
    name: "MediaFusion", category: "Sources and catalogs", setup: "https://github.com/mhdzumair/MediaFusion/blob/main/docs/getting-started/quick-start.md",
    description: "Import your configured manifest for movie and series catalogs and supported HTTP sources.",
    supportsManifest: true,
  },
  {
    name: "AIOMetadata", category: "Catalogs and metadata", setup: "https://aiometadata.elfhosted.com/configure",
    description: "Choose your catalog and metadata sources, then import the manifest for that configuration.",
    supportsManifest: true,
  },
  {
    name: "Trakt TV", category: "Catalogs", setup: "https://trakt.dexter21767.com/",
    description: "Authorize Trakt in the provider’s setup, then import the manifest for your lists and catalogs.",
    supportsManifest: true,
  },
  {
    name: "Rating Aggregator", category: "Ratings", setup: "https://rating-aggregator.elfhosted.com/configure/",
    description: "Import the configured manifest. Ratings appear where the provider returns them as supported title metadata.",
    supportsManifest: true,
  },
  {
    name: "OpenSubtitles PRO", category: "Subtitles", setup: "https://opensubtitlesv3-pro.dexter21767.com/configure/",
    description: "Choose your languages in setup and import the configured manifest. Then find subtitles for the current movie or episode in the player.",
    supportsManifest: true,
  },
  {
    name: "SubSource", category: "Subtitles", setup: "https://subsource.strem.top/configure",
    description: "Import your configured manifest, then use Find subtitles in the player.",
    supportsManifest: true,
  },
  {
    name: "AIOManager", category: "External tool", setup: "https://aiomanager.elfhosted.com/",
    description: "Manages extensions on Stremio accounts through its own web app.",
    supportsManifest: false,
  },
  {
    name: "Peerflix", category: "Sources", setup: "https://config.peerflix.mov/",
    description: "Import the manifest for your Peerflix configuration.",
    supportsManifest: true,
  },
  {
    name: "ThePirateBay+", category: "Peer-to-peer", setup: "https://github.com/TheBeastLT/stremio-thepiratebay-plus",
    description: "Browse the provider’s setup instructions for its peer-to-peer extension.",
    supportsManifest: false,
  },
];

export function normalizeManifestAddress(value: string): string {
  return value.trim().replace(/^stremio:\/\//i, "https://");
}
