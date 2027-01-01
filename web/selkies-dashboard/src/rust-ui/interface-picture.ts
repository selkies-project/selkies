/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * WebGL 2 instanced UI renderer and 2D software canvas fallback for the
 * pure-Rust `selkies-ui` WebAssembly overlay.
 *
 * `detectRealGpu` probes WebGL 2 with `failIfMajorPerformanceCaveat` and
 * inspects `WEBGL_debug_renderer_info` so software-emulated WebGL drivers
 * (`SwiftShader`, `llvmpipe`, `softpipe`, `Microsoft Basic Render`) drop down
 * to `CpuPicture` instead of paying GPU emulation overhead.
 *
 * `InterfacePicture` consumes the packed six-kind 80-byte `UiInstance` layout
 * defined by `crates/selkies-ui/src/batch.rs` (`5 x vec4`: `rect`, `uv`,
 * `color0`, `color1`, and `params = [p0, p1, p2, kind]`) through a single GLSL
 * ES 3.00 instanced program (`KIND_RECT = 0`, `KIND_GLOW = 1`,
 * `KIND_SHADOW = 2`, `KIND_DOT_GRID = 3`, `KIND_IMAGE = 4`, `KIND_GLYPH = 5`).
 * Incremental `SubRect` uploads populate the persistent `1024x1024` `R8` glyph
 * atlas via `texSubImage2D` with `UNPACK_ALIGNMENT = 1`. When a frame emits
 * zero instances and no clear color, no WebGL draw calls are submitted once
 * the transparent overlay is clean.
 * @module
 */

import { isLost2d } from '../../../selkies-web-core/lib/lost-canvas.ts';

/** Stride in bytes of one packed `UiInstance` (`5 x [f32; 4]`). */
export const UI_INSTANCE_BYTES = 80;

/** Stride in `i32` slots of the GPU draw-list header. */
const HEADER_I32_LEN = 9;
/** Stride in `i32` slots of one draw call record. */
const CALL_I32_LEN = 8;
/** Stride in `i32` slots of one texture upload record. */
const UPLOAD_I32_LEN = 8;

const SOFTWARE_RENDERER_RE = /swiftshader|llvmpipe|softpipe|microsoft basic render/i;

const VERTEX_SHADER_SRC = `#version 300 es
precision highp float;

uniform vec2 u_viewport;

layout(location = 0) in vec4 a_p0;
layout(location = 1) in vec4 a_p1;
layout(location = 2) in vec4 a_p2;
layout(location = 3) in vec4 a_p3;
layout(location = 4) in vec4 a_p4;

out vec2 v_local;
out vec2 v_pos;
out vec2 v_size;
out vec2 v_uv;
flat out vec4 v_uv_raw;
flat out vec4 v_color0;
flat out vec4 v_color1;
flat out vec4 v_params;

void main() {
  vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
  vec2 pos = a_p0.xy + corner * a_p0.zw;
  vec2 ndc = (pos / max(u_viewport, vec2(1.0))) * 2.0 - 1.0;
  gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
  v_local = corner;
  v_pos = pos;
  v_size = a_p0.zw;
  v_uv = mix(a_p1.xy, a_p1.zw, corner);
  v_uv_raw = a_p1;
  v_color0 = a_p2;
  v_color1 = a_p3;
  v_params = a_p4;
}
`;

