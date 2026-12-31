import type { CSSProperties } from "react";
import type { PlayerAppearance } from "./types/generated/PlayerAppearance";

type Choice = {
  key: "subtitleFont" | "subtitleSize" | "subtitleWeight" | "subtitleColor" | "subtitleShadow" | "subtitleBackground" | "subtitlePosition";
  label: string;
  options: readonly (readonly [value: string, name: string])[];
};

/** The same choices in Settings and in the player. */
export const SUBTITLE_CHOICES: readonly Choice[] = [
  { key: "subtitleSize", label: "Size", options: [["0.8", "Small"], ["1", "Standard"], ["1.25", "Large"], ["1.6", "Largest"]] },
  { key: "subtitleFont", label: "Font", options: [["modern", "Modern"], ["system", "System"], ["serif", "Serif"]] },
  { key: "subtitleWeight", label: "Weight", options: [["regular", "Regular"], ["medium", "Medium"], ["bold", "Bold"]] },
  { key: "subtitleColor", label: "Color", options: [["white", "White"], ["yellow", "Yellow"], ["cyan", "Cyan"], ["green", "Green"]] },
  { key: "subtitleShadow", label: "Shadow", options: [["soft", "Soft"], ["strong", "Strong"], ["outline", "Outline"]] },
  { key: "subtitleBackground", label: "Background", options: [["0", "None"], ["0.35", "Light"], ["0.55", "Medium"], ["0.72", "Dark"]] },
  { key: "subtitlePosition", label: "Position", options: [["low", "Low"], ["standard", "Standard"], ["high", "High"]] },
];

const COLORS: Record<string, string> = { yellow: "#f2d479", cyan: "#9fe3f0", green: "#a8e6a1" };
const WEIGHTS: Record<string, number> = { regular: 500, medium: 600, bold: 700 };
const SHADOWS: Record<string, string> = {
  strong: "0 0 .07em #000, 0 0 .1em #000d, 0 .06em .14em #000d",
  outline: "0 0 .05em #000, 0 0 .05em #000, 0 0 .05em #000, 0 0 .05em #000",
};

/** How the player will draw a line, for the preview in Settings. */
export function subtitleStyle(look: PlayerAppearance): CSSProperties {
  const boxed = look.subtitleBackground > 0;
  return {
    fontFamily: look.subtitleFont === "serif" ? "\"Times New Roman\", serif"
      : look.subtitleFont === "system" ? "\"Segoe UI\", sans-serif" : "\"Lighthouse Subtitles\", sans-serif",
    fontWeight: WEIGHTS[look.subtitleWeight] ?? 600,
    fontSize: `${look.subtitleSize}em`,
    color: COLORS[look.subtitleColor] ?? "#fff",
    textShadow: boxed ? "none" : SHADOWS[look.subtitleShadow] ?? "0 0 .08em #000c, 0 0 .12em #0008, 0 .05em .14em #0009",
    background: boxed ? `rgb(0 0 0 / ${look.subtitleBackground})` : "none",
  };
}
