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
import { fields, isRecord, numberOr, oneOf, parseJson, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import type { CpuPicture, InterfacePicture } from './interface-picture';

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

/** Cursor icon hint matching `crates/selkies-ui/src/runtime.rs::CursorKind`. */
export type CursorKind = 0 | 1 | 2 | 3 | 4 | 5;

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
  | { kind: 'scroll_end'; x: number; y: number }
  | { kind: 'touch_down'; x: number; y: number }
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
  insets?: [number, number, number, number];
  touch: boolean;
  dark: boolean;
  presets_json: string | null;
  transport: WasmTransportKind;
  is_secondary_display: boolean;
  pelorus?: boolean;
}

/** Remote MPRIS media player payload serialized into `WasmEvent::media_player`. */
export interface WasmMediaPlayerInfo {
  id: string;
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
    }
  | {
      type: 'restore_prefs';
      activator_x?: number;
      activator_y?: number;
      activator_edge?: string;
      activator_auto_hide?: boolean;
      stats_mode?: number;
      stats_x?: number;
      stats_y?: number;
      translucency?: number;
      pelorus?: boolean;
      touch_gamepad?: boolean;
      gamepad_rumble?: boolean;
    };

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
  | { kind: 'disconnect' }
  | { kind: 'media_control'; data: { action: string; value?: unknown } }
  | { kind: 'launch_second_display'; data: { direction: string } }
  | { kind: 'set_touch_gamepad'; data: boolean }
  | { kind: 'set_gamepad_rumble'; data: boolean }
  | { kind: 'browse_files'; data: { path: string } }
  | { kind: 'download_file'; data: { path: string } }
  | { kind: 'download_folder'; data: { path: string } }
  | { kind: 'create_folder'; data: { path: string } }
  | { kind: 'upload_file' }
  | { kind: 'upload_file_to'; data: { directory: string } }
  | { kind: 'apps_action'; data: { op: string; app?: string; job_id?: string } }
  | { kind: 'request_app_icons'; data: { names: string[] } }
  | { kind: 'copy_share_link'; data: { slot: string } }
  | { kind: 'select_audio_device'; data: { kind: 'input' | 'output'; device_id: string } }
  | { kind: 'copy_clipboard_secret' }
  | { kind: 'set_clipboard_text'; data: string }
  | { kind: 'set_stats_overlay'; data: { mode: number; x_frac: number; y_frac: number } }
  | { kind: 'save_activator_position'; data: { x_frac: number; y_frac: number; edge: string } };

type WasmFn0 = () => number;
type WasmFn0Void = () => void;
type WasmFn1 = (a: number) => number;
type WasmFn2 = (a: number, b: number) => number;
type WasmFn2Void = (a: number, b: number) => void;
type WasmFn4Void = (a: number, b: number, c: number, d: number) => void;
type WasmFn5Void = (a: number, b: number, c: number, d: number, e: number) => void;
type WasmFn6 = (a: number, b: number, c: number, d: number, e: number, f: number) => number;
type AnyWasmFn = WasmFn0 | WasmFn0Void | WasmFn1 | WasmFn2 | WasmFn2Void | WasmFn4Void | WasmFn5Void | WasmFn6;

interface WasmUiExports {
  memory: WebAssembly.Memory;
  selkies_ui_abi_version: WasmFn0;
  selkies_ui_alloc: WasmFn1;
  selkies_ui_dealloc: WasmFn2Void;
  selkies_ui_init: WasmFn2;
  selkies_ui_set_insets: WasmFn4Void;
  selkies_ui_resize: WasmFn5Void;
  selkies_ui_push_event: WasmFn2;
  selkies_ui_input: WasmFn2;
  selkies_ui_tick: WasmFn2;
  selkies_ui_changed: WasmFn0;
  selkies_ui_hit_test: WasmFn2;
  selkies_ui_input_captured: WasmFn0;
  selkies_ui_cursor: WasmFn0;
  selkies_ui_stats_active: WasmFn0;
  selkies_ui_media_panel_open: WasmFn0;
  selkies_ui_wants_text_input: WasmFn0;
  selkies_ui_take_commands: WasmFn0;
  selkies_ui_draw_gpu: WasmFn0;
  selkies_ui_upload_icon: WasmFn6;
  selkies_ui_invalidate_gpu: WasmFn0Void;
  selkies_ui_draw_cpu: WasmFn0;
  selkies_ui_cpu_ptr: WasmFn0;
  selkies_ui_out_ptr: WasmFn0;
  selkies_ui_agent_dispatch: WasmFn2;
}