const FRAGMENT_SHADER_SRC = `#version 300 es
precision highp float;

uniform sampler2D u_tex;

in vec2 v_local;
in vec2 v_pos;
in vec2 v_size;
in vec2 v_uv;
flat in vec4 v_uv_raw;
flat in vec4 v_color0;
flat in vec4 v_color1;
flat in vec4 v_params;

out vec4 frag_color;

float sdf_rounded_box(vec2 p, vec2 half_size, float radius) {
  float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
  vec2 q = abs(p) - half_size + vec2(r);
  return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

float sdf_chamfer_box(vec2 p, vec2 half_size, float chamfer) {
  float c = clamp(chamfer, 0.0, min(half_size.x, half_size.y));
  vec2 q = abs(p) - half_size;
  float box_d = max(q.x, q.y);
  float diag_d = (abs(p.x) + abs(p.y) - (half_size.x + half_size.y - c)) * 0.70710678;
  return max(box_d, diag_d);
}

vec4 eval_grad(float grad_mode, vec2 local, vec4 c0, vec4 c1) {
  if (grad_mode > 3.5) {
    return mix(c0, c1, smoothstep(0.0, 1.0, local.x));
  }
  if (grad_mode > 2.5) {
    return mix(c0, c1, smoothstep(0.0, 1.0, local.y));
  }
  if (grad_mode > 1.5) {
    return mix(c0, c1, local.x);
  }
  if (grad_mode > 0.5) {
    return mix(c0, c1, local.y);
  }
  return c0;
}

void main() {
  float kind = v_params.w;
  float pixel = fwidth(v_pos.x);

  // KIND_GLYPH = 5.0: single-channel Alpha8 glyph or mask quad tinted by color0.
  if (kind > 4.5) {
    float cov = texture(u_tex, v_uv).r;
    float alpha = v_color0.a * cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(v_color0.rgb * alpha, alpha);
    return;
  }

  // KIND_IMAGE = 4.0: rounded RGBA8 textured quad with tint (color0) and edge fade (color1).
  if (kind > 3.5) {
    float radius = v_params.x;
    vec2 half_size = v_size * 0.5;
    vec2 p = (v_local - 0.5) * v_size;
    float fill_cov = 1.0;
    if (radius > 0.5) {
      float d = sdf_rounded_box(p, half_size, radius);
      float aa = max(fwidth(d), 0.75 * pixel);
      fill_cov = clamp(0.5 - d / aa, 0.0, 1.0);
    }
    vec4 fade = v_color1;
    float fade_k = 1.0;
    if (fade.x > 0.001) fade_k *= smoothstep(0.0, fade.x, v_local.x);
    if (fade.y > 0.001) fade_k *= smoothstep(0.0, fade.y, v_local.y);
    if (fade.z > 0.001) fade_k *= smoothstep(0.0, fade.z, 1.0 - v_local.x);
    if (fade.w > 0.001) fade_k *= smoothstep(0.0, fade.w, 1.0 - v_local.y);
    vec4 sampled = texture(u_tex, v_uv) * v_color0;
    float alpha = sampled.a * fill_cov * fade_k;
    if (alpha <= 0.001) discard;
    frag_color = vec4(sampled.rgb * alpha, alpha);
    return;
  }

  // KIND_DOT_GRID = 3.0: procedural anti-aliased regular dot grid.
  if (kind > 2.5) {
    float spacing = max(v_params.x, 4.0);
    vec2 local_px = v_local * v_size;
    vec2 cell = mod(local_px + spacing * 0.5, spacing) - spacing * 0.5;
    float dist = length(cell) - 0.85;
    float aa = max(fwidth(dist), 0.75 * pixel);
    float cov = clamp(0.5 - dist / aa, 0.0, 1.0);
    float alpha = v_color0.a * cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(v_color0.rgb * alpha, alpha);
    return;
  }

  // KIND_SHADOW = 2.0: analytic rounded-box drop shadow or focus glow.
  if (kind > 1.5) {
    float radius = v_params.x;
    float spread = max(v_params.y, 1.0);
    vec2 inner_center = v_uv_raw.xy;
    vec2 inner_half = v_uv_raw.zw;
    float d = sdf_rounded_box(v_pos - inner_center, inner_half, radius);
    float pad = spread * 1.35;
    float t = clamp(d / pad, 0.0, 1.0);
    float norm_d = max(d, 0.0) / spread;
    float atten = exp(-2.8 * norm_d * norm_d) * smoothstep(1.0, 0.0, t);
    float alpha = v_color0.a * atten;
    if (alpha <= 0.001) discard;
    frag_color = vec4(v_color0.rgb * alpha, alpha);
    return;
  }

  // KIND_GLOW = 1.0: smooth radial ambient glow fading to zero before the quad edge.
  if (kind > 0.5) {
    vec2 norm_p = (v_local - 0.5) * 2.0;
    float dist = length(norm_p);
    if (dist >= 1.0) discard;
    float t = clamp(1.0 - dist, 0.0, 1.0);
    float s = t * t * (3.0 - 2.0 * t);
    float alpha = v_color0.a * s * s;
    if (alpha <= 0.001) discard;
    frag_color = vec4(v_color0.rgb * alpha, alpha);
    return;
  }

  // KIND_RECT = 0.0: rounded or chamfered SDF rectangle (solid/gradient fill or outline stroke).
  float radius = v_params.x;
  float stroke = v_params.y;
  float chamfer = v_params.z;
  vec2 half_size = v_size * 0.5;
  vec2 p = (v_local - 0.5) * v_size;
  float d = chamfer > 0.5
    ? sdf_chamfer_box(p, half_size, chamfer)
    : sdf_rounded_box(p, half_size, radius);
  float aa = max(fwidth(d), 0.75 * pixel);
  vec4 col = eval_grad(v_uv_raw.x, v_local, v_color0, v_color1);

  float cov = stroke > 0.0
    ? clamp(0.5 - max(d, -(d + stroke)) / aa, 0.0, 1.0)
    : clamp(0.5 - d / aa, 0.0, 1.0);
  float alpha = col.a * cov;
  if (alpha <= 0.001) discard;
  frag_color = vec4(col.rgb * alpha, alpha);
}
`;

