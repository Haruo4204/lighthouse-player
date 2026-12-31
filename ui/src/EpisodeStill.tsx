import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useQuery } from "@tanstack/react-query";
import { create } from "zustand";
import { artworkUrl } from "./homeArtwork";
import type { HomeCard } from "./types/generated/HomeCard";
import type { SettingsView } from "./types/generated/SettingsView";
import type { WatchEpisode } from "./types/generated/WatchEpisode";
import styles from "./EpisodeStill.module.css";

/** Pictures the viewer asked to see. Kept until the app closes. */
const useRevealed = create<{ seen: ReadonlySet<string>; reveal: (id: string) => void }>((set) => ({
  seen: new Set(),
  reveal: (id) => set(({ seen }) => ({ seen: new Set(seen).add(id) })),
}));

/** Whether this episode's picture stays blurred for now. */
export function useSpoilers(card: HomeCard, item: WatchEpisode) {
  const on = useQuery({ queryKey: ["settings"], queryFn: () => invoke<SettingsView>("settings_view") }).data?.hideSpoilers ?? false;
  const id = `${card.id}:${item.season}:${item.episode}`;
  const seen = useRevealed((state) => state.seen.has(id));
  const reveal = useRevealed((state) => state.reveal);
  return { hidden: on && item.hasThumbnail && !item.watched && !seen, reveal: () => reveal(id) };
}

/** The episode's own picture; without one, the show's, with the number to tell episodes apart. */
export function EpisodeStill({ card, item, hidden }: { card: HomeCard; item: WatchEpisode; hidden: boolean }) {
  const [failed, setFailed] = useState(false);
  const [showFailed, setShowFailed] = useState(false);
  if (item.hasThumbnail && !failed) {
    return <img className={styles.still} data-hidden={hidden} src={artworkUrl(card, `episode-${item.season}-${item.episode}`)} alt=""
      loading="lazy" decoding="async" onError={() => setFailed(true)} />;
  }
  const variant = card.hasBackdrop ? "landscape" : card.hasPoster ? "poster" : undefined;
  return <>
    {variant && !showFailed && <img className={styles.show} data-poster={variant === "poster"} src={artworkUrl(card, variant)} alt=""
      loading="lazy" decoding="async" onError={() => setShowFailed(true)} />}
    <span className={styles.number}>{item.episode}</span>
  </>;
}
