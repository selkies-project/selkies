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
import { hasFields, isRecord, parseJson, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import type { CpuPicture, InterfacePicture } from './interface-picture';
import type { PageType } from './type';

/** Expected `selkies_ui_abi_version()` constant matching `crates/selkies-ui`. */
export const EXPECTED_ABI_VERSION = 1;

/** Pointer hits transparent desktop space and passes through to the remote stream. */
export const HIT_PASS_THROUGH = 0;
/** Pointer hits an interactive control, panel, overlay, or active drag handle. */
export const HIT_UI_CONTROL = 1;
/** Pointer hits the dismissible backdrop outside an open overlay, modal, or dropdown. */
export const HIT_BACKDROP_DISMISS = 2;

/** Three-state hit-test result matching `crates/selkies-ui/src/runtime.rs::HitResult`. */
export type HitResult = 0 | 1 | 2;

/** Default arrow cursor hint. */
export const CURSOR_DEFAULT = 0;
/** Hand pointer cursor hint over interactive controls. */
export const CURSOR_POINTER = 1;
/** Open-hand grab cursor hint over draggable handles. */
export const CURSOR_GRAB = 2;
/** Closed-hand grabbing cursor hint during active handle drags. */
export const CURSOR_GRABBING = 3;
/** Horizontal resize cursor hint over or while dragging range sliders. */
export const CURSOR_EW_RESIZE = 4;
/** Vertical resize cursor hint over or while dragging interactive scrollbars. */
export const CURSOR_NS_RESIZE = 5;
/** Over a field. */
export const CURSOR_TEXT = 6;

/** Cursor icon hint matching `crates/selkies-ui/src/runtime.rs::CursorKind`. */
export type CursorKind = 0 | 1 | 2 | 3 | 4 | 5 | 6;

/** Built-in pure-Rust UI shell identifiers. */
export type RustShellId = 'pulse' | 'tactile' | 'vector01' | 'aura' | 'classic';

/** All built-in Rust shell IDs in canonical display order. */
export const RUST_SHELL_IDS: readonly RustShellId[] = ['pulse', 'tactile', 'vector01', 'aura', 'classic'] as const;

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
  | { kind: 'scroll_end'; x: number; y: number }
  | { kind: 'touch_down'; x: number; y: number }
  | { kind: 'key_press'; key: WasmKeyCode; mods: WasmModifiers }
  | { kind: 'text_input'; text: string }
  | { kind: 'edit_field'; id: string; text: string; caret: number; anchor: number }
  | { kind: 'use'; id: string }
  | { kind: 'slide_to'; id: string; at: number }
  | { kind: 'focus_on'; id: string }
  | { kind: 'touch_tap'; x: number; y: number }
  | { kind: 'touch_swipe'; from: [number, number]; to: [number, number] }
  | { kind: 'pad_press'; button: WasmPadButton };

/** Startup configuration passed to `selkies_ui_init`. */
export interface WasmInitConfig {
  shell: RustShellId;
  allowed_shells: RustShellId[];
  locale: string;
  /** The language's strings, a flat JSON table (`dictionary.ts`). */
  strings: string;
  width: number;
  height: number;
  scale: number;
  insets?: [number, number, number, number];
  touch: boolean;
  dark: boolean;
  presets_json: string | null;
  transport: WasmTransportKind;
  is_secondary_display: boolean;
  /** Whether a swipe from the screen's edge is the system's. */
  edge_swipe: boolean;
  pelorus?: boolean;
}

/** Remote MPRIS media player payload serialized into `WasmEvent::media_player`. */
export interface WasmMediaPlayerInfo {
  id: string;
  picked: boolean;
  state: string;
  title: string;
  artist: string;
  album: string;
  can_next: boolean;
  can_previous: boolean;
  can_seek: boolean;
  shuffle: boolean | null;
  repeat: string | null;
  volume: number | null;
  length_secs: number;
  position_secs: number;
}

/** Full live gamepad snapshot payload serialized into `WasmEvent::gamepads_snapshot`. */
export interface WasmGamepadSnapshot {
  index: number;
  name: string;
  buttons: number[];
  axes: number[];
}

/** Remote file entry serialized into `WasmEvent::files_list`. */
export interface WasmFileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number | null;
  mtime: string;
}