const WEBGL2_OPTIONS: WebGLContextAttributes = {
  alpha: true,
  antialias: false,
  depth: false,
  stencil: false,
  premultipliedAlpha: true,
  preserveDrawingBuffer: false,
  failIfMajorPerformanceCaveat: true,
};

/**
 * Probes whether the browser exposes a hardware-backed WebGL 2 context.
 * Rejects software WebGL renderers so callers fall back to `CpuPicture`.
 * @returns True when a non-software WebGL 2 context can be created.
 */
export function detectRealGpu(): boolean {
  if (typeof document === 'undefined') return false;
  const probe = document.createElement('canvas');
  probe.width = 1;
  probe.height = 1;
  const gl = probe.getContext('webgl2', WEBGL2_OPTIONS);
  if (!gl) return false;
  try {
    const rendererRaw: unknown = gl.getParameter(gl.RENDERER);
    if (typeof rendererRaw === 'string' && SOFTWARE_RENDERER_RE.test(rendererRaw)) {
      return false;
    }
    const debugInfo = gl.getExtension('WEBGL_debug_renderer_info');
    if (debugInfo) {
      const unmasked: unknown = gl.getParameter(debugInfo.UNMASKED_RENDERER_WEBGL);
      if (typeof unmasked === 'string' && SOFTWARE_RENDERER_RE.test(unmasked)) {
        return false;
      }
    }
    return true;
  } finally {
    gl.getExtension('WEBGL_lose_context')?.loseContext();
  }
}

/**
 * Decodes a clear-color channel packed into an `i32` header slot.
 * Accepts both `[0, 255]` integer channels and IEEE 754 `f32` bit patterns;
 * negative values decode as `0`.
 */
function decodeClearChannel(raw: number, scratch: DataView): number {
  if (raw <= 0) return 0;
  if (raw <= 255) return raw / 255;
  scratch.setInt32(0, raw, true);
  const f = scratch.getFloat32(0, true);
  return Number.isFinite(f) ? Math.max(0, Math.min(1, f)) : 0;
}

/** Compiles one WebGL 2 shader stage and throws on compilation failure. */
function compileShader(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) throw new Error('Failed to allocate WebGL 2 shader');
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  const compiled: unknown = gl.getShaderParameter(shader, gl.COMPILE_STATUS);
  if (compiled !== true) {
    const log = gl.getShaderInfoLog(shader) ?? 'unknown error';
    gl.deleteShader(shader);
    throw new Error(`WebGL 2 shader compilation failed: ${log}`);
  }
  return shader;
}

/** Links the instanced UI vertex and fragment shaders into a WebGL 2 program. */
function linkProgram(gl: WebGL2RenderingContext): WebGLProgram {
  const vs = compileShader(gl, gl.VERTEX_SHADER, VERTEX_SHADER_SRC);
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SHADER_SRC);
  const program = gl.createProgram();
  if (!program) {
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    throw new Error('Failed to allocate WebGL 2 program');
  }
  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  gl.linkProgram(program);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  const linked: unknown = gl.getProgramParameter(program, gl.LINK_STATUS);
  if (linked !== true) {
    const log = gl.getProgramInfoLog(program) ?? 'unknown error';
    gl.deleteProgram(program);
    throw new Error(`WebGL 2 program link failed: ${log}`);
  }
  return program;
}

