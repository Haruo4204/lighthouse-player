import type { GlassParams, SpringConfig } from './types';

/**
 * The glass of Lighthouse, everywhere: 4 % tint, 12 px blur, 65 % edge
 * reflection, 165 % saturation. The bend at the rim is kept slight.
 */
export const DEFAULT_PARAMS: GlassParams = {
  tint: 4,
  blur: 12,
  refraction: 34,
  edge: 65,
  saturation: 165,
  chroma: 6,
  radius: 26,
  stiffness: 260,
  damping: 22,
  mass: 1,
};

export const PARAM_RANGES: Record<keyof GlassParams, { min: number; max: number; step: number }> = {
  tint: { min: 0, max: 40, step: 1 },
  blur: { min: 0, max: 40, step: 0.5 },
  refraction: { min: 0, max: 100, step: 1 },
  edge: { min: 0, max: 100, step: 1 },
  saturation: { min: 0, max: 250, step: 5 },
  chroma: { min: 0, max: 100, step: 1 },
  radius: { min: 0, max: 48, step: 1 },
  stiffness: { min: 40, max: 700, step: 10 },
  damping: { min: 4, max: 60, step: 1 },
  mass: { min: 0.3, max: 3, step: 0.1 },
};

/** Fills gaps and clamps, so imported or older presets can never break a renderer. */
export function sanitizeParams(input: unknown): GlassParams {
  const raw = (typeof input === 'object' && input !== null ? input : {}) as Record<string, unknown>;
  const out = { ...DEFAULT_PARAMS };
  for (const key of Object.keys(DEFAULT_PARAMS) as (keyof GlassParams)[]) {
    const value = raw[key];
    const { min, max } = PARAM_RANGES[key];
    if (typeof value === 'number' && Number.isFinite(value)) out[key] = Math.min(max, Math.max(min, value));
  }
  return out;
}

export const springOf = (p: GlassParams): SpringConfig => ({ stiffness: p.stiffness, damping: p.damping, mass: p.mass });
