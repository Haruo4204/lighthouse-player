import type { CanvasRenderer, FrameInput, GlassTechnique } from '../types';
import { LIMITS } from '../light';
import { Gl, GLSL_COMMON, LENS_VERT } from './gl';

/**
 * The same glass as `Glass`, for pictures the page cannot reach, WebGL2.
 *
 * A clear body that shows the blurred picture in its own colours, and a narrow
 * bevel where the sharp picture is bent. The rim takes on a little of the
 * light next to it. The bright edge line is CSS (`glass-rim`).
 */
const FINAL = `${GLSL_COMMON}
in vec2 vPx; uniform sampler2D uSharp, uBlur; uniform vec4 uRect, uUv; uniform vec2 uRes;
uniform float uR, uDpr, uOpacity, uTint, uRefract, uEdge, uSat, uChroma, uKnee, uRoom; out vec4 o;
vec3 sharp(vec2 p) { return textureLod(uSharp, uUv.xy + clamp(p / uRes, 0., 1.) * uUv.zw, 0.).rgb; }
vec3 soft(vec2 p) { return texture(uBlur, p / uRes).rgb; }
void main() {
  vec2 b = uRect.zw * .5, p = vPx - uRect.xy - b; float d = sdBox(p, b, uR), a = smoothstep(.75, -.75, d); if (a <= 0.) discard;
  vec2 n = sdNormal(p, b, uR);
  float bevel = min(min(b.x, b.y) * .82, 26. * uDpr), t = clamp(-d / bevel, 0., 1.), rim = pow(1. - t, 2.2);
  vec2 shift = -n * rim * bevel * 1.9 * uRefract; float k = uChroma * .45, focus = smoothstep(.0, .6, t);
  vec3 bent = vec3(sharp(vPx + shift * (1. - k)).r, sharp(vPx + shift).g, sharp(vPx + shift * (1. + k)).b);
  vec3 c = mix(bent, soft(vPx + shift), .35 + .65 * focus);
  c = mix(c, soft(vPx + n * 22. * uDpr), pow(1. - t, 4.) * uEdge * .4);
  c = clamp(saturate3(c, uSat), 0., 1.);
  float l = dot(c, vec3(.2126, .7152, .0722)); if (l > uKnee) c *= (uKnee + uRoom * (1. - exp((uKnee - l) / uRoom))) / l;
  c += uTint * (1. - c);
  o = vec4(c, 1.) * a * uOpacity;
}`;

class Cinematic implements CanvasRenderer {
  private g: Gl;
  private w = 1;
  private h = 1;
  private dpr = 1;

  constructor(canvas: HTMLCanvasElement) {
    this.g = new Gl(canvas);
  }

  resize(w: number, h: number, dpr: number) {
    Object.assign(this, { w, h, dpr });
    this.g.resize(Math.round(w * dpr), Math.round(h * dpr));
  }

  render({ source, uv, lenses, params }: FrameInput) {
    const { g, w, h, dpr } = this;
    const { gl } = g;
    if (gl.isContextLost()) return;
    const sharp = g.upload(source);
    const blur = g.blurred(sharp, uv, params.blur * dpr);

    g.to(null);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    g.use('cinematic', FINAL, LENS_VERT);
    g.bind(0, 'uSharp', sharp);
    g.bind(1, 'uBlur', blur.tex);
    g.set('uUv', ...uv);
    g.set('uRes', w * dpr, h * dpr);
    g.set('uPad', 2);
    g.set('uDpr', dpr);
    g.set('uTint', params.tint / 100);
    g.set('uRefract', params.refraction / 100);
    g.set('uEdge', params.edge / 100);
    g.set('uSat', params.saturation / 100);
    g.set('uChroma', params.chroma / 100);
    for (const l of lenses) {
      g.set('uRect', l.x * dpr, l.y * dpr, l.w * dpr, l.h * dpr);
      g.set('uR', l.r * dpr);
      g.set('uOpacity', l.opacity);
      const limit = LIMITS[l.calm ? 'text' : 'icons'];
      g.set('uKnee', limit.knee);
      g.set('uRoom', limit.room);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
  }

  dispose() {
    this.g.dispose();
  }
}

export const cinematic: GlassTechnique = { create: (canvas) => new Cinematic(canvas) };
