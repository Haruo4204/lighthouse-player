import { useEffect, useRef } from 'react';
import { onFrame } from './frame';

/** cubic-bezier(.2, .8, .2, 1): quick to answer, long and soft to land, never past the end. */
export function ease(x: number) {
  if (x <= 0) return 0;
  if (x >= 1) return 1;
  const at = (t: number, a: number, b: number) => 3 * a * t * (1 - t) ** 2 + 3 * b * t * t * (1 - t) + t ** 3;
  let low = 0;
  let high = 1;
  for (let i = 0; i < 22; i++) {
    const t = (low + high) / 2;
    if (at(t, 0.2, 0.2) < x) low = t;
    else high = t;
  }
  return at((low + high) / 2, 0.8, 1);
}

/** The time everything that opens takes, in ms. */
export const GLIDE = 550;

/**
 * Moves towards `target` like a CSS transition and hands each value to
 * `apply`, without React renders. It can turn round at any moment: it carries
 * on from where it is, and the way back takes as long as the way it came.
 */
export function useGlide(target: number, ms: number, apply: (value: number) => void) {
  const latest = useRef(apply);
  latest.current = apply;
  const state = useRef({ value: target, start: target, origin: target, to: target, share: 1 });
  useEffect(() => { latest.current(state.current.value); }, []);
  useEffect(() => {
    const s = state.current;
    if (s.to === target) return;
    const done = s.to === s.start ? 1 : (s.value - s.start) / (s.to - s.start);
    const turned = target === s.origin && s.value !== s.to;
    s.share = turned ? done * s.share + 1 - s.share : 1;
    s.origin = turned ? s.to : s.value;
    const start = (s.start = s.value);
    s.to = target;
    const time = Math.max(1, ms * s.share);
    let elapsed = -1;
    const stop = onFrame('spring', (dt) => {
      // The loop has just woken up, so its first step is a guess.
      elapsed = elapsed < 0 ? 0 : elapsed + Math.min(dt, 0.05) * 1000;
      s.value = elapsed >= time ? target : start + (target - start) * ease(elapsed / time);
      if (s.value === target) stop();
      latest.current(s.value);
    });
    return stop;
  }, [target, ms]);
}
