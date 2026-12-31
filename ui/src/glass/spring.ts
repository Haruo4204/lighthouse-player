import { useEffect, useRef } from 'react';
import { onFrame } from './frame';
import type { SpringConfig } from './types';

const STEP = 1 / 480;

/** Damped spring with a fixed step, so motion is identical at 60 and 240 Hz. */
export class Spring {
  value: number;
  velocity = 0;
  target: number;
  config: SpringConfig;
  private stop: (() => void) | null = null;
  private left = 0;
  private readonly listener: (value: number) => void;

  constructor(value: number, config: SpringConfig, listener: (value: number) => void) {
    this.value = this.target = value;
    this.config = config;
    this.listener = listener;
  }

  to(target: number) {
    this.target = target;
    if (this.value !== target || this.velocity !== 0) this.stop ??= onFrame('spring', (dt) => this.advance(dt));
  }

  advance(dt: number) {
    this.left += Math.min(dt, 0.05);
    const { stiffness, damping, mass } = this.config;
    while (this.left >= STEP) {
      this.left -= STEP;
      this.velocity += ((stiffness * (this.target - this.value) - damping * this.velocity) / mass) * STEP;
      this.value += this.velocity * STEP;
    }
    // Rest is relative to the scale of the motion, so 0..1 and 0..300 px both settle cleanly.
    const scale = Math.max(1, Math.abs(this.target));
    if (Math.abs(this.velocity) < 0.004 * scale && Math.abs(this.target - this.value) < 0.0008 * scale) {
      this.value = this.target;
      this.velocity = 0;
      this.dispose();
    }
    this.listener(this.value);
  }

  dispose() {
    this.stop?.();
    this.stop = null;
  }
}

/** Animates towards `target` and hands each value to `apply`, without React renders. */
export function useSpring(target: number, config: SpringConfig, apply: (value: number) => void) {
  const applyRef = useRef(apply);
  applyRef.current = apply;
  const spring = useRef<Spring | null>(null);
  spring.current ??= new Spring(target, config, (v) => applyRef.current(v));
  spring.current.config = config;
  useEffect(() => {
    const s = spring.current!;
    applyRef.current(s.value);
    return () => s.dispose();
  }, []);
  useEffect(() => spring.current!.to(target), [target]);
  return spring.current;
}
