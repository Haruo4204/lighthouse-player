/** One requestAnimationFrame loop for the whole library, in a fixed order. */
export type Phase = 'spring' | 'source' | 'stage' | 'measure';
type Tick = (dt: number, now: number) => void;

const phases: Record<Phase, Set<Tick>> = { spring: new Set(), source: new Set(), stage: new Set(), measure: new Set() };
const order: Phase[] = ['spring', 'source', 'stage', 'measure'];
let raf = 0;
let last = 0;

function loop(now: number) {
  raf = requestAnimationFrame(loop);
  const dt = last ? (now - last) / 1000 : 1 / 60;
  last = now;
  for (const phase of order) for (const tick of phases[phase]) tick(dt, now);
}

export function onFrame(phase: Phase, tick: Tick): () => void {
  phases[phase].add(tick);
  if (!raf) {
    last = 0;
    raf = requestAnimationFrame(loop);
  }
  return () => {
    phases[phase].delete(tick);
    if (raf && order.every((p) => phases[p].size === 0)) {
      cancelAnimationFrame(raf);
      raf = 0;
    }
  };
}
