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
 * `InterfacePicture` consumes the packed 80-byte `UiInstance` layout defined
 * by `crates/selkies-ui/src/batch.rs` (`5 x vec4`: `rect`, `uv`, `color_a`,
 * `color_b`, and `params = [kind, radius, border_width, extra]`) through a
 * single GLSL ES 3.00 instanced program. When a frame emits zero instances and
 * no clear color, no WebGL draw calls are submitted once the transparent
 * overlay is clean.
 * @module
 */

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
out vec2 v_size;
out vec2 v_uv;
flat out vec4 v_color_a;
flat out vec4 v_color_b;
flat out vec4 v_params;

void main() {
  vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
  vec2 pos = a_p0.xy + corner * a_p0.zw;
  vec2 ndc = (pos / max(u_viewport, vec2(1.0))) * 2.0 - 1.0;
  gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
  v_local = corner;
  v_size = a_p0.zw;
  v_uv = mix(a_p1.xy, a_p1.zw, corner);
  v_color_a = a_p2;
  v_color_b = a_p3;
  v_params = a_p4;
}
`;

const FRAGMENT_SHADER_SRC = `#version 300 es
precision highp float;

uniform sampler2D u_tex;

in vec2 v_local;
in vec2 v_size;
in vec2 v_uv;
flat in vec4 v_color_a;
flat in vec4 v_color_b;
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
  float diag_d = (q.x + q.y + c) * 0.70710678;
  return max(box_d, diag_d);
}