/** Most pixels the interface is drawn on without a graphics card: a 4K screen's. */
const MOST_CPU_PIXELS = 3840 * 2160;

/**
 * Gives `canvas` a pixel for each pixel of the screen it covers. A window of 1001 points at a scale of
 * 1.5 is 1501.5 pixels wide, and a canvas stretched over the half would blur every letter, so its box
 * is as wide as its pixels are.
 * @param canvas The interface's canvas.
 * @param size Width and height of the window in CSS pixels.
 * @param scale Screen pixels to a CSS pixel.
 * @param most Greatest width and height in pixels.
 * @returns Width and height in pixels.
 */
function fitCanvas(
  canvas: HTMLCanvasElement,
  size: readonly [number, number],
  scale: number,
  most: readonly [number, number],
): [number, number] {
  const fit = (points: number, limit: number): [pixels: number, points: number] => {
    const pixels = Math.max(1, Math.round(points * scale));
    return pixels > limit ? [limit, points] : [pixels, pixels / scale];
  };
  const [width, across] = fit(size[0], most[0]);
  const [height, down] = fit(size[1], most[1]);
  if (canvas.width !== width || canvas.height !== height) {
    canvas.width = width;
    canvas.height = height;
  }
  canvas.style.width = `${across}px`;
  canvas.style.height = `${down}px`;
  return [width, height];
}

/**
 * WebGL 2 instanced overlay renderer driven directly from WASM linear memory.
 */
export class InterfacePicture {
  private readonly canvas: HTMLCanvasElement;
  private readonly gl: WebGL2RenderingContext;
  private readonly textures = new Map<number, WebGLTexture>();
  private readonly textureSizes = new Map<number, { width: number; height: number }>();
  private readonly floatScratch = new DataView(new ArrayBuffer(4));

  private program: WebGLProgram | null = null;
  private vao: WebGLVertexArrayObject | null = null;
  private instanceVbo: WebGLBuffer | null = null;
  private viewportLoc: WebGLUniformLocation | null = null;
  private texLoc: WebGLUniformLocation | null = null;

  private logicalWidth = 1;
  private logicalHeight = 1;
  private scaleX = 1;
  private scaleY = 1;
  private maxFbWidth = 4096;
  private maxFbHeight = 4096;
  private maxTexSize = 4096;
  private contextLost = false;
  private hadContent = false;
  private vboCapacityBytes = 0;

  private readonly handleContextLost = (): void => {
    this.contextLost = true;
    this.program = null;
    this.vao = null;
    this.instanceVbo = null;
    this.viewportLoc = null;
    this.texLoc = null;
    this.textures.clear();
    this.textureSizes.clear();
    this.vboCapacityBytes = 0;
  };

  private readonly handleContextRestored = (): void => {
    try {
      this.initPipeline();
      this.contextLost = false;
    } catch (err) {
      console.warn('[selkies-ui] the graphics card came back without its shaders:', err);
    }
  };