const DISPLAY_MODES: readonly WasmDisplayMode[] = ['windowed', 'fullscreen', 'seamless'] as const;
const INPUT_OWNERSHIPS: readonly WasmInputOwnership[] = ['hub', 'streaming', 'gaming_lock', 'osd_captured'] as const;
const STREAM_KINDS: readonly WasmStreamKind[] = ['video', 'audio', 'microphone', 'gamepad', 'clipboard'] as const;
const AUDIO_DEVICE_KINDS: readonly ('input' | 'output')[] = ['input', 'output'] as const;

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
    selkies_ui_resize: requireExport<WasmFn5Void>(exports, 'selkies_ui_resize', 5),
    selkies_ui_push_event: requireExport<WasmFn2>(exports, 'selkies_ui_push_event', 2),
    selkies_ui_input: requireExport<WasmFn2>(exports, 'selkies_ui_input', 2),
    selkies_ui_tick: requireExport<WasmFn2>(exports, 'selkies_ui_tick', 2),
    selkies_ui_changed: requireExport<WasmFn0>(exports, 'selkies_ui_changed', 0),
    selkies_ui_hit_test: requireExport<WasmFn2>(exports, 'selkies_ui_hit_test', 2),
    selkies_ui_input_captured: requireExport<WasmFn0>(exports, 'selkies_ui_input_captured', 0),
    selkies_ui_cursor: requireExport<WasmFn0>(exports, 'selkies_ui_cursor', 0),
    selkies_ui_stats_active: requireExport<WasmFn0>(exports, 'selkies_ui_stats_active', 0),
    selkies_ui_media_panel_open: requireExport<WasmFn0>(exports, 'selkies_ui_media_panel_open', 0),
    selkies_ui_wants_text_input: requireExport<WasmFn0>(exports, 'selkies_ui_wants_text_input', 0),
    selkies_ui_take_commands: requireExport<WasmFn0>(exports, 'selkies_ui_take_commands', 0),
    selkies_ui_draw_gpu: requireExport<WasmFn0>(exports, 'selkies_ui_draw_gpu', 0),
    selkies_ui_upload_icon: requireExport<WasmFn6>(exports, 'selkies_ui_upload_icon', 6),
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
    case 'media_control': {
      const data = fields(raw.data);
      const action = stringOr(data.action);
      return action ? { kind: 'media_control', data: { action, value: data.value } } : null;
    }
    case 'launch_second_display': {
      const data = fields(raw.data);
      const direction = stringOr(data.direction);
      return direction ? { kind: 'launch_second_display', data: { direction } } : null;
    }
    case 'set_touch_gamepad':
      return typeof raw.data === 'boolean' ? { kind: 'set_touch_gamepad', data: raw.data } : null;
    case 'set_gamepad_rumble':
      return typeof raw.data === 'boolean' ? { kind: 'set_gamepad_rumble', data: raw.data } : null;
    case 'browse_files': {
      const data = fields(raw.data);
      const path = stringOr(data.path);
      return path !== undefined ? { kind: 'browse_files', data: { path } } : null;
    }
    case 'download_file': {
      const data = fields(raw.data);
      const path = stringOr(data.path);
      return path ? { kind: 'download_file', data: { path } } : null;
    }
    case 'download_folder': {
      const data = fields(raw.data);
      const path = stringOr(data.path);
      return path !== undefined ? { kind: 'download_folder', data: { path } } : null;
    }
    case 'create_folder': {
      const data = fields(raw.data);
      const path = stringOr(data.path);
      return path ? { kind: 'create_folder', data: { path } } : null;
    }
    case 'upload_file':
      return { kind: 'upload_file' };
    case 'upload_file_to': {
      const data = fields(raw.data);
      const directory = stringOr(data.directory);
      return directory !== undefined ? { kind: 'upload_file_to', data: { directory } } : null;
    }
    case 'apps_action': {
      const data = fields(raw.data);
      const op = stringOr(data.op);
      if (!op) return null;
      const app = stringOr(data.app);
      const jobId = stringOr(data.job_id);
      return { kind: 'apps_action', data: { op, app, job_id: jobId } };
    }
    case 'request_app_icons': {
      const data = fields(raw.data);
      if (!Array.isArray(data.names)) return null;
      const names: string[] = [];
      for (const item of data.names) {
        const name = stringOr(item);
        if (name) names.push(name);
      }
      return { kind: 'request_app_icons', data: { names } };
    }
    case 'copy_share_link': {
      const data = fields(raw.data);
      const slot = stringOr(data.slot);
      return slot ? { kind: 'copy_share_link', data: { slot } } : null;
    }
    case 'select_audio_device': {
      const data = fields(raw.data);
      const deviceKind = oneOf(data.kind, AUDIO_DEVICE_KINDS);
      const deviceId = stringOr(data.device_id);
      return deviceKind && deviceId !== undefined
        ? { kind: 'select_audio_device', data: { kind: deviceKind, device_id: deviceId } }
        : null;
    }
    case 'copy_clipboard_secret':
      return { kind: 'copy_clipboard_secret' };
    case 'set_clipboard_text':
      return typeof raw.data === 'string' ? { kind: 'set_clipboard_text', data: raw.data } : null;
    case 'set_stats_overlay': {
      const data = fields(raw.data);
      const mode = numberOr(data.mode);
      const xFrac = numberOr(data.x_frac);
      const yFrac = numberOr(data.y_frac);
      return mode !== undefined && xFrac !== undefined && yFrac !== undefined
        ? { kind: 'set_stats_overlay', data: { mode, x_frac: xFrac, y_frac: yFrac } }
        : null;
    }
    case 'save_activator_position': {
      const data = fields(raw.data);
      const xFrac = numberOr(data.x_frac);
      const yFrac = numberOr(data.y_frac);
      const edge = stringOr(data.edge);
      return xFrac !== undefined && yFrac !== undefined && edge
        ? { kind: 'save_activator_position', data: { x_frac: xFrac, y_frac: yFrac, edge } }
        : null;
    }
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