/** Remote application entry serialized into `WasmEvent::apps_list`. */
export interface WasmAppEntry {
  name: string;
  full_name: string;
  description: string;
  category: string;
  icon?: string;
  installed: boolean;
  running_job: string | null;
}

/** Background application job serialized into `WasmEvent::apps_list`. */
export interface WasmAppJobInfo {
  id: number;
  app: string;
  op: string;
  state: string;
  phase: string | null;
  progress: number | null;
  code: number | null;
  lines: string[];
  current: string;
}

/** Host audio device entry serialized into `WasmEvent::audio_devices`. */
export interface WasmAudioDeviceEntry {
  id: string;
  label: string;
}

/** The field that is written in (`FieldView` in `crates/selkies-ui/src/field.rs`). */
export interface WasmField {
  id: string;
  name: string;
  text: string;
  /** Where its text is on the canvas, in CSS pixels. */
  rect: [number, number, number, number];
  /** The size of its text in CSS pixels, and its color. */
  size: number;
  ink: string;
  secret: boolean;
  /** Whether it can be read and copied from, but not changed. */
  fixed: boolean;
  /** How many lines it shows; one of several takes line breaks. */
  lines: number;
  right_to_left: boolean;
  touch: boolean;
}

/** Whether what the module wrote is a field. */
function isField(value: unknown): value is WasmField {
  return hasFields(value, {
    id: 'string', name: 'string', text: 'string', size: 'number', ink: 'string', secret: 'boolean', fixed: 'boolean',
    lines: 'number', right_to_left: 'boolean', touch: 'boolean',
  }) && 'rect' in value && Array.isArray(value.rect) && value.rect.length === 4;
}

/** A notice of the page's own (`PageNotice` in `crates/selkies-ui/src/state.rs`). */
export interface WasmPageNotice {
  id: string;
  level: 'info' | 'success' | 'warn' | 'error';
  message: string;
  /** What somebody else wrote, shown apart from it, or empty. */
  quote: string;
  /** What is said under that, or empty. */
  note: string;
  /** What its button is called, or empty where it has none. */
  action: string;
  /** What its other button is called, or empty where it has none. */
  other: string;
  /** Whether the user can take it away. */
  closable: boolean;
}

/** Something the page itself can do (`PageTool` in `crates/selkies-ui/src/state.rs`). */
export interface WasmPageTool {
  /** The card it belongs to. */
  card: 'streams' | 'displays' | 'clipboard' | 'printing' | 'keys' | 'pelorus' | 'about';
  id: string;
  name: string;
  /** Whether it is on, or null where it only does something. */
  on: boolean | null;
  /** Whether it is a chord of the user's own, which can be taken away. */
  own?: boolean;
}

/** One node of the interface in words (`Said` in `crates/selkies-ui/src/access.rs`). */
export interface WasmSaid {
  id: string;
  role: string;
  name: string;
  /** What it stands at, where that is not a matter of on and off. */
  value: string;
  hint: string;
  /** Where it is on the canvas, in CSS pixels. */
  rect: [number, number, number, number];
  /** How deep it is: it is in the last one before it that is less deep. */
  depth: number;
  on: boolean | null;
  at: number | null;
  disabled: boolean;
  usable: boolean;
}

/** The interface in words. */
export interface WasmWords {
  focus: string | null;
  said: WasmSaid[];
}

/** Whether what the module wrote is the interface in words. */
function isWords(value: unknown): value is WasmWords {
  return typeof value === 'object' && value !== null && 'focus' in value && 'said' in value && Array.isArray(value.said)
    && value.said.every((node) => hasFields(node, {
      id: 'string', role: 'string', name: 'string', value: 'string', hint: 'string', depth: 'number', disabled: 'boolean',
      usable: 'boolean',
    }));
}

/** What this device can do (`Device` in `crates/selkies-ui/src/state.rs`). */
export interface WasmDevice {
  browser: boolean;
  macos: boolean;
  /** Whether its keyboard is one of Apple's, as an iPad's is too. */
  apple: boolean;
  /** Whether it is a phone or a tablet. */
  mobile: boolean;
  density: number;
  refresh: number | null;
  modes: string[];
  barred: Record<string, string>;
  full_color: boolean;
  ten_bit: boolean;
  webcam: boolean;
  speakers: boolean;
  touch: boolean;
  /** The page's address as it is handed to others. */
  address: string;
  /** Whether the page is sent Opus though PCM is picked, for one of the session's pages plays no other. */
  opus_for_pcm: boolean;
  /** The encoders this browser does not play. */
  unplayable: string[];
  /** Why the page does without the WebTransport its server is in, or empty where it does not. */
  transport_note: string;
}