  /**
   * Creates a WebGL 2 renderer bound to `canvas`.
   * @param canvas Overlay canvas element.
   * @throws When WebGL 2 context creation or shader compilation fails.
   */
  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    const gl = canvas.getContext('webgl2', WEBGL2_OPTIONS);
    if (!gl) throw new Error('WebGL 2 context unavailable');
    this.gl = gl;
    this.initPipeline();
    this.canvas.addEventListener('webglcontextlost', this.handleContextLost);
    this.canvas.addEventListener('webglcontextrestored', this.handleContextRestored);
  }

  /**
   * Updates the logical viewport size and physical backing store dimensions,
   * clamped to the GPU's `MAX_RENDERBUFFER_SIZE` and `MAX_VIEWPORT_DIMS`.
   * @param logicalWidth Viewport width in CSS pixels.
   * @param logicalHeight Viewport height in CSS pixels.
   * @param scale Device pixel ratio.
   */
  resize(logicalWidth: number, logicalHeight: number, scale: number): void {
    const [fbWidth, fbHeight] = fitCanvas(this.canvas, [logicalWidth, logicalHeight], scale, [this.maxFbWidth, this.maxFbHeight]);
    this.logicalWidth = fbWidth < this.maxFbWidth ? fbWidth / scale : logicalWidth;
    this.logicalHeight = fbHeight < this.maxFbHeight ? fbHeight / scale : logicalHeight;
    this.scaleX = fbWidth / this.logicalWidth;
    this.scaleY = fbHeight / this.logicalHeight;
  }

  /**
   * Uploads textures, releases stale textures, and renders one packed GPU
   * display list from WASM linear memory.
   * @param memoryBuffer Active `WebAssembly.Memory.buffer`.
   * @param headerPtr Byte offset of the `[i32; 9]` frame header, or `0` when idle.
   */
  render(memoryBuffer: ArrayBuffer, headerPtr: number): void {
    if (this.contextLost || !this.program || !this.vao || !this.instanceVbo) return;
    const gl = this.gl;

    const basePtr = headerPtr >>> 0;
    const memLen = memoryBuffer.byteLength;
    if (memLen === 0 || basePtr === 0 || basePtr + HEADER_I32_LEN * 4 > memLen) {
      this.clearIfDirty();
      return;
    }

    const header = new Int32Array(memoryBuffer, basePtr, HEADER_I32_LEN);
    const instancesPtr = header[0] >>> 0;
    const instanceCount = header[1];
    const clearR = header[2];
    const clearG = header[3];
    const clearB = header[4];
    const clearA = header[5];
    const callCount = header[6];
    const uploadCount = header[7];
    const releaseCount = header[8];

    const callsByteOffset = basePtr + HEADER_I32_LEN * 4;
    const uploadsByteOffset = callsByteOffset + callCount * CALL_I32_LEN * 4;
    const releasesByteOffset = uploadsByteOffset + uploadCount * UPLOAD_I32_LEN * 4;

    if (uploadCount > 0 && uploadsByteOffset + uploadCount * UPLOAD_I32_LEN * 4 <= memoryBuffer.byteLength) {
      const uploads = new Int32Array(memoryBuffer, uploadsByteOffset, uploadCount * UPLOAD_I32_LEN);
      this.applyUploads(memoryBuffer, uploads, uploadCount);
    }

    if (releaseCount > 0 && releasesByteOffset + releaseCount * 4 <= memoryBuffer.byteLength) {
      const releases = new Int32Array(memoryBuffer, releasesByteOffset, releaseCount);
      this.applyReleases(releases, releaseCount);
    }

    const hasClear = clearA > 0;
    if (instanceCount <= 0 || callCount <= 0) {
      if (hasClear) {
        gl.disable(gl.SCISSOR_TEST);
        gl.viewport(0, 0, this.canvas.width, this.canvas.height);
        const r = decodeClearChannel(clearR, this.floatScratch);
        const g = decodeClearChannel(clearG, this.floatScratch);
        const b = decodeClearChannel(clearB, this.floatScratch);
        const a = decodeClearChannel(clearA, this.floatScratch);
        gl.clearColor(r * a, g * a, b * a, a);
        gl.clear(gl.COLOR_BUFFER_BIT);
        this.hadContent = true;
      } else {
        this.clearIfDirty();
      }
      return;
    }

    const callsByteLen = callCount * CALL_I32_LEN * 4;
    const instanceBytes = instanceCount * UI_INSTANCE_BYTES;
    if (
      memoryBuffer.byteLength === 0 ||
      instancesPtr === 0 ||
      instanceBytes <= 0 ||
      instancesPtr + instanceBytes > memoryBuffer.byteLength ||
      callsByteLen <= 0 ||
      callsByteOffset + callsByteLen > memoryBuffer.byteLength
    ) {
      this.clearIfDirty();
      return;
    }

    const fbWidth = this.canvas.width;
    const fbHeight = this.canvas.height;
    gl.viewport(0, 0, fbWidth, fbHeight);
    gl.disable(gl.SCISSOR_TEST);
    if (hasClear) {
      const r = decodeClearChannel(clearR, this.floatScratch);
      const g = decodeClearChannel(clearG, this.floatScratch);
      const b = decodeClearChannel(clearB, this.floatScratch);
      const a = decodeClearChannel(clearA, this.floatScratch);
      gl.clearColor(r * a, g * a, b * a, a);
    } else {
      gl.clearColor(0, 0, 0, 0);
    }
    gl.clear(gl.COLOR_BUFFER_BIT);

    gl.useProgram(this.program);
    gl.uniform2f(this.viewportLoc, this.logicalWidth, this.logicalHeight);
    gl.uniform1i(this.texLoc, 0);

    gl.bindVertexArray(this.vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.instanceVbo);
    const instanceData = new Uint8Array(memoryBuffer, instancesPtr, instanceBytes);
    if (instanceBytes > this.vboCapacityBytes) {
      this.vboCapacityBytes = Math.max(instanceBytes, this.vboCapacityBytes * 2);
      gl.bufferData(gl.ARRAY_BUFFER, this.vboCapacityBytes, gl.DYNAMIC_DRAW);
    }
    if (instanceData.byteLength > 0 && instanceData.byteLength <= this.vboCapacityBytes) {
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, instanceData);
    }

    const calls = new Int32Array(memoryBuffer, callsByteOffset, callCount * CALL_I32_LEN);
    let boundBaseInstance = -1;
    let boundTexId = -1;
    let scissorEnabled = false;

    for (let i = 0; i < callCount; i++) {
      const base = i * CALL_I32_LEN;
      const firstInstance = calls[base];
      const count = calls[base + 1];
      const texId = calls[base + 2];
      const hasClip = calls[base + 3] !== 0;
      const clipX = calls[base + 4];
      const clipY = calls[base + 5];
      const clipW = calls[base + 6];
      const clipH = calls[base + 7];

      if (count <= 0 || firstInstance < 0 || firstInstance + count > instanceCount) continue;

      if (hasClip) {
        const sx = Math.max(0, Math.min(fbWidth, Math.floor(clipX * this.scaleX)));
        const sw = Math.max(0, Math.min(fbWidth - sx, Math.ceil((clipX + clipW) * this.scaleX) - sx));
        const topPhys = Math.floor(clipY * this.scaleY);
        const bottomPhys = Math.ceil((clipY + clipH) * this.scaleY);
        const sy = Math.max(0, Math.min(fbHeight, fbHeight - bottomPhys));
        const sh = Math.max(0, Math.min(fbHeight - sy, bottomPhys - topPhys));
        if (!scissorEnabled) {
          gl.enable(gl.SCISSOR_TEST);
          scissorEnabled = true;
        }
        gl.scissor(sx, sy, sw, sh);
      } else if (scissorEnabled) {
        gl.disable(gl.SCISSOR_TEST);
        scissorEnabled = false;
      }

      if (texId > 0 && texId !== boundTexId) {
        const tex = this.textures.get(texId) ?? null;
        gl.activeTexture(gl.TEXTURE0);
        gl.bindTexture(gl.TEXTURE_2D, tex);
        boundTexId = texId;
      }

      if (firstInstance !== boundBaseInstance) {
        const byteOffset = firstInstance * UI_INSTANCE_BYTES;
        gl.vertexAttribPointer(0, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, byteOffset);
        gl.vertexAttribPointer(1, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, byteOffset + 16);
        gl.vertexAttribPointer(2, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, byteOffset + 32);
        gl.vertexAttribPointer(3, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, byteOffset + 48);
        gl.vertexAttribPointer(4, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, byteOffset + 64);
        boundBaseInstance = firstInstance;
      }

      gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, count);
    }

    if (scissorEnabled) gl.disable(gl.SCISSOR_TEST);
    gl.bindVertexArray(null);
    this.hadContent = true;
  }

  /** Whether the context is away, or came back unfit to draw with; its textures are gone either way. */
  lost(): boolean {
    return this.contextLost || this.gl.isContextLost();
  }

  /** Releases WebGL resources and detaches context listeners. */
  dispose(): void {
    this.canvas.removeEventListener('webglcontextlost', this.handleContextLost);
    this.canvas.removeEventListener('webglcontextrestored', this.handleContextRestored);
    if (this.contextLost) return;
    const gl = this.gl;
    for (const tex of this.textures.values()) gl.deleteTexture(tex);
    this.textures.clear();
    this.textureSizes.clear();
    if (this.instanceVbo) gl.deleteBuffer(this.instanceVbo);
    if (this.vao) gl.deleteVertexArray(this.vao);
    if (this.program) gl.deleteProgram(this.program);
    this.instanceVbo = null;
    this.vao = null;
    this.program = null;
  }

  private initPipeline(): void {
    const gl = this.gl;
    const maxRbRaw: unknown = gl.getParameter(gl.MAX_RENDERBUFFER_SIZE);
    const maxRb = typeof maxRbRaw === 'number' && Number.isFinite(maxRbRaw) && maxRbRaw > 0 ? maxRbRaw : 4096;
    const maxTexRaw: unknown = gl.getParameter(gl.MAX_TEXTURE_SIZE);
    this.maxTexSize =
      typeof maxTexRaw === 'number' && Number.isFinite(maxTexRaw) && maxTexRaw > 0 ? maxTexRaw : 4096;
    const maxVpRaw: unknown = gl.getParameter(gl.MAX_VIEWPORT_DIMS);
    let maxVpW = maxRb;
    let maxVpH = maxRb;
    if ((maxVpRaw instanceof Int32Array || maxVpRaw instanceof Float32Array) && maxVpRaw.length >= 2) {
      if (Number.isFinite(maxVpRaw[0]) && maxVpRaw[0] > 0) maxVpW = maxVpRaw[0];
      if (Number.isFinite(maxVpRaw[1]) && maxVpRaw[1] > 0) maxVpH = maxVpRaw[1];
    }
    this.maxFbWidth = Math.max(1, Math.min(maxRb, maxVpW));
    this.maxFbHeight = Math.max(1, Math.min(maxRb, maxVpH));

    this.program = linkProgram(gl);
    this.viewportLoc = gl.getUniformLocation(this.program, 'u_viewport');
    this.texLoc = gl.getUniformLocation(this.program, 'u_tex');

    const vao = gl.createVertexArray();
    const vbo = gl.createBuffer();
    if (!vao || !vbo) throw new Error('Failed to allocate WebGL 2 VAO/VBO');
    this.vao = vao;
    this.instanceVbo = vbo;

    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
    for (let loc = 0; loc < 5; loc++) {
      gl.enableVertexAttribArray(loc);
      gl.vertexAttribPointer(loc, 4, gl.FLOAT, false, UI_INSTANCE_BYTES, loc * 16);
      gl.vertexAttribDivisor(loc, 1);
    }
    gl.bindVertexArray(null);

    gl.disable(gl.DEPTH_TEST);
    gl.disable(gl.CULL_FACE);
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
  }

  private clearIfDirty(): void {
    if (!this.hadContent) return;
    const gl = this.gl;
    gl.disable(gl.SCISSOR_TEST);
    gl.viewport(0, 0, this.canvas.width, this.canvas.height);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    this.hadContent = false;
  }

  private applyUploads(memoryBuffer: ArrayBuffer, uploads: Int32Array, count: number): void {
    const gl = this.gl;
    gl.activeTexture(gl.TEXTURE0);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);

    for (let i = 0; i < count; i++) {
      const base = i * UPLOAD_I32_LEN;
      const texId = uploads[base];
      const isFull = uploads[base + 1] !== 0;
      const x = uploads[base + 2];
      const y = uploads[base + 3];
      const w = uploads[base + 4];
      const h = uploads[base + 5];
      const bpp = uploads[base + 6];
      const pixelsPtr = uploads[base + 7] >>> 0;

      if (
        texId <= 0 ||
        w <= 0 ||
        h <= 0 ||
        x < 0 ||
        y < 0 ||
        w > this.maxTexSize ||
        h > this.maxTexSize ||
        (bpp !== 1 && bpp !== 4)
      ) {
        continue;
      }
      const byteLen = w * h * bpp;
      if (
        !Number.isSafeInteger(byteLen) ||
        byteLen <= 0 ||
        memoryBuffer.byteLength === 0 ||
        pixelsPtr === 0 ||
        pixelsPtr + byteLen > memoryBuffer.byteLength
      ) {
        continue;
      }

      let tex = this.textures.get(texId);
      const created = !tex;
      if (!tex) {
        if (!isFull) continue;
        const allocated = gl.createTexture();
        if (!allocated) continue;
        tex = allocated;
        this.textures.set(texId, tex);
      }

      if (!isFull) {
        const size = this.textureSizes.get(texId);
        if (!size || x + w > size.width || y + h > size.height) {
          continue;
        }
      }

      gl.bindTexture(gl.TEXTURE_2D, tex);
      const isAlpha = bpp === 1;
      if (created || isFull) {
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      }

      const pixels = new Uint8Array(memoryBuffer, pixelsPtr, byteLen);
      const internalFormat = isAlpha ? gl.R8 : gl.RGBA8;
      const format = isAlpha ? gl.RED : gl.RGBA;
      if (isFull) {
        gl.texImage2D(gl.TEXTURE_2D, 0, internalFormat, w, h, 0, format, gl.UNSIGNED_BYTE, pixels);
        this.textureSizes.set(texId, { width: w, height: h });
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, x, y, w, h, format, gl.UNSIGNED_BYTE, pixels);
      }
    }
  }

  private applyReleases(releases: Int32Array, count: number): void {
    const gl = this.gl;
    for (let i = 0; i < count; i++) {
      const texId = releases[i];
      const tex = this.textures.get(texId);
      if (tex) {
        gl.deleteTexture(tex);
        this.textures.delete(texId);
        this.textureSizes.delete(texId);
      }
    }
  }
}

