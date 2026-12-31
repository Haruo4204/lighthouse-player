import { convertFileSrc } from "@tauri-apps/api/core";
import type { HomeCard } from "./types/generated/HomeCard";

export function artworkUrl(card: HomeCard, variant: string) {
  return `${convertFileSrc(card.id, "artwork")}/${variant}`;
}

/** One title can come from two providers under two IDs; it is still one title. */
export function withoutTwins(cards: HomeCard[], seen = new Set<string>()) {
  return cards.filter((card) => {
    const key = `${card.kind}|${card.year}|${card.title.toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim()}`;
    if (seen.has(card.id) || seen.has(key)) return false;
    seen.add(card.id).add(key);
    return true;
  });
}

const fallbackTone = { room: "#191715", leftScrim: 0, topScrim: 0 };

export function inspectArtwork(image: HTMLImageElement) {
  const canvas = document.createElement("canvas");
  canvas.width = 64;
  canvas.height = 36;
  const context = canvas.getContext("2d", { willReadFrequently: true });
  if (!context) return fallbackTone;
  context.drawImage(image, 0, 0, canvas.width, canvas.height);
  try {
    const pixels = context.getImageData(0, 0, canvas.width, canvas.height).data;
    const samples: { r: number; g: number; b: number; luma: number }[] = [];
    const left: number[] = [];
    const top: number[] = [];
    for (let i = 0; i < pixels.length; i += 4) {
      const [r, g, b] = [pixels[i] ?? 0, pixels[i + 1] ?? 0, pixels[i + 2] ?? 0];
      const luma = .2126 * r + .7152 * g + .0722 * b;
      const x = (i / 4) % canvas.width;
      const y = Math.floor(i / 4 / canvas.width);
      if (x < 29 && y < 22) left.push(luma);
      if (y < 7) top.push(luma);
      samples.push({ r, g, b, luma });
    }
    const dark = samples.sort((a, b) => a.luma - b.luma).slice(0, Math.floor(samples.length * .4));
    const average = (channel: "r" | "g" | "b") =>
      dark.reduce((total, pixel) => total + pixel[channel], 0) / dark.length / 255;
    const [r, g, b] = [average("r"), average("g"), average("b")];
    const max = Math.max(r, g, b);
    const min = Math.min(r, g, b);
    const difference = max - min;
    let hue = 35;
    if (difference > .01) {
      if (max === r) hue = 60 * ((g - b) / difference);
      else if (max === g) hue = 60 * (2 + (b - r) / difference);
      else hue = 60 * (4 + (r - g) / difference);
    }
    const lightness = (max + min) / 2;
    const saturation = difference > .01 ? difference / (1 - Math.abs(2 * lightness - 1)) : 0;
    const scrim = (zone: number[]) => {
      const value = zone.sort((a, b) => a - b)[Math.floor(zone.length * .98)] ?? 0;
      return value > 95 ? Math.min(.8, (value - 86) / (value - 14) + .03) : 0;
    };
    return {
      room: `color-mix(in srgb, #1b1917 79%, hsl(${Math.round(hue)} ${100 * Math.min(.55, saturation)}% 24%))`,
      leftScrim: scrim(left),
      topScrim: scrim(top),
    };
  } catch {
    return fallbackTone;
  }
}