/** A figure, a row, or a meter as the page words it. */
export interface WasmTold {
  key: string;
  name: string;
  value: string;
  detail: string;
  good: boolean | null;
  /** How much of a meter is full, from 0 to 1. */
  share: number | null;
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
      /** The server's rate, or null where it says none. */
      encoded_fps: number | null;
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
  | { type: 'device'; device: WasmDevice }
  | { type: 'picks'; values: Record<string, unknown> }
  | { type: 'told'; rows: WasmTold[]; tiles: WasmTold[]; meters: WasmTold[] }
  | { type: 'media_players'; players: WasmAudioDeviceEntry[] }
  | { type: 'place_screen'; open: boolean }
  | { type: 'touch_gamepad'; open: boolean }
  | { type: 'page_tools'; tools: WasmPageTool[] }
  | { type: 'page_notices'; notices: WasmPageNotice[] }
  | { type: 'poor_connection'; poor: boolean }
  | { type: 'files_refused'; refused: boolean }
  | { type: 'diagnostics'; text: string }
  | { type: 'screens'; open: number; most: number }
  | { type: 'ease'; reduced_motion: boolean; text_scale: number; more_contrast: boolean; less_glass: boolean }
  | {
      type: 'recording';
      active: boolean;
      available?: boolean;
      elapsed_secs?: number;
      file_name?: string;
    }
  | { type: 'presets'; json: string }
  | { type: 'toggle_dashboard'; keyboard: boolean }
  | { type: 'toast'; level: 'info' | 'success' | 'warn' | 'error'; message: string }
  | { type: 'theme'; dark: boolean }
  | { type: 'display_mode'; mode: WasmDisplayMode }
  | {
      type: 'stream_info';
      backend: string;
      capture: string;
      zero_copy: boolean;
      encoder_name: string;
      hardware_encode: boolean;
      decoder_name: string;
      hardware_decode: boolean;
      gpu_name: string;
      resolution_label: string;
    }
  | { type: 'media_player'; player: WasmMediaPlayerInfo | null }
  | { type: 'gamepad_button'; index: number; button: number; value: number }
  | { type: 'gamepad_axis'; index: number; axis: number; value: number }
  | { type: 'gamepads_snapshot'; pads: WasmGamepadSnapshot[] }
  | { type: 'clipboard'; text: string; truncated: boolean; secret: boolean }
  | { type: 'files_list'; cwd: string; entries: WasmFileEntry[]; error: string | null }
  | {
      type: 'apps_list';
      entries: WasmAppEntry[];
      jobs?: WasmAppJobInfo[];
      error?: string | null;
      command_enabled: boolean;
    }
  | {
      type: 'audio_devices';
      inputs: WasmAudioDeviceEntry[];
      outputs: WasmAudioDeviceEntry[];
      selected_input: string;
      selected_output: string;
      /** Why the browser gave none, or empty. */
      error: string;
    }
  | {
      type: 'restore_prefs';
      activator_x?: number;
      activator_y?: number;
      activator_edge?: string;
      activator_auto_hide?: boolean;
      handle_told?: boolean;
      stats_mode?: number;
      stats_x?: number;
      stats_y?: number;
      translucency?: number;
      pelorus?: boolean;
      touch_gamepad?: boolean;
      gamepad_rumble?: boolean;
    };

/** One thing the interface asks its host to do (`UiCommand` in `crates/selkies-ui/src/contract.rs`). */
export interface UiCommand {
  kind: string;
  data: unknown;
}

type WasmFn0 = () => number;
type WasmFn0Void = () => void;
type WasmFn1 = (a: number) => number;
type WasmFn2 = (a: number, b: number) => number;
type WasmFn2Void = (a: number, b: number) => void;
type WasmFn4 = (a: number, b: number, c: number, d: number) => number;
type WasmFn4Void = (a: number, b: number, c: number, d: number) => void;
type WasmFn5Void = (a: number, b: number, c: number, d: number, e: number) => void;
type WasmFn6 = (a: number, b: number, c: number, d: number, e: number, f: number) => number;
type AnyWasmFn = WasmFn0 | WasmFn0Void | WasmFn1 | WasmFn2 | WasmFn2Void | WasmFn4 | WasmFn4Void | WasmFn5Void | WasmFn6;

interface WasmUiExports {
  memory: WebAssembly.Memory;
  selkies_ui_abi_version: WasmFn0;
  selkies_ui_alloc: WasmFn1;
  selkies_ui_dealloc: WasmFn2Void;
  selkies_ui_init: WasmFn2;
  selkies_ui_set_insets: WasmFn4Void;
  selkies_ui_resize: WasmFn4Void;
  selkies_ui_push_event: WasmFn2;
  selkies_ui_input: WasmFn2;
  selkies_ui_tick: WasmFn2;
  selkies_ui_changed: WasmFn0;
  selkies_ui_hit_test: WasmFn2;
  selkies_ui_input_captured: WasmFn0;
  selkies_ui_pressed_beside: WasmFn0;
  selkies_ui_is_open: WasmFn0;
  selkies_ui_finger_down: WasmFn2;
  selkies_ui_finger_up: WasmFn0Void;
  selkies_ui_cursor: WasmFn0;
  selkies_ui_stats_active: WasmFn0;
  selkies_ui_media_panel_open: WasmFn0;
  selkies_ui_wants_text_input: WasmFn0;
  selkies_ui_take_commands: WasmFn0;
  selkies_ui_draw_gpu: WasmFn0;
  selkies_ui_upload_icon: WasmFn6;
  selkies_ui_set_cover: WasmFn4;
  selkies_ui_invalidate_gpu: WasmFn0Void;
  selkies_ui_draw_cpu: WasmFn2;
  selkies_ui_cpu_ptr: WasmFn0;
  selkies_ui_out_ptr: WasmFn0;
  selkies_ui_agent_dispatch: WasmFn2;
  selkies_ui_diagnostics: WasmFn0;
  selkies_ui_field: WasmFn0;
  selkies_ui_words: WasmFn0;
  selkies_ui_letters_changed: WasmFn0Void;
}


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
    selkies_ui_set_insets: requireExport<WasmFn4Void>(exports, 'selkies_ui_set_insets', 4),
    selkies_ui_resize: requireExport<WasmFn4Void>(exports, 'selkies_ui_resize', 4),
    selkies_ui_push_event: requireExport<WasmFn2>(exports, 'selkies_ui_push_event', 2),
    selkies_ui_input: requireExport<WasmFn2>(exports, 'selkies_ui_input', 2),
    selkies_ui_tick: requireExport<WasmFn2>(exports, 'selkies_ui_tick', 2),
    selkies_ui_changed: requireExport<WasmFn0>(exports, 'selkies_ui_changed', 0),
    selkies_ui_hit_test: requireExport<WasmFn2>(exports, 'selkies_ui_hit_test', 2),
    selkies_ui_input_captured: requireExport<WasmFn0>(exports, 'selkies_ui_input_captured', 0),
    selkies_ui_pressed_beside: requireExport<WasmFn0>(exports, 'selkies_ui_pressed_beside', 0),
    selkies_ui_is_open: requireExport<WasmFn0>(exports, 'selkies_ui_is_open', 0),
    selkies_ui_finger_down: requireExport<WasmFn2>(exports, 'selkies_ui_finger_down', 2),
    selkies_ui_finger_up: requireExport<WasmFn0Void>(exports, 'selkies_ui_finger_up', 0),
    selkies_ui_cursor: requireExport<WasmFn0>(exports, 'selkies_ui_cursor', 0),
    selkies_ui_stats_active: requireExport<WasmFn0>(exports, 'selkies_ui_stats_active', 0),
    selkies_ui_media_panel_open: requireExport<WasmFn0>(exports, 'selkies_ui_media_panel_open', 0),
    selkies_ui_wants_text_input: requireExport<WasmFn0>(exports, 'selkies_ui_wants_text_input', 0),
    selkies_ui_take_commands: requireExport<WasmFn0>(exports, 'selkies_ui_take_commands', 0),
    selkies_ui_draw_gpu: requireExport<WasmFn0>(exports, 'selkies_ui_draw_gpu', 0),
    selkies_ui_upload_icon: requireExport<WasmFn6>(exports, 'selkies_ui_upload_icon', 6),
    selkies_ui_set_cover: requireExport<WasmFn4>(exports, 'selkies_ui_set_cover', 4),
    selkies_ui_invalidate_gpu: requireExport<WasmFn0Void>(exports, 'selkies_ui_invalidate_gpu', 0),
    selkies_ui_draw_cpu: requireExport<WasmFn2>(exports, 'selkies_ui_draw_cpu', 2),
    selkies_ui_cpu_ptr: requireExport<WasmFn0>(exports, 'selkies_ui_cpu_ptr', 0),
    selkies_ui_out_ptr: requireExport<WasmFn0>(exports, 'selkies_ui_out_ptr', 0),
    selkies_ui_agent_dispatch: requireExport<WasmFn2>(exports, 'selkies_ui_agent_dispatch', 2),
    selkies_ui_diagnostics: requireExport<WasmFn0>(exports, 'selkies_ui_diagnostics', 0),
    selkies_ui_field: requireExport<WasmFn0>(exports, 'selkies_ui_field', 0),
    selkies_ui_words: requireExport<WasmFn0>(exports, 'selkies_ui_words', 0),
    selkies_ui_letters_changed: requireExport<WasmFn0Void>(exports, 'selkies_ui_letters_changed', 0),
  };
}