/**
 * Software 2D `<canvas>` fallback that blits straight-RGBA8 buffers produced by
 * `selkies_ui_draw_cpu()`.
 */
export class CpuPicture {
  private readonly canvas: HTMLCanvasElement;
  private readonly ctx: CanvasRenderingContext2D;
  private imageData: ImageData | null = null;
  private hadContent = false;
  /** Width and height in pixels. */
  size: readonly [number, number] = [1, 1];

  /**
   * Creates a 2D canvas presenter bound to `canvas`.
   * @param canvas Overlay canvas element.
   * @throws When the 2D rendering context is unavailable.
   */
  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('2D canvas context unavailable');
    this.ctx = ctx;
  }

  /**
   * Updates the viewport size and the pixels it is drawn on.
   * @param logicalWidth Viewport width in CSS pixels.
   * @param logicalHeight Viewport height in CSS pixels.
   * @param scale Device pixel ratio.
   */
  resize(logicalWidth: number, logicalHeight: number, scale: number): void {
    const dense = Math.min(scale, Math.max(1, Math.sqrt(MOST_CPU_PIXELS / (logicalWidth * logicalHeight))));
    const limit = Number.MAX_SAFE_INTEGER;
    this.size = fitCanvas(this.canvas, [logicalWidth, logicalHeight], dense, [limit, limit]);
  }

  /**
   * Copies `rgbaBytes` (`width * height * 4`) from WASM linear memory onto the
   * 2D canvas. Clears the canvas once when handed an empty buffer after content.
   * @param rgbaBytes Packed straight-RGBA8 pixels, or an empty view when idle.
   * @param width Surface width in pixels.
   * @param height Surface height in pixels.
   */
  present(rgbaBytes: Uint8Array, width: number, height: number): void {
    const expected = width * height * 4;
    if (width <= 0 || height <= 0 || rgbaBytes.byteLength < expected || expected === 0) {
      if (this.hadContent) {
        this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height);
        this.hadContent = false;
      }
      return;
    }

    if (!this.imageData || this.imageData.width !== width || this.imageData.height !== height) {
      this.imageData = this.ctx.createImageData(width, height);
    }

    this.imageData.data.set(rgbaBytes.byteLength === expected ? rgbaBytes : rgbaBytes.subarray(0, expected));
    this.ctx.putImageData(this.imageData, 0, 0);
    this.hadContent = true;
  }

  /** Whether the context is away. */
  lost(): boolean {
    return isLost2d(this.ctx);
  }

  /** Releases cached pixel buffers. */
  dispose(): void {
    this.imageData = null;
  }
}
