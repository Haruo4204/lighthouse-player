/**
 * Lighthouse's Liquid Glass, taken from the Liquid Glass playground.
 *
 * `Glass` is for everything inside the app: it shows whatever the page has
 * painted behind it. `cinematic` needs the pixels themselves, so it is used
 * over video, which is drawn outside the page.
 */
export * from './types';
export { DEFAULT_PARAMS, springOf } from './params';
export { GlassStage, GlassSurface, type GlassStageProps, type GlassSurfaceProps } from './GlassStage';
export { Glass } from './Glass';
export { Spring, useSpring } from './spring';
export { GLIDE, useGlide } from './glide';
export { onFrame } from './frame';
export { cinematic } from './renderers/cinematic';