void main() {
  float kind = v_params.x;
  float radius = v_params.y;
  float border_width = v_params.z;
  float extra = v_params.w;

  // Alpha8 glyph quad tinted by color_a (KIND_GLYPH = 6.0).
  if (kind > 5.5) {
    float cov = texture(u_tex, v_uv).r;
    float alpha = v_color_a.a * cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(v_color_a.rgb * alpha, alpha);
    return;
  }

  vec2 half_size = v_size * 0.5;
  vec2 p = (v_local - 0.5) * v_size;
  float d = extra > 0.5
    ? sdf_chamfer_box(p, half_size, radius)
    : sdf_rounded_box(p, half_size, radius);
  float aa = max(fwidth(d), 0.75);
  float fill_cov = clamp(0.5 - d / aa, 0.0, 1.0);
  if (fill_cov <= 0.001) discard;

  // RGBA8 textured quad multiplied by tint color_a (KIND_IMAGE = 5.0).
  if (kind > 4.5) {
    vec4 sampled = texture(u_tex, v_uv) * v_color_a;
    float alpha = sampled.a * fill_cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(sampled.rgb * alpha, alpha);
    return;
  }

  // Rounded or chamfered SDF rectangle (KIND_RECT_SOLID..KIND_RECT_SMOOTH_H = 0.0..4.0).
  vec4 fill = v_color_a;
  if (border_width <= 0.0) {
    if (kind > 3.5) {
      fill = mix(v_color_a, v_color_b, smoothstep(0.0, 1.0, v_local.x));
    } else if (kind > 2.5) {
      fill = mix(v_color_a, v_color_b, smoothstep(0.0, 1.0, v_local.y));
    } else if (kind > 1.5) {
      fill = mix(v_color_a, v_color_b, v_local.x);
    } else if (kind > 0.5) {
      fill = mix(v_color_a, v_color_b, v_local.y);
    }
    float alpha = fill.a * fill_cov;
    if (alpha <= 0.001) discard;
    frag_color = vec4(fill.rgb * alpha, alpha);
    return;
  }

  float ring_d = max(d, -(d + border_width));
  float ring_cov = clamp(0.5 - ring_d / aa, 0.0, 1.0);
  float sa = v_color_b.a * ring_cov;
  float da = fill.a * fill_cov;
  float out_a = sa + da * (1.0 - sa);
  if (out_a <= 0.001) discard;
  vec3 out_premul = v_color_b.rgb * sa + fill.rgb * da * (1.0 - sa);
  frag_color = vec4(out_premul, out_a);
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

/**
 * WebGL 2 instanced overlay renderer driven directly from WASM linear memory.
 */
export class InterfacePicture {
  private readonly canvas: HTMLCanvasElement;
  private readonly gl: WebGL2RenderingContext;
  private readonly onContextRestored: () => void;
  private readonly textures = new Map<number, WebGLTexture>();
  private readonly floatScratch = new DataView(new ArrayBuffer(4));

  private program: WebGLProgram | null = null;
  private vao: WebGLVertexArrayObject | null = null;
  private instanceVbo: WebGLBuffer | null = null;
  private viewportLoc: WebGLUniformLocation | null = null;
  private texLoc: WebGLUniformLocation | null = null;

  private logicalWidth = 1;
  private logicalHeight = 1;
  private scale = 1;
  private contextLost = false;
  private hadContent = false;
  private vboCapacityBytes = 0;

  private readonly handleContextLost = (event: Event): void => {
    event.preventDefault();
    this.contextLost = true;
    this.program = null;
    this.vao = null;
    this.instanceVbo = null;
    this.viewportLoc = null;
    this.texLoc = null;
    this.textures.clear();
    this.vboCapacityBytes = 0;
  };

  private readonly handleContextRestored = (): void => {
    this.contextLost = false;
    this.initPipeline();
    this.onContextRestored();
  };

  /**
   * Creates a WebGL 2 renderer bound to `canvas`.
   * @param canvas Overlay canvas element.
   * @param onContextRestored Callback fired after GPU context restoration so textures can re-upload.
   * @throws When WebGL 2 context creation or shader compilation fails.
   */
  constructor(canvas: HTMLCanvasElement, onContextRestored: () => void) {
    this.canvas = canvas;
    this.onContextRestored = onContextRestored;
    const gl = canvas.getContext('webgl2', WEBGL2_OPTIONS);
    if (!gl) throw new Error('WebGL 2 context unavailable');
    this.gl = gl;
    this.initPipeline();
    this.canvas.addEventListener('webglcontextlost', this.handleContextLost);
    this.canvas.addEventListener('webglcontextrestored', this.handleContextRestored);
  }

  /**
   * Updates the logical viewport size and physical backing store dimensions.
   * @param logicalWidth Viewport width in CSS pixels.
   * @param logicalHeight Viewport height in CSS pixels.
   * @param scale Device pixel ratio.
   */
  resize(logicalWidth: number, logicalHeight: number, scale: number): void {
    this.logicalWidth = Math.max(1, Math.round(logicalWidth));
    this.logicalHeight = Math.max(1, Math.round(logicalHeight));
    this.scale = Math.max(1, scale);
    const fbWidth = Math.max(1, Math.round(this.logicalWidth * this.scale));
    const fbHeight = Math.max(1, Math.round(this.logicalHeight * this.scale));
    if (this.canvas.width !== fbWidth || this.canvas.height !== fbHeight) {
      this.canvas.width = fbWidth;
      this.canvas.height = fbHeight;
    }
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
    if (basePtr === 0 || basePtr + HEADER_I32_LEN * 4 > memoryBuffer.byteLength) {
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

    const instanceBytes = instanceCount * UI_INSTANCE_BYTES;
    if (instancesPtr === 0 || instancesPtr + instanceBytes > memoryBuffer.byteLength) {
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
    gl.bufferSubData(gl.ARRAY_BUFFER, 0, instanceData);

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
        const sx = Math.max(0, Math.floor(clipX * this.scale));
        const sw = Math.max(0, Math.ceil((clipX + clipW) * this.scale) - sx);
        const topPhys = Math.floor(clipY * this.scale);
        const bottomPhys = Math.ceil((clipY + clipH) * this.scale);
        const sh = Math.max(0, bottomPhys - topPhys);
        const sy = Math.max(0, fbHeight - bottomPhys);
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

  /** Releases WebGL resources and detaches context listeners. */
  dispose(): void {
    this.canvas.removeEventListener('webglcontextlost', this.handleContextLost);
    this.canvas.removeEventListener('webglcontextrestored', this.handleContextRestored);
    if (this.contextLost) return;
    const gl = this.gl;
    for (const tex of this.textures.values()) gl.deleteTexture(tex);
    this.textures.clear();
    if (this.instanceVbo) gl.deleteBuffer(this.instanceVbo);
    if (this.vao) gl.deleteVertexArray(this.vao);
    if (this.program) gl.deleteProgram(this.program);
    this.instanceVbo = null;
    this.vao = null;
    this.program = null;
  }

  private initPipeline(): void {
    const gl = this.gl;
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

      if (texId <= 0 || w <= 0 || h <= 0 || (bpp !== 1 && bpp !== 4)) continue;
      const byteLen = w * h * bpp;
      if (pixelsPtr === 0 || pixelsPtr + byteLen > memoryBuffer.byteLength) continue;

      let tex = this.textures.get(texId);
      const created = !tex;
      if (!tex) {
        const allocated = gl.createTexture();
        if (!allocated) continue;
        tex = allocated;
        this.textures.set(texId, tex);
      }

      gl.bindTexture(gl.TEXTURE_2D, tex);
      const isAlpha = bpp === 1;
      if (created || isFull) {
        const filter = isAlpha ? gl.NEAREST : gl.LINEAR;
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      }

      const pixels = new Uint8Array(memoryBuffer, pixelsPtr, byteLen);
      const internalFormat = isAlpha ? gl.R8 : gl.RGBA8;
      const format = isAlpha ? gl.RED : gl.RGBA;
      if (isFull || created) {
        gl.texImage2D(gl.TEXTURE_2D, 0, internalFormat, w, h, 0, format, gl.UNSIGNED_BYTE, pixels);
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
   * Updates the 2D backing store size in logical pixels to match `CpuSurface`.
   * @param logicalWidth Viewport width in CSS pixels.
   * @param logicalHeight Viewport height in CSS pixels.
   */
  resize(logicalWidth: number, logicalHeight: number): void {
    const w = Math.max(1, Math.round(logicalWidth));
    const h = Math.max(1, Math.round(logicalHeight));
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
      this.imageData = null;
    }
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

    if (this.canvas.width !== width || this.canvas.height !== height) {
      this.canvas.width = width;
      this.canvas.height = height;
      this.imageData = null;
    }

    if (!this.imageData || this.imageData.width !== width || this.imageData.height !== height) {
      this.imageData = this.ctx.createImageData(width, height);
    }

    this.imageData.data.set(rgbaBytes.byteLength === expected ? rgbaBytes : rgbaBytes.subarray(0, expected));
    this.ctx.putImageData(this.imageData, 0, 0);
    this.hadContent = true;
  }

  /** Releases cached pixel buffers. */
  dispose(): void {
    this.imageData = null;
  }
}
