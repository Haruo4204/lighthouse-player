import type { BackdropView } from './types';

/** Where a cover-fitted backdrop lands in a stage, in CSS px. */
export function coverRect(sw: number, sh: number, w: number, h: number, view: BackdropView) {
  const scale = Math.max(w / sw, h / sh) * view.zoom;
  const dw = sw * scale;
  const dh = sh * scale;
  return { left: (w - dw) * (0.5 + view.x / 2), top: (h - dh) * (0.5 + view.y / 2), width: dw, height: dh };
}

export function coverUv(sw: number, sh: number, w: number, h: number, view: BackdropView): [number, number, number, number] {
  const r = coverRect(sw, sh, w, h, view);
  return [-r.left / r.width, -r.top / r.height, w / r.width, h / r.height];
}
