import playbackPresets from "../../registry/playback-presets.json";

interface ExtensionProvider {
  id?: string;
  name: string;
  setup: string;
  description: string;
  publicManifest?: string | null;
}

export const extensionProviders: ExtensionProvider[] = [
  ...playbackPresets,
  {
    name: "Trakt TV", setup: "https://trakt.dexter21767.com/",
    description: "Authorize Trakt in the provider’s setup, then import the manifest for your lists and catalogs.",
  },
  {
    name: "Rating Aggregator", setup: "https://rating-aggregator.elfhosted.com/configure/",
    description: "Import the configured manifest. Ratings appear where the provider returns them as supported title metadata.",
  },
  {
    name: "OpenSubtitles PRO", setup: "https://opensubtitlesv3-pro.dexter21767.com/configure/",
    description: "Choose your languages in setup and import the configured manifest. Then find subtitles for the current movie or episode in the player.",
  },
  {
    name: "SubSource", setup: "https://subsource.strem.top/configure",
    description: "Import your configured manifest, then use Find subtitles in the player.",
  },
  {
    name: "AIOManager", setup: "https://aiomanager.elfhosted.com/",
    description: "Manages extensions on Stremio accounts through its own web app.",
  },
  {
    name: "ThePirateBay+", setup: "https://github.com/TheBeastLT/stremio-thepiratebay-plus",
    description: "Browse the provider’s setup instructions for its peer-to-peer extension.",
  },
];

export function normalizeManifestAddress(value: string): string {
  return value.trim().replace(/^stremio:\/\//i, "https://");
}
