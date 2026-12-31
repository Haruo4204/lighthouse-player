import type { PlaybackTrack } from "../types/generated/PlaybackTrack";

const names = new Intl.DisplayNames(["en"], { type: "language", fallback: "none" });

/** "eng" and "en" become "English"; anything that is not a language tag is kept. */
export function languageName(tag: string) {
  try {
    return names.of(tag.trim().replaceAll("_", "-")) ?? tag;
  } catch {
    return tag;
  }
}

/** A readable name for each track; codecs appear only to tell twins apart. */
export function trackNames(tracks: PlaybackTrack[]) {
  const rows = tracks.map((track) => {
    const language = track.language ? languageName(track.language) : undefined;
    const title = track.title?.trim();
    const adds = title && !language?.toLowerCase().includes(title.toLowerCase()) ? title : undefined;
    return {
      track,
      name: language ?? adds ?? (track.kind === "audio" ? "Original audio" : `Subtitles ${track.id}`),
      note: [language ? adds : undefined, track.forced ? "Forced" : undefined,
        track.hearingImpaired ? "SDH" : undefined, track.external ? "Added" : undefined].filter(Boolean).join(" · "),
    };
  });
  return rows.map((row) => rows.some((other) => other !== row && other.name === row.name && other.note === row.note)
    ? { ...row, note: [row.note, row.track.detail || `Track ${row.track.id}`].filter(Boolean).join(" · ") } : row);
}