/**
 * Typed bridge managing one instantiated `selkies_ui_wasm.wasm` runtime.
 */
export class WasmUiBridge {
  private readonly api: WasmUiExports;
  private readonly encoder = new TextEncoder();
  private readonly decoder = new TextDecoder();

  private constructor(api: WasmUiExports) {
    this.api = api;
  }

  /**
   * Fetches and instantiates `selkies_ui_wasm.wasm` using streaming compilation
   * with an `arrayBuffer` fallback, then verifies its ABI version and exports.
   * @param type Draws the module's text.
   * @param url Optional override URL for the `.wasm` module.
   * @returns Ready `WasmUiBridge` instance.
   * @throws When the fetch fails, exports are invalid, or the ABI version mismatches.
   */
  static async load(type: PageType, url = `${getRoutePrefix()}/selkies_ui_wasm.wasm`): Promise<WasmUiBridge> {
    const response = await fetch(url, { credentials: 'same-origin' });
    if (!response.ok) {
      throw new Error(`Failed to fetch ${url}: HTTP ${response.status}`);
    }

    const imports: WebAssembly.Imports = { type: type.imports };
    let instance: WebAssembly.Instance;
    const contentType = response.headers.get('content-type') ?? '';
    if (typeof WebAssembly.instantiateStreaming === 'function' && contentType.includes('application/wasm')) {
      try {
        const streamed = await WebAssembly.instantiateStreaming(response.clone(), imports);
        instance = streamed.instance;
      } catch {
        const bytes = await response.arrayBuffer();
        const compiled = await WebAssembly.instantiate(bytes, imports);
        instance = compiled.instance;
      }
    } else {
      const bytes = await response.arrayBuffer();
      const compiled = await WebAssembly.instantiate(bytes, imports);
      instance = compiled.instance;
    }

    const api = validateExports(instance.exports);
    const version = api.selkies_ui_abi_version();
    if (version !== EXPECTED_ABI_VERSION) {
      throw new Error(`selkies-ui WASM ABI version mismatch: got ${version}, expected ${EXPECTED_ABI_VERSION}`);
    }
    type.attach(api.memory);
    return new WasmUiBridge(api);
  }

