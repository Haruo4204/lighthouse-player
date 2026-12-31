import { create } from "zustand";
import type { HomeCard } from "../types/generated/HomeCard";

export type EpisodeNumber = { season: number; episode: number };

/** What the viewer asked to watch. */
export interface PlayRequest {
  card?: HomeCard;
  episode?: EpisodeNumber | undefined;
  file?: string;
}

interface PlaybackState {
  request: PlayRequest | undefined;
  /** The video itself is on screen, behind a transparent page. */
  uncovered: boolean;
  start: (request: PlayRequest) => void;
  setUncovered: (value: boolean) => void;
  finish: () => void;
}

export const usePlayback = create<PlaybackState>((set) => ({
  request: undefined,
  uncovered: false,
  start: (request) => set({ request }),
  setUncovered: (uncovered) => set({ uncovered }),
  finish: () => set({ request: undefined, uncovered: false }),
}));
