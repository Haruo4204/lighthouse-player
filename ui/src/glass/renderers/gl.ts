import type { BackdropSource, FrameInput } from '../types';

export interface Target {
  tex: WebGLTexture;
  fbo: WebGLFramebuffer;
  w: number;
  h: number;
}

const FULLSCREEN = `#version 300 es
out vec2 vUv;
void main() { vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2); vUv = p; gl_Position = vec4(p * 2. - 1., 0., 1.); }`;

/** Quad around one lens. vPx is in stage pixels, origin top-left. */
export const LENS_VERT = `#version 300 es
uniform vec4 uRect; uniform vec2 uRes; uniform float uPad;
out vec2 vPx;
void main() {
  vec2 c = vec2(gl_VertexID & 1, gl_VertexID >> 1);
  vPx = mix(uRect.xy - uPad, uRect.xy + uRect.zw + uPad, c);
  vec2 q = vPx / uRes * 2. - 1.;
  gl_Position = vec4(q.x, -q.y, 0., 1.);
}`;

export const GLSL_COMMON = `#version 300 es
precision highp float;
float sdBox(vec2 p, vec2 b, float r) { vec2 q = abs(p) - b + r; return length(max(q, 0.)) + min(max(q.x, q.y), 0.) - r; }
vec2 sdNormal(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + r; vec2 s = vec2(p.x < 0. ? -1. : 1., p.y < 0. ? -1. : 1.);
  if (q.x > 0. && q.y > 0.) return s * normalize(q);
  float k = smoothstep(-1.5, 1.5, q.x - q.y); return normalize(s * vec2(k, 1. - k) + 1e-5);
}
vec3 saturate3(vec3 c, float s) { return max(mix(vec3(dot(c, vec3(.2126, .7152, .0722))), c, s), 0.); }
`;

