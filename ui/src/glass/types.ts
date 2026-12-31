/** Everything a glass technique can be tuned with. Units are what the UI shows. */
export interface GlassParams {
  /** White tint over the glass, percent. */
  tint: number;
  /** Gaussian sigma, CSS px. */
  blur: number;
  /** Optical strength, percent. */
  refraction: number;
  /** Rim light and reflection, percent. */
  edge: number;
  /** Backdrop saturation, percent (100 = unchanged). */
  saturation: number;
  /** Colour dispersion, percent. */
  chroma: number;
  /** Corner radius, CSS px. */
  radius: number;
  stiffness: number;
  damping: number;
  mass: number;
}

export interface SpringConfig {
  stiffness: number;
  damping: number;
  mass: number;
}

export type SourceElement = HTMLImageElement | HTMLVideoElement | HTMLCanvasElement;

/** The pixels behind the glass. The renderer samples `el`. */
export interface BackdropSource {
  el: SourceElement;
  width: number;
  height: number;
  /** Increments whenever new pixels are available, so uploads can be skipped. */
  version: number;
}

/** Shift and zoom of the backdrop inside the stage. x and y run from -1 to 1. */
export interface BackdropView {
  x: number;
  y: number;
  zoom: number;
}

/** One piece of glass, in CSS px relative to the stage. */
export interface Lens {
  x: number;
  y: number;
  w: number;
  h: number;
  r: number;
  opacity: number;
  /** For lists of text: holds bright pictures back more. */
  calm: boolean;
}

export interface FrameInput {
  source: BackdropSource;
  /** Stage-to-source mapping: uv = [0..1] stage * [2,3] + [0,1]. */
  uv: [number, number, number, number];
  lenses: Lens[];
  params: GlassParams;
  time: number;
  dt: number;
}

/** A renderer that paints all the glass of one stage into a single canvas. */
export interface CanvasRenderer {
  resize(width: number, height: number, dpr: number): void;
  render(frame: FrameInput): void;
  /** Pointer contact, CSS px. Strength 0..1. */
  touch?(x: number, y: number, strength: number): void;
  /** Keep rendering even when nothing changed (simulation still moving). */
  busy?(): boolean;
  dispose(): void;
}

export interface GlassTechnique {
  create(canvas: HTMLCanvasElement): CanvasRenderer | Promise<CanvasRenderer>;
}
