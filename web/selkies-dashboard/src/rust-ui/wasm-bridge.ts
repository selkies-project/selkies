/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Strict TypeScript WebAssembly loader and typed C-ABI wrapper around
 * `selkies_ui_wasm.wasm`.
 *
 * Every exported function and linear memory buffer is checked at load time with
 * runtime guards (`instanceof WebAssembly.Memory`, `typeof === 'function'`, and
 * parameter arity) and verified against `EXPECTED_ABI_VERSION`. Outbound JSON
 * payloads are copied into WASM-allocated UTF-8 scratch buffers and freed
 * immediately after each call; inbound command batches are parsed and narrowed
 * through `narrow.ts` into typed `UiCommand` records.
 * @module
 */
import { getRoutePrefix } from '@/utils';
import { fields, isRecord, oneOf, parseJson, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import type { CpuPicture, InterfacePicture } from './interface-picture';

/** Expected `selkies_ui_abi_version()` constant matching `crates/selkies-ui`. */
export const EXPECTED_ABI_VERSION = 1;

/** Built-in pure-Rust UI shell identifiers. */
export type RustShellId = 'tactile' | 'aura' | 'vector01' | 'pulse';

/** All built-in Rust shell IDs in canonical display order. */
export const RUST_SHELL_IDS: readonly RustShellId[] = ['tactile', 'aura', 'vector01', 'pulse'] as const;

/** Active transport protocol shared with `selkies-ui`. */
export type WasmTransportKind = 'websockets' | 'webrtc';

/** Display presentation modes shared with `selkies-ui`. */
export type WasmDisplayMode = 'windowed' | 'fullscreen' | 'seamless';

/** Input ownership modes shared with `selkies-ui`. */
export type WasmInputOwnership = 'hub' | 'streaming' | 'gaming_lock' | 'osd_captured';

/** Toggleable stream kinds shared with `selkies-ui`. */
export type WasmStreamKind = 'video' | 'audio' | 'microphone' | 'gamepad' | 'clipboard';

/** Mouse button identifiers matching `crates/selkies-ui/src/input.rs`. */
export type WasmMouseButton = 'left' | 'right' | 'middle';

/** Console gamepad button identifiers matching `crates/selkies-ui/src/input.rs`. */
export type WasmPadButton =
  | 'up'
  | 'down'
  | 'left'
  | 'right'
  | 'south'
  | 'east'
  | 'west'
  | 'north'
  | 'l1'
  | 'r1'
  | 'l2'
  | 'r2'
  | 'start'
  | 'select'
  | 'guide';

/** Normalized keyboard key code matching `crates/selkies-ui/src/input.rs::KeyCode`. */
export type WasmKeyCode =
  | 'arrow_up'
  | 'arrow_down'
  | 'arrow_left'
  | 'arrow_right'
  | 'enter'
  | 'escape'
  | 'tab'
  | 'space'
  | 'backspace'
  | 'delete'
  | 'home'
  | 'end'
  | 'page_up'
  | 'page_down'
  | 'f1'
  | 'f2'
  | 'f3'
  | 'f4'
  | 'f5'
  | 'f6'
  | 'f7'
  | 'f8'
  | 'f9'
  | 'f10'
  | 'f11'
  | 'f12'
  | 'slash'
  | 'backquote'
  | { char: string };

/** Keyboard modifier flags matching `crates/selkies-ui/src/input.rs::Modifiers`. */
export interface WasmModifiers {
  ctrl: boolean;
  shift: boolean;
  alt: boolean;
  meta: boolean;
}

/** Platform-agnostic input event serialized to `selkies_ui_input`. */
export type WasmUiInput =
  | { kind: 'pointer_move'; x: number; y: number }
  | { kind: 'pointer_down'; x: number; y: number; button: WasmMouseButton }
  | { kind: 'pointer_up'; x: number; y: number; button: WasmMouseButton }
  | { kind: 'scroll'; x: number; y: number; dx: number; dy: number }
  | { kind: 'key_press'; key: WasmKeyCode; mods: WasmModifiers }
  | { kind: 'text_input'; text: string }
  | { kind: 'touch_tap'; x: number; y: number }
  | { kind: 'touch_swipe'; from: [number, number]; to: [number, number] }
  | { kind: 'pad_press'; button: WasmPadButton };

/** Startup configuration passed to `selkies_ui_init`. */
export interface WasmInitConfig {
  shell: RustShellId;
  allowed_shells: RustShellId[];
  locale: string;
  width: number;
  height: number;
  scale: number;
  touch: boolean;
  dark: boolean;
  presets_json: string | null;
  transport: WasmTransportKind;
  is_secondary_display: boolean;
}

/** Host-to-WASM event pushed via `selkies_ui_push_event`. */
export type WasmEvent =
  | { type: 'server_settings'; settings: Record<string, unknown> }
  | { type: 'role'; role: 'controller' | 'collaborator' | 'viewer' }
  | { type: 'viewer_grants'; input: boolean; pad: boolean }
  | { type: 'transport'; transport: WasmTransportKind }
  | {
      type: 'connection';
      status: 'disconnected' | 'connecting' | 'connected' | 'reconnecting' | 'failed';
    }
  | {
      type: 'stream_stats';
      fps: number;
      rtt_ms: number;
      jitter_ms: number;
      decode_ms: number;
      video_bitrate_kbps: number;
      audio_bitrate_kbps: number;
      packet_loss_pct: number;
      width: number;
      height: number;
      encode_ms?: number;
      capture_ms?: number;
      present_ms?: number;
      lost_frames?: number;
      frames_dropped?: number;
      freezes?: number;
      nacks?: number;
      gpu_pct?: number;
      cpu_pct?: number;
      mem_pct?: number;
    }
  | {
      type: 'pipeline_status';
      video?: boolean;
      audio?: boolean;
      microphone?: boolean;
      webcam?: boolean;
      gamepad?: boolean;
    }
  | { type: 'gaming_mode'; active: boolean }
  | {
      type: 'recording';
      active: boolean;
      available?: boolean;
      elapsed_secs?: number;
      file_name?: string;
    }
  | { type: 'presets'; json: string }
  | { type: 'toggle_dashboard' }
  | { type: 'toast'; level: 'info' | 'success' | 'warn' | 'error'; message: string }
  | { type: 'theme'; dark: boolean };

/** Typed command emitted from `selkies-ui` matching `crates/selkies-ui/src/contract.rs::UiCommand`. */
export type UiCommand =
  | { kind: 'switch_shell'; data: RustShellId }
  | { kind: 'set_display_mode'; data: WasmDisplayMode }
  | { kind: 'apply_preset'; data: string }
  | { kind: 'set_setting'; data: { key: string; value: unknown } }
  | { kind: 'toggle_stream'; data: { kind: WasmStreamKind; enabled: boolean } }
  | { kind: 'set_recording'; data: boolean }
  | { kind: 'set_input_ownership'; data: WasmInputOwnership }
  | { kind: 'wm_action'; data: Record<string, unknown> }
  | { kind: 'disconnect' };

type WasmFn0 = () => number;
type WasmFn0Void = () => void;
type WasmFn1 = (a: number) => number;
type WasmFn2 = (a: number, b: number) => number;
type WasmFn2Void = (a: number, b: number) => void;
type WasmFn5Void = (a: number, b: number, c: number, d: number, e: number) => void;
type AnyWasmFn = WasmFn0 | WasmFn0Void | WasmFn1 | WasmFn2 | WasmFn2Void | WasmFn5Void;

interface WasmUiExports {
  memory: WebAssembly.Memory;
  selkies_ui_abi_version: WasmFn0;
  selkies_ui_alloc: WasmFn1;
  selkies_ui_dealloc: WasmFn2Void;
  selkies_ui_init: WasmFn2;
  selkies_ui_resize: WasmFn5Void;
  selkies_ui_push_event: WasmFn2;
  selkies_ui_input: WasmFn2;
  selkies_ui_tick: WasmFn2;
  selkies_ui_changed: WasmFn0;
  selkies_ui_hit_test: WasmFn2;
  selkies_ui_input_captured: WasmFn0;
  selkies_ui_take_commands: WasmFn0;
  selkies_ui_draw_gpu: WasmFn0;
  selkies_ui_invalidate_gpu: WasmFn0Void;
  selkies_ui_draw_cpu: WasmFn0;
  selkies_ui_cpu_ptr: WasmFn0;
  selkies_ui_out_ptr: WasmFn0;
  selkies_ui_agent_dispatch: WasmFn2;
}

const DISPLAY_MODES: readonly WasmDisplayMode[] = ['windowed', 'fullscreen', 'seamless'] as const;
const INPUT_OWNERSHIPS: readonly WasmInputOwnership[] = ['hub', 'streaming', 'gaming_lock', 'osd_captured'] as const;
const STREAM_KINDS: readonly WasmStreamKind[] = ['video', 'audio', 'microphone', 'gamepad', 'clipboard'] as const;

/**
 * Runtime guard for a WebAssembly export function with an exact parameter count.
 * WebAssembly exported functions always report their signature arity in `.length`.
 */
function isWasmFn<T extends AnyWasmFn>(
  value: WebAssembly.ExportValue | undefined,
  arity: number,
): value is T {
  return typeof value === 'function' && value.length === arity;
}

/** Validates and extracts a required WebAssembly export function by name and arity. */
function requireExport<T extends AnyWasmFn>(
  exports: WebAssembly.Exports,
  name: string,
  arity: number,
): T {
  const value = exports[name];
  if (!isWasmFn<T>(value, arity)) {
    throw new Error(`Missing or mismatched WASM export '${name}' (expected arity ${arity})`);
  }
  return value;
}

/** Validates every C-ABI export required by `WasmUiBridge`. */
function validateExports(exports: WebAssembly.Exports): WasmUiExports {
  const memory = exports.memory;
  if (!(memory instanceof WebAssembly.Memory)) {
    throw new Error("Missing WASM 'memory' export");
  }
  return {
    memory,
    selkies_ui_abi_version: requireExport<WasmFn0>(exports, 'selkies_ui_abi_version', 0),
    selkies_ui_alloc: requireExport<WasmFn1>(exports, 'selkies_ui_alloc', 1),
    selkies_ui_dealloc: requireExport<WasmFn2Void>(exports, 'selkies_ui_dealloc', 2),
    selkies_ui_init: requireExport<WasmFn2>(exports, 'selkies_ui_init', 2),
    selkies_ui_resize: requireExport<WasmFn5Void>(exports, 'selkies_ui_resize', 5),
    selkies_ui_push_event: requireExport<WasmFn2>(exports, 'selkies_ui_push_event', 2),
    selkies_ui_input: requireExport<WasmFn2>(exports, 'selkies_ui_input', 2),
    selkies_ui_tick: requireExport<WasmFn2>(exports, 'selkies_ui_tick', 2),
    selkies_ui_changed: requireExport<WasmFn0>(exports, 'selkies_ui_changed', 0),
    selkies_ui_hit_test: requireExport<WasmFn2>(exports, 'selkies_ui_hit_test', 2),
    selkies_ui_input_captured: requireExport<WasmFn0>(exports, 'selkies_ui_input_captured', 0),
    selkies_ui_take_commands: requireExport<WasmFn0>(exports, 'selkies_ui_take_commands', 0),
    selkies_ui_draw_gpu: requireExport<WasmFn0>(exports, 'selkies_ui_draw_gpu', 0),
    selkies_ui_invalidate_gpu: requireExport<WasmFn0Void>(exports, 'selkies_ui_invalidate_gpu', 0),
    selkies_ui_draw_cpu: requireExport<WasmFn0>(exports, 'selkies_ui_draw_cpu', 0),
    selkies_ui_cpu_ptr: requireExport<WasmFn0>(exports, 'selkies_ui_cpu_ptr', 0),
    selkies_ui_out_ptr: requireExport<WasmFn0>(exports, 'selkies_ui_out_ptr', 0),
    selkies_ui_agent_dispatch: requireExport<WasmFn2>(exports, 'selkies_ui_agent_dispatch', 2),
  };
}

/** Narrows one parsed JSON value into a typed `UiCommand`, or null when malformed. */
function parseUiCommand(raw: unknown): UiCommand | null {
  if (!isRecord(raw)) return null;
  const kind = stringOr(raw.kind);
  switch (kind) {
    case 'switch_shell': {
      const shell = oneOf(raw.data, RUST_SHELL_IDS);
      return shell ? { kind: 'switch_shell', data: shell } : null;
    }
    case 'set_display_mode': {
      const mode = oneOf(raw.data, DISPLAY_MODES);
      return mode ? { kind: 'set_display_mode', data: mode } : null;
    }
    case 'apply_preset': {
      const id = stringOr(raw.data);
      return id ? { kind: 'apply_preset', data: id } : null;
    }
    case 'set_setting': {
      const data = fields(raw.data);
      const key = stringOr(data.key);
      return key ? { kind: 'set_setting', data: { key, value: data.value } } : null;
    }
    case 'toggle_stream': {
      const data = fields(raw.data);
      const streamKind = oneOf(data.kind, STREAM_KINDS);
      return streamKind && typeof data.enabled === 'boolean'
        ? { kind: 'toggle_stream', data: { kind: streamKind, enabled: data.enabled } }
        : null;
    }
    case 'set_recording':
      return typeof raw.data === 'boolean' ? { kind: 'set_recording', data: raw.data } : null;
    case 'set_input_ownership': {
      const ownership = oneOf(raw.data, INPUT_OWNERSHIPS);
      return ownership ? { kind: 'set_input_ownership', data: ownership } : null;
    }
    case 'wm_action':
      return isRecord(raw.data) ? { kind: 'wm_action', data: raw.data } : null;
    case 'disconnect':
      return { kind: 'disconnect' };
    default:
      return null;
  }
}

/**
 * Typed bridge managing one instantiated `selkies_ui_wasm.wasm` runtime.
 */
export class WasmUiBridge {
  private readonly api: WasmUiExports;
  private readonly encoder = new TextEncoder();
  private readonly decoder = new TextDecoder();
  private logicalWidth = 1;
  private logicalHeight = 1;

  private constructor(api: WasmUiExports) {
    this.api = api;
  }

  /**
   * Fetches and instantiates `selkies_ui_wasm.wasm` using streaming compilation
   * with an `arrayBuffer` fallback, then verifies its ABI version and exports.
   * @param url Optional override URL for the `.wasm` module.
   * @returns Ready `WasmUiBridge` instance.
   * @throws When the fetch fails, exports are invalid, or the ABI version mismatches.
   */
  static async load(url = `${getRoutePrefix()}/selkies_ui_wasm.wasm`): Promise<WasmUiBridge> {
    const response = await fetch(url, { credentials: 'same-origin' });
    if (!response.ok) {
      throw new Error(`Failed to fetch ${url}: HTTP ${response.status}`);
    }

    let instance: WebAssembly.Instance;
    const contentType = response.headers.get('content-type') ?? '';
    if (typeof WebAssembly.instantiateStreaming === 'function' && contentType.includes('application/wasm')) {
      try {
        const streamed = await WebAssembly.instantiateStreaming(response.clone(), {});
        instance = streamed.instance;
      } catch {
        const bytes = await response.arrayBuffer();
        const compiled = await WebAssembly.instantiate(bytes, {});
        instance = compiled.instance;
      }
    } else {
      const bytes = await response.arrayBuffer();
      const compiled = await WebAssembly.instantiate(bytes, {});
      instance = compiled.instance;
    }

    const api = validateExports(instance.exports);
    const version = api.selkies_ui_abi_version();
    if (version !== EXPECTED_ABI_VERSION) {
      throw new Error(`selkies-ui WASM ABI version mismatch: got ${version}, expected ${EXPECTED_ABI_VERSION}`);
    }
    return new WasmUiBridge(api);
  }

  /**
   * Initializes the Rust UI engine with startup layout, locale, and viewport config.
   * @param cfg Initial shell policy, locale, viewport metrics, and optional presets JSON.
   * @returns Non-zero on success, `0` on failure.
   */
  init(cfg: WasmInitConfig): number {
    this.logicalWidth = Math.max(1, Math.round(cfg.width));
    this.logicalHeight = Math.max(1, Math.round(cfg.height));
    return this.callWithUtf8(JSON.stringify(cfg), this.api.selkies_ui_init);
  }

  /**
   * Updates viewport size, scale factor, touch modality, and dark-mode preference.
   * @param w Logical viewport width in CSS pixels.
   * @param h Logical viewport height in CSS pixels.
   * @param scale Device pixel ratio.
   * @param touch Whether primary pointer input is coarse touch.
   * @param dark Whether dark appearance is active.
   */
  resize(w: number, h: number, scale: number, touch: boolean, dark: boolean): void {
    this.logicalWidth = Math.max(1, Math.round(w));
    this.logicalHeight = Math.max(1, Math.round(h));
    this.api.selkies_ui_resize(this.logicalWidth, this.logicalHeight, scale, touch ? 1 : 0, dark ? 1 : 0);
  }

  /**
   * Pushes one host state event into the Rust UI state store.
   * @param ev Tagged host event.
   * @returns Non-zero when accepted.
   */
  pushEvent(ev: WasmEvent): number {
    return this.callWithUtf8(JSON.stringify(ev), this.api.selkies_ui_push_event);
  }

  /**
   * Delivers one normalized UI input event into the Rust UI runtime.
   * @param input Serde-tagged `UiInput` payload.
   * @returns Non-zero when handled.
   */
  sendInput(input: WasmUiInput): number {
    return this.callWithUtf8(JSON.stringify(input), this.api.selkies_ui_input);
  }

  /**
   * Advances UI animations and toast timers by `dtMs`.
   * @param dtMs Elapsed milliseconds since the previous tick.
   * @param isGpu Whether the active renderer is GPU-accelerated.
   * @returns Milliseconds until the next required wakeup, or `-1` when completely idle.
   */
  tick(dtMs: number, isGpu: boolean): number {
    return this.api.selkies_ui_tick(Math.max(0, Math.round(dtMs)), isGpu ? 1 : 0);
  }

  /**
   * Reports whether the UI has pending visual changes to paint.
   * @returns True when a redraw is needed.
   */
  changed(): boolean {
    return this.api.selkies_ui_changed() !== 0;
  }

  /**
   * Synchronously tests whether logical viewport coordinates `(x, y)` strike an
   * interactive or opaque UI region.
   * @param x Horizontal coordinate in CSS pixels.
   * @param y Vertical coordinate in CSS pixels.
   * @returns True when the UI claims the point.
   */
  hitTest(x: number, y: number): boolean {
    return this.api.selkies_ui_hit_test(x, y) !== 0;
  }

  /**
   * Synchronously reports whether the UI currently captures keyboard and pointer
   * input (for example while a dashboard panel or modal is open).
   * @returns True when input is captured by the overlay.
   */
  inputCaptured(): boolean {
    return this.api.selkies_ui_input_captured() !== 0;
  }

  /**
   * Drains and parses all pending `UiCommand` records emitted by the UI.
   * @returns Ordered array of validated commands.
   */
  takeCommands(): UiCommand[] {
    const len = this.api.selkies_ui_take_commands();
    if (len <= 0) return [];
    const text = this.readOutUtf8(len);
    const parsed = parseJson(text);
    if (!Array.isArray(parsed)) return [];
    const out: UiCommand[] = [];
    for (const item of parsed) {
      const cmd = parseUiCommand(item);
      if (cmd) out.push(cmd);
    }
    return out;
  }

  /**
   * Produces one GPU display list in WASM linear memory and submits it to `picture`.
   * @param picture Active WebGL 2 overlay renderer.
   */
  drawGpu(picture: InterfacePicture): void {
    const headerPtr = this.api.selkies_ui_draw_gpu();
    picture.render(this.api.memory.buffer, headerPtr);
  }

  /**
   * Invalidates GPU-side glyph atlas uploads after WebGL context restoration so
   * the next `drawGpu` call re-uploads the full `Alpha8` glyph texture.
   */
  invalidateGpu(): void {
    this.api.selkies_ui_invalidate_gpu();
  }

  /**
   * Rasterizes one CPU RGBA8 surface in WASM linear memory and presents it via `picture`.
   * @param picture Active 2D canvas fallback renderer.
   */
  drawCpu(picture: CpuPicture): void {
    const len = this.api.selkies_ui_draw_cpu();
    if (len <= 0) {
      picture.present(new Uint8Array(0), 0, 0);
      return;
    }
    const ptr = this.api.selkies_ui_cpu_ptr() >>> 0;
    const buffer = this.api.memory.buffer;
    if (ptr === 0 || ptr + len > buffer.byteLength) {
      picture.present(new Uint8Array(0), 0, 0);
      return;
    }
    picture.present(new Uint8Array(buffer, ptr, len), this.logicalWidth, this.logicalHeight);
  }

  /**
   * Executes one NDJSON `--agent` inspection or automation command and returns
   * the JSON reply string.
   * @param cmdJson Serialized `AgentCommand` JSON string.
   * @returns Serialized `AgentReply` JSON string.
   */
  agentDispatch(cmdJson: string): string {
    const len = this.callWithUtf8(cmdJson, this.api.selkies_ui_agent_dispatch);
    if (len <= 0) return '';
    return this.readOutUtf8(len);
  }

  private callWithUtf8(text: string, fn: WasmFn2): number {
    const bytes = this.encoder.encode(text);
    const len = bytes.byteLength;
    const ptr = this.api.selkies_ui_alloc(len) >>> 0;
    if (ptr === 0 && len > 0) {
      throw new Error(`WASM allocation failed for ${len} bytes`);
    }
    try {
      if (len > 0) {
        new Uint8Array(this.api.memory.buffer, ptr, len).set(bytes);
      }
      return fn(ptr, len);
    } finally {
      if (ptr !== 0) {
        this.api.selkies_ui_dealloc(ptr, len);
      }
    }
  }

  private readOutUtf8(len: number): string {
    const ptr = this.api.selkies_ui_out_ptr() >>> 0;
    const buffer = this.api.memory.buffer;
    if (ptr === 0 || ptr + len > buffer.byteLength) return '';
    return this.decoder.decode(new Uint8Array(buffer, ptr, len));
  }
}