/** Small WebGL2 helper: programs with cached uniforms, targets, a source texture and a blur chain. */
export class Gl {
  readonly gl: WebGL2RenderingContext;
  private programs = new Map<string, { p: WebGLProgram; u: Map<string, WebGLUniformLocation | null> }>();
  private current: { p: WebGLProgram; u: Map<string, WebGLUniformLocation | null> } | null = null;
  private source: WebGLTexture | null = null;
  private uploaded: { src: BackdropSource; version: number } | null = null;
  private targets = new Set<Target>();
  private half: Target | null = null;
  private quarter: [Target, Target] | null = null;
  readonly canvas: HTMLCanvasElement;

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    const gl = canvas.getContext('webgl2', { alpha: true, premultipliedAlpha: true, antialias: false, powerPreference: 'high-performance' });
    if (!gl) throw new Error('WebGL2 is not available on this machine.');
    if (!gl.getExtension('EXT_color_buffer_float')) throw new Error('This GPU cannot render to float textures.');
    this.gl = gl;
  }

  use(name: string, frag: string, vert = FULLSCREEN) {
    const { gl } = this;
    let entry = this.programs.get(name);
    if (!entry) {
      const p = gl.createProgram();
      for (const [type, src] of [[gl.VERTEX_SHADER, vert], [gl.FRAGMENT_SHADER, frag]] as const) {
        const s = gl.createShader(type)!;
        gl.shaderSource(s, src);
        gl.compileShader(s);
        if (!gl.getShaderParameter(s, gl.COMPILE_STATUS) && !gl.isContextLost()) throw new Error(`${name}: ${gl.getShaderInfoLog(s)}`);
        gl.attachShader(p, s);
        gl.deleteShader(s);
      }
      gl.linkProgram(p);
      if (!gl.getProgramParameter(p, gl.LINK_STATUS) && !gl.isContextLost()) throw new Error(`${name}: ${gl.getProgramInfoLog(p)}`);
      this.programs.set(name, (entry = { p, u: new Map() }));
    }
    this.current = entry;
    gl.useProgram(entry.p);
  }

  private loc(name: string) {
    const { p, u } = this.current!;
    if (!u.has(name)) u.set(name, this.gl.getUniformLocation(p, name));
    return u.get(name)!;
  }
  set(name: string, ...v: number[]) {
    const l = this.loc(name);
    const [x = 0, y = 0, z = 0, w = 0] = v;
    if (v.length === 1) this.gl.uniform1f(l, x);
    else if (v.length === 2) this.gl.uniform2f(l, x, y);
    else if (v.length === 3) this.gl.uniform3f(l, x, y, z);
    else this.gl.uniform4f(l, x, y, z, w);
  }
  setInt(name: string, v: number) {
    this.gl.uniform1i(this.loc(name), v);
  }
  setVec4s(name: string, data: Float32Array) {
    this.gl.uniform4fv(this.loc(name), data);
  }
  bind(unit: number, name: string, tex: WebGLTexture | null) {
    this.gl.activeTexture(this.gl.TEXTURE0 + unit);
    this.gl.bindTexture(this.gl.TEXTURE_2D, tex);
    this.setInt(name, unit);
  }

  target(w: number, h: number, format: 'rgba8' | 'rgba16f' = 'rgba8', filter: number = this.gl.LINEAR): Target {
    const { gl } = this;
    const t: Target = { tex: gl.createTexture(), fbo: gl.createFramebuffer(), w: Math.max(1, Math.round(w)), h: Math.max(1, Math.round(h)) };
    gl.bindTexture(gl.TEXTURE_2D, t.tex);
    gl.texStorage2D(gl.TEXTURE_2D, 1, format === 'rgba8' ? gl.RGBA8 : gl.RGBA16F, t.w, t.h);
    this.sampling(filter, filter);
    gl.bindFramebuffer(gl.FRAMEBUFFER, t.fbo);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, t.tex, 0);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    this.targets.add(t);
    return t;
  }
  free(t: Target | null | undefined) {
    if (!t) return;
    this.gl.deleteTexture(t.tex);
    this.gl.deleteFramebuffer(t.fbo);
    this.targets.delete(t);
  }
  private sampling(min: number, mag: number) {
    const { gl } = this;
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, min);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, mag);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  }

  to(t: Target | null) {
    const { gl } = this;
    gl.bindFramebuffer(gl.FRAMEBUFFER, t ? t.fbo : null);
    gl.viewport(0, 0, t ? t.w : this.canvas.width, t ? t.h : this.canvas.height);
  }
  fill() {
    this.gl.drawArrays(this.gl.TRIANGLES, 0, 3);
  }

  /** Uploads the backdrop only when it has new pixels. Video goes GPU to GPU in Chromium. */
  upload(src: BackdropSource): WebGLTexture {
    const { gl } = this;
    this.source ??= gl.createTexture();
    if (this.uploaded?.src !== src || this.uploaded.version !== src.version) {
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.source);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src.el);
      gl.generateMipmap(gl.TEXTURE_2D);
      this.sampling(gl.LINEAR_MIPMAP_LINEAR, gl.LINEAR);
      this.uploaded = { src, version: src.version };
    }
    return this.source;
  }

  resize(w: number, h: number) {
    this.canvas.width = w;
    this.canvas.height = h;
    for (const t of [this.half, ...(this.quarter ?? [])]) this.free(t);
    this.half = this.target(w / 2, h / 2);
    this.quarter = [this.target(w / 4, h / 4), this.target(w / 4, h / 4)];
  }

  /** Stage-aligned blurred copy at quarter size. Row 0 is the top of the stage. */
  blurred(source: WebGLTexture, uv: FrameInput['uv'], sigmaPx: number): Target {
    const [a, b] = this.quarter!;
    this.gl.disable(this.gl.BLEND);
    this.use('crop', `#version 300 es
precision highp float; in vec2 vUv; uniform sampler2D uTex; uniform vec4 uUv; out vec4 o;
void main() { o = vec4(texture(uTex, uUv.xy + vUv * uUv.zw).rgb, 1.); }`);
    this.bind(0, 'uTex', source);
    this.set('uUv', ...uv);
    this.to(this.half);
    this.fill();
    this.bind(0, 'uTex', this.half!.tex);
    this.set('uUv', 0, 0, 1, 1);
    this.to(a);
    this.fill();
    const sigma = sigmaPx / 4;
    if (sigma > 0.15) {
      this.use('gauss', `#version 300 es
precision highp float; in vec2 vUv; uniform sampler2D uTex; uniform vec2 uStep; uniform float uSigma; out vec4 o;
void main() {
  vec3 c = texture(uTex, vUv).rgb; float w = 1.; int n = int(ceil(uSigma * 2.6));
  for (int i = 1; i <= n; i += 2) { // two texels per tap through linear filtering
    float a = float(i), b = a + 1.; float wa = exp(-a * a / (2. * uSigma * uSigma)), wb = exp(-b * b / (2. * uSigma * uSigma));
    float s = wa + wb, d = (a * wa + b * wb) / s;
    c += (texture(uTex, vUv + uStep * d).rgb + texture(uTex, vUv - uStep * d).rgb) * s; w += 2. * s;
  }
  o = vec4(c / w, 1.);
}`);
      this.set('uSigma', sigma);
      for (const [from, dst, x, y] of [[a, b, 1 / a.w, 0], [b, a, 0, 1 / a.h]] as const) {
        this.bind(0, 'uTex', from.tex);
        this.set('uStep', x, y);
        this.to(dst);
        this.fill();
      }
    }
    return a;
  }

  dispose() {
    const { gl } = this;
    for (const t of [...this.targets]) this.free(t);
    for (const { p } of this.programs.values()) gl.deleteProgram(p);
    gl.deleteTexture(this.source);
    gl.getExtension('WEBGL_lose_context')?.loseContext();
  }
}