  /**
   * Initializes the Rust UI engine with startup layout, locale, and viewport config.
   * @param cfg Initial shell policy, locale, viewport metrics, and optional presets JSON.
   * @returns Non-zero on success, `0` on failure.
   */
  init(cfg: WasmInitConfig): number {
    return this.callWithUtf8(JSON.stringify(cfg), this.api.selkies_ui_init);
  }

  /**
   * Updates logical safe-area insets `[top, right, bottom, left]` in CSS pixels.
   * @param top Top safe-area inset in CSS pixels.
   * @param right Right safe-area inset in CSS pixels.
   * @param bottom Bottom safe-area inset in CSS pixels.
   * @param left Left safe-area inset in CSS pixels.
   */
  setInsets(top: number, right: number, bottom: number, left: number): void {
    this.api.selkies_ui_set_insets(top, right, bottom, left);
  }

  /**
   * Updates viewport size, scale factor, and touch modality.
   * @param w Logical viewport width in CSS pixels.
   * @param h Logical viewport height in CSS pixels.
   * @param scale Device pixel ratio.
   * @param touch Whether primary pointer input is coarse touch.
   */
  resize(w: number, h: number, scale: number, touch: boolean): void {
    this.api.selkies_ui_resize(Math.max(1, Math.round(w)), Math.max(1, Math.round(h)), scale, touch ? 1 : 0);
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
   * Synchronously classifies logical viewport coordinates `(x, y)` into
   * pass-through desktop (`0`), active UI control (`1`), or dismissible overlay
   * backdrop (`2`).
   * @param x Horizontal coordinate in CSS pixels.
   * @param y Vertical coordinate in CSS pixels.
   * @returns Three-state `HitResult`.
   */
  hitTest(x: number, y: number): HitResult {
    const code = this.api.selkies_ui_hit_test(x, y);
    if (code === HIT_UI_CONTROL) return HIT_UI_CONTROL;
    if (code === HIT_BACKDROP_DISMISS) return HIT_BACKDROP_DISMISS;
    return HIT_PASS_THROUGH;
  }

  /**
   * Synchronously reports whether the UI currently captures keyboard and gamepad
   * input (for example while a dashboard panel or modal is open).
   * @returns True when input is captured by the overlay.
   */
  inputCaptured(): boolean {
    return this.api.selkies_ui_input_captured() !== 0;
  }

  /**
   * Tells the interface that a finger came down.
   * @param x Horizontal coordinate in CSS pixels.
   * @param y Vertical coordinate in CSS pixels.
   * @returns Where its press counts: on the handle where it is near that and on nothing else.
   */
  fingerDown(x: number, y: number): [x: number, y: number] {
    const length = this.api.selkies_ui_finger_down(x, y);
    const at = length > 0 ? parseJson(this.readOutUtf8(length)) : null;
    return Array.isArray(at) && typeof at[0] === 'number' && typeof at[1] === 'number' ? [at[0], at[1]] : [x, y];
  }

  /** Tells the interface that the finger is gone. */
  fingerUp(): void {
    this.api.selkies_ui_finger_up();
  }

  /**
   * Tells the interface of a press that was the session's.
   * @returns Whether it has to be drawn anew.
   */
  pressedBeside(): boolean {
    return this.api.selkies_ui_pressed_beside() !== 0;
  }

  /**
   * Whether the interface is open, whoever has the keyboard.
   * @returns Whether it is.
   */
  isOpen(): boolean {
    return this.api.selkies_ui_is_open() !== 0;
  }

  /**
   * Synchronously returns the active pointer cursor hint (`0..5`).
   * @returns Cursor icon code.
   */
  cursor(): CursorKind {
    const code = this.api.selkies_ui_cursor();
    if (code === CURSOR_POINTER) return CURSOR_POINTER;
    if (code === CURSOR_GRAB) return CURSOR_GRAB;
    if (code === CURSOR_GRABBING) return CURSOR_GRABBING;
    if (code === CURSOR_EW_RESIZE) return CURSOR_EW_RESIZE;
    if (code === CURSOR_NS_RESIZE) return CURSOR_NS_RESIZE;
    if (code === CURSOR_TEXT) return CURSOR_TEXT;
    return CURSOR_DEFAULT;
  }

  /**
   * Synchronously reports whether telemetry views are active and require live
   * `statsOpen` streaming from `selkies-web-core`.
   * @returns True when telemetry should stream.
   */
  statsActive(): boolean {
    return this.api.selkies_ui_stats_active() !== 0;
  }

  /**
   * Synchronously reports whether the dashboard is open with an active remote
   * MPRIS media player (`mediaPanelOpen`).
   * @returns True when media artwork and live updates should stream.
   */
  mediaPanelOpen(): boolean {
    return this.api.selkies_ui_media_panel_open() !== 0;
  }

  /**
   * Synchronously reports whether an editable text field is currently focused so
   * touch browsers can summon the mobile software keyboard.
   * @returns True when text input is active.
   */
  wantsTextInput(): boolean {
    return this.api.selkies_ui_wants_text_input() !== 0;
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
    return parsed.filter(isRecord).map((item) => ({ kind: stringOr(item.kind) ?? '', data: item.data }));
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
   * Registers a decoded straight-alpha RGBA8 application icon in WASM linear
   * memory so the next GPU draw uploads it as a texture.
   * @param appName Canonical application name matching `WasmAppEntry.name`.
   * @param width Icon width in pixels.
   * @param height Icon height in pixels.
   * @param rgba Tightly packed RGBA8 pixel bytes (`width * height * 4`).
   * @returns Assigned GPU texture handle (`>= 100`), or `0` on invalid input.
   */
  uploadIcon(appName: string, width: number, height: number, rgba: Uint8Array): number {
    const w = Math.max(0, Math.round(width));
    const h = Math.max(0, Math.round(height));
    const expectedLen = w * h * 4;
    if (!appName || w === 0 || h === 0 || rgba.byteLength !== expectedLen) {
      return 0;
    }
    const nameBytes = this.encoder.encode(appName);
    const nameLen = nameBytes.byteLength;
    const rgbaLen = rgba.byteLength;
    if (nameLen === 0) return 0;

    const namePtr = this.api.selkies_ui_alloc(nameLen) >>> 0;
    if (namePtr === 0) {
      throw new Error(`WASM allocation failed for ${nameLen} bytes`);
    }
    let rgbaPtr = 0;
    try {
      rgbaPtr = this.api.selkies_ui_alloc(rgbaLen) >>> 0;
      if (rgbaPtr === 0) {
        throw new Error(`WASM allocation failed for ${rgbaLen} bytes`);
      }
      // Re-acquire memory view after both allocations in case linear memory grew.
      const mem = new Uint8Array(this.api.memory.buffer);
      mem.set(nameBytes, namePtr);
      mem.set(rgba, rgbaPtr);
      return this.api.selkies_ui_upload_icon(namePtr, nameLen, w, h, rgbaPtr, rgbaLen);
    } finally {
      if (rgbaPtr !== 0) {
        this.api.selkies_ui_dealloc(rgbaPtr, rgbaLen);
      }
      this.api.selkies_ui_dealloc(namePtr, nameLen);
    }
  }

  /**
   * Shows the picture of the track that plays, or none where it has no size.
   * @param width Its width in pixels.
   * @param height Its height in pixels.
   * @param rgba Tightly packed straight-alpha RGBA8 pixel bytes (`width * height * 4`).
   */
  setCover(width: number, height: number, rgba: Uint8Array): void {
    const length = rgba.byteLength;
    if (length === 0) {
      this.api.selkies_ui_set_cover(0, 0, 0, 0);
      return;
    }
    const at = this.api.selkies_ui_alloc(length) >>> 0;
    if (at === 0) throw new Error(`WASM allocation failed for ${length} bytes`);
    try {
      new Uint8Array(this.api.memory.buffer).set(rgba, at);
      this.api.selkies_ui_set_cover(width, height, at, length);
    } finally {
      this.api.selkies_ui_dealloc(at, length);
    }
  }

  /**
   * Invalidates GPU-side glyph atlas and application icon uploads after WebGL
   * context restoration so the next `drawGpu` call re-uploads every texture.
   */
  invalidateGpu(): void {
    this.api.selkies_ui_invalidate_gpu();
  }

  /**
   * Rasterizes one CPU RGBA8 surface in WASM linear memory and presents it via `picture`.
   * @param picture Active 2D canvas fallback renderer.
   */
  drawCpu(picture: CpuPicture): void {
    const [width, height] = picture.size;
    const len = this.api.selkies_ui_draw_cpu(width, height);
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
    picture.present(new Uint8Array(buffer, ptr, len), width, height);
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

  /** Has every text measured and drawn anew, after a font has arrived. */
  lettersChanged(): void {
    this.api.selkies_ui_letters_changed();
  }

  /**
   * The interface in words.
   * @returns It, or null where it is what this returned last.
   */
  words(): WasmWords | null {
    const length = this.api.selkies_ui_words();
    const words = length > 0 ? parseJson(this.readOutUtf8(length)) : null;
    return isWords(words) ? words : null;
  }

  /**
   * The field that is written in.
   * @returns It, or null where none is.
   */
  field(): WasmField | null {
    const length = this.api.selkies_ui_field();
    const field = length > 0 ? parseJson(this.readOutUtf8(length)) : null;
    return isField(field) ? field : null;
  }

  /**
   * The stream's figures and settings, to hand to who looks for a fault.
   * @returns They as JSON.
   */
  diagnostics(): string {
    return this.readOutUtf8(this.api.selkies_ui_diagnostics());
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
