import { createContext, use, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { CSSProperties, PointerEvent, ReactNode, Ref } from 'react';
import { onFrame } from './frame';
import { coverRect, coverUv } from './optics';
import type { BackdropSource, BackdropView, CanvasRenderer, GlassParams, GlassTechnique, Lens } from './types';
import './glass.css';

interface StageContext {
  params: GlassParams;
  register(el: HTMLElement): () => void;
}
const Context = createContext<StageContext | null>(null);

export interface GlassStageProps {
  technique: GlassTechnique;
  params: GlassParams;
  source: BackdropSource | null;
  view?: BackdropView;
  /**
   * `direct` puts the real source element (video, image, canvas) behind the glass.
   * `mirror` paints a copy, so many stages can share one source.
   * `none` paints nothing: the picture is already on screen, outside the page.
   */
  backdrop?: 'direct' | 'mirror' | 'none';
  className?: string;
  style?: CSSProperties;
  children?: ReactNode;
  onStatus?(message: string | null): void;
  onPointerDown?(e: PointerEvent<HTMLDivElement>): void;
  /** CPU milliseconds this stage spent issuing its last frame. */
  onCost?(ms: number): void;
}

const CENTER: BackdropView = { x: 0, y: 0, zoom: 1 };
const dprNow = () => Math.min(window.devicePixelRatio || 1, 2);

/** Hosts a backdrop and any number of GlassSurface children drawn with one technique. */
export function GlassStage(props: GlassStageProps) {
  const { technique, params, source, backdrop = 'direct', className, style, children } = props;
  const root = useRef<HTMLDivElement>(null);
  const backdropHost = useRef<HTMLDivElement>(null);
  const glassHost = useRef<HTMLDivElement>(null);
  const surfaces = useRef(new Set<HTMLElement>());
  const renderer = useRef<CanvasRenderer | null>(null);
  const [generation, setGeneration] = useState(0);
  const live = useRef(props);
  live.current = props;
  const rendererSize = useRef('');
  const signature = useRef('');

  // Renderer lifetime. The canvas is created here because a canvas is bound to
  // one context type for life, and techniques use different ones.
  useEffect(() => {
    const status = (m: string | null) => live.current.onStatus?.(m);
    status(null);
    const canvas = document.createElement('canvas');
    canvas.className = 'glass-canvas';
    glassHost.current!.append(canvas);
    let disposed = false;
    const rebuild = (e?: Event) => {
      e?.preventDefault();
      if (!disposed) setGeneration((g) => g + 1);
    };
    canvas.addEventListener('webglcontextlost', rebuild);
    canvas.addEventListener('glassdevicelost', rebuild);
    Promise.resolve()
      .then(() => technique.create(canvas))
      .then(
        (r) => {
          if (disposed) return r.dispose();
          renderer.current = r;
          rendererSize.current = signature.current = '';
        },
        (err: unknown) => status(err instanceof Error ? err.message : String(err)),
      );
    return () => {
      disposed = true;
      renderer.current?.dispose();
      renderer.current = null;
      canvas.remove();
    };
  }, [technique, generation]);

  // Backdrop element.
  useLayoutEffect(() => {
    const host = backdropHost.current!;
    if (!source || backdrop === 'none') return;
    if (backdrop === 'direct') {
      source.el.classList.add('glass-backdrop-el');
      host.append(source.el);
      return () => {
        source.el.classList.remove('glass-backdrop-el');
        source.el.removeAttribute('style');
        if (source.el.parentElement === host) source.el.remove();
      };
    }
    const canvas = document.createElement('canvas');
    canvas.className = 'glass-mirror';
    host.append(canvas);
    return () => canvas.remove();
  }, [source, backdrop]);

  useEffect(() => {
    let last = '';
    let settle = 0;
    let shown: BackdropSource | null = null;
    const drawMirror = (canvas: HTMLCanvasElement, src: BackdropSource, w: number, h: number, v: BackdropView) => {
      const dpr = dprNow();
      const pw = Math.round(w * dpr);
      const ph = Math.round(h * dpr);
      if (canvas.width !== pw || canvas.height !== ph) {
        canvas.width = pw;
        canvas.height = ph;
      }
      const r = coverRect(src.width, src.height, pw, ph, v);
      canvas.getContext('2d', { alpha: false })!.drawImage(src.el, r.left, r.top, r.width, r.height);
    };
    return onFrame('stage', (dt, now) => {
      const p = live.current;
      const el = root.current;
      const src = p.source;
      if (!el || !src?.width) return;
      if (src.el instanceof HTMLVideoElement && src.el.readyState < 2) return; // no frame to sample yet
      const start = performance.now();
      if (src !== shown) {
        // Two stills can share size and version, so identity has to count too.
        shown = src;
        last = signature.current = '';
      }
      const box = el.getBoundingClientRect();
      const w = el.clientWidth;
      const h = el.clientHeight;
      if (!w || !h || box.bottom < 0 || box.top > innerHeight) return; // scrolled away
      const v = p.view ?? CENTER;

      const key = `${w}|${h}|${v.x}|${v.y}|${v.zoom}|${src.width}|${src.height}|${dprNow()}`;
      const node = backdropHost.current!.firstElementChild;
      if (p.backdrop === 'mirror') {
        const full = `${key}|${src.version}`;
        if (full !== last && node instanceof HTMLCanvasElement) drawMirror(node, src, w, h, v);
        last = full;
      } else if (p.backdrop !== 'none' && (key !== last || !src.el.style.width)) {
        const r = coverRect(src.width, src.height, w, h, v);
        src.el.style.cssText = `width:${r.width}px;height:${r.height}px;transform:translate3d(${r.left}px,${r.top}px,0)`;
        last = key;
      }

      const uv = coverUv(src.width, src.height, w, h, v);
      const lenses: Lens[] = [];
      let sig = `${key}|${src.version}|${JSON.stringify(p.params)}`;
      for (const s of surfaces.current) {
        const opacity = Number(s.style.getPropertyValue('--glass-opacity') || 1);
        if (opacity < 0.01) continue;
        const b = s.getBoundingClientRect();
        if (b.width < 2 || b.height < 2) continue;
        const lens = {
          x: b.left - box.left - el.clientLeft,
          y: b.top - box.top - el.clientTop,
          w: b.width,
          h: b.height,
          r: Math.min(s.dataset.round ? Infinity : p.params.radius, b.width / 2, b.height / 2),
          opacity: Math.min(1, opacity),
          calm: s.dataset.calm === 'true',
        };
        lenses.push(lens);
        sig += `|${lens.x.toFixed(2)},${lens.y.toFixed(2)},${lens.w.toFixed(2)},${lens.h.toFixed(2)},${opacity.toFixed(3)}`;
      }

      const gpu = renderer.current;
      if (gpu) {
        const size = `${w}|${h}|${dprNow()}`;
        if (size !== rendererSize.current) {
          gpu.resize(w, h, dprNow());
          rendererSize.current = size;
        }
        // A still picture under still glass costs nothing; allow a short tail for easing.
        if (sig !== signature.current) settle = now + 600;
        if (now < settle || gpu.busy?.()) {
          signature.current = sig;
          gpu.render({ source: src, uv, lenses, params: p.params, time: now / 1000, dt: Math.min(dt, 0.05) });
        }
      }
      p.onCost?.(performance.now() - start);
    });
  }, []);

  const register = useCallback((el: HTMLElement) => {
    surfaces.current.add(el);
    return () => void surfaces.current.delete(el);
  }, []);
  const context = useMemo(() => ({ params, register }), [params, register]);

  const touch = (e: PointerEvent<HTMLDivElement>, strength: number) => {
    if (!renderer.current?.touch) return;
    const b = root.current!.getBoundingClientRect();
    renderer.current.touch(e.clientX - b.left, e.clientY - b.top, strength);
  };

  return (
    <div
      ref={root}
      className={`glass-stage ${className ?? ''}`}
      style={style}
      onPointerDown={(e) => {
        touch(e, 1);
        props.onPointerDown?.(e);
      }}
      onPointerMove={(e) => touch(e, 0.22)}
    >
      <div ref={backdropHost} className="glass-backdrop" />
      <div ref={glassHost} className="glass-host" />
      <Context value={context}>{children}</Context>
    </div>
  );
}

export interface GlassSurfaceProps {
  className?: string;
  style?: CSSProperties;
  children?: ReactNode;
  /** Ignore the radius setting and use fully round ends. */
  round?: boolean;
  /** For lists of text: holds bright pictures back more. */
  calm?: boolean;
  ref?: Ref<HTMLDivElement>;
}

/**
 * One piece of glass. Size and position it like any element; animate it with
 * transforms, width/height, and the `--glass-opacity` custom property.
 */
export function GlassSurface({ className, style, children, round, calm, ref }: GlassSurfaceProps) {
  const ctx = use(Context);
  if (!ctx) throw new Error('GlassSurface must be inside a GlassStage');
  const { params, register } = ctx;
  const el = useRef<HTMLDivElement | null>(null);
  useEffect(() => register(el.current!), [register]);

  return (
    <div
      ref={(node) => {
        el.current = node;
        if (typeof ref === 'function') ref(node);
        else if (ref) ref.current = node;
      }}
      className={`glass-surface ${className ?? ''}`}
      data-round={round}
      data-calm={calm}
      style={{ ...style, borderRadius: round ? 9999 : params.radius }}
    >
      <div className="glass-layer glass-rim" style={{ '--glass-edge': params.edge / 100 } as CSSProperties} />
      <div className="glass-content">{children}</div>
    </div>
  );
}
