import type { CSSProperties } from 'react';
import { placeFilters } from './light';
import { DEFAULT_PARAMS } from './params';
import './glass.css';

placeFilters();
const { blur, saturation, tint, edge } = DEFAULT_PARAMS;
const body = (light: 'icons' | 'text'): CSSProperties => ({
  backdropFilter: `blur(${blur}px) saturate(${saturation}%) url(#glass-${light})`,
  background: `rgb(255 255 255 / ${tint}%)`,
});
const BODY = { icons: body('icons'), text: body('text') };
const RIM = { '--glass-edge': edge / 100 } as CSSProperties;

/**
 * Glass behind the content of its positioned parent. The parent sets the shape
 * with border-radius, and fades with `--glass-opacity`, never with `opacity`:
 * opacity, filter, mask and clip-path would cut the backdrop off.
 *
 * It has no size of its own to work out, so a surface can grow at the full
 * rate of the screen. Bending the rim here (feDisplacementMap) cost half of
 * the frames for something the blur hides anyway.
 *
 * `calm` is for glass that carries text: it holds bright pictures back more, so
 * white words stay readable. Dark scenes look the same either way.
 */
export function Glass({ calm = false }: { calm?: boolean }) {
  return <span className="glass-pane" aria-hidden="true">
    <span className="glass-layer" style={BODY[calm ? 'text' : 'icons']} />
    <span className="glass-layer glass-rim" style={RIM} />
  </span>;
}
