import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { artworkUrl } from "./homeArtwork";
import type { HomeCard } from "./types/generated/HomeCard";

const MOST = 24;
const SETTLE_MS = 450;
const visible = new Map<string, readonly string[]>();
let timer = 0;

const wide = () => window.innerWidth * window.devicePixelRatio > 1920;

function flush() {
  // The first titles of every visible row, then the second ones, and so on.
  const rows = [...visible.values()];
  const ids = new Set<string>();
  for (let place = 0; ids.size < MOST && rows.some((row) => place < row.length); place++) {
    for (const row of rows) {
      const id = row[place];
      if (id && ids.size < MOST) ids.add(id);
    }
  }
  if (ids.size) void invoke("titles_prepare", { ids: [...ids], likely: false, wide: false }).catch(() => {});
}

/**
 * Details, logos and artwork of what is on screen are loaded once the page
 * comes to rest. Asking for other titles cancels whatever is still waiting.
 */
export function useAhead(row: string, ids: readonly string[], shown: boolean) {
  const key = ids.join();
  useEffect(() => {
    if (!shown || !key) return;
    visible.set(row, key.split(","));
    window.clearTimeout(timer);
    timer = window.setTimeout(flush, SETTLE_MS);
    return () => { visible.delete(row); };
  }, [row, key, shown]);
}

const pictures: HTMLImageElement[] = [];

/** The title under the pointer is the most likely next click: get all of it. */
export function prepareNow(card: HomeCard) {
  void invoke("titles_prepare", { ids: [card.id], likely: true, wide: wide() }).then(() => {
    if (!card.hasBackdrop) return;
    // Kept until a few others replace it, so that the decoded picture is reused.
    const picture = new Image();
    picture.crossOrigin = "anonymous";
    picture.src = artworkUrl(card, wide() ? "stage-wide" : "stage");
    void picture.decode().catch(() => {});
    pictures.push(picture);
    if (pictures.length > 4) pictures.shift();
  }).catch(() => {});
}
