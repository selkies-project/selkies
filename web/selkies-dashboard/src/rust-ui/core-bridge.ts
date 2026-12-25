/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Bidirectional runtime bridge between `selkies-web-core` and the pure-Rust
 * `selkies-ui` WebAssembly overlay.
 *
 * Inbound (`selkies-web-core` to WASM): listens to same-origin `window`
 * messages (`serverSettings`, `clientRoleUpdate`, `viewerGrants`,
 * `pipelineStatusUpdate`, `sidebarButtonStatusUpdate`, `gamingModeUpdate`,
 * `toggleDashboard`, `fileUpload`, `clipboardContentUpdate`, `transportAdvice`)
 * and `selkies-stream-stats` updates, translating them into typed `WasmEvent`
 * payloads.
 *
 * Outbound (WASM to `selkies-web-core`): dispatches every `UiCommand` emitted
 * by the active Rust shell. User-gesture-gated actions (exiting fullscreen,
 * raising the virtual keyboard, triggering the file upload picker, and opening
 * a `#display2` window) run synchronously inside the DOM input callback that
 * produced them.
 *
 * Zero-poll rendering: `requestAnimationFrame` is scheduled only when
 * `bridge.changed()` is true or `bridge.tick()` returns a near wakeup; delayed
 * wakeups (such as toast expiration) sleep on `setTimeout`, and settled idle
 * frames schedule neither.
 * @module
 */
import {
  getLastServerSettings,
  getRoutePrefix,
  getStorageAppName,
  isViewerUrlMode,
  onCoreMessage,
  serverSettingsOf,
} from '@/utils';
import { fields, isRecord, numberOr, oneOf, parseJson, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import { switchStreamMode } from '../../../selkies-web-core/lib/mode-switch.ts';
import { sessionPageURL } from '../../../selkies-web-core/lib/page-url.ts';
import { sessionAuthHeaders } from '../../../selkies-web-core/lib/session-token.ts';
import { STATS_EVENT } from '../../../selkies-web-core/lib/stream-stats.ts';
import { NO_GRANTS, isViewerGrants, type ViewerGrants } from '../../../selkies-web-core/lib/viewer-grants.ts';
import { showVirtualKeyboard } from '../../../selkies-web-core/lib/virtual-keyboard.ts';
import type { CpuPicture, InterfacePicture } from './interface-picture';
import {
  RUST_SHELL_IDS,
  type RustShellId,
  type UiCommand,
  type WasmTransportKind,
  type WasmUiBridge,
  type WasmUiInput,
} from './wasm-bridge';

declare global {
  interface Document {
    mozCancelFullScreen?: () => Promise<void>;
    webkitExitFullscreen?: () => Promise<void>;
    msExitFullscreen?: () => Promise<void>;
  }

  interface Window {
    __selkiesUiAgent?: (cmd: string) => string;
  }
}

/** Storage key suffix for persisting the active Rust UI shell per origin+path namespace. */
export const RUST_SHELL_STORAGE_SUFFIX = '_ui_rust_shell';

/** Maximum delta time passed into `tick()` for a single animation step. */
const MAX_TICK_DT_MS = 100;
/** Threshold below which a scheduled wakeup stays on `requestAnimationFrame` instead of `setTimeout`. */
const RAF_WAKE_THRESHOLD_MS = 32;

const ROLES = ['controller', 'collaborator', 'viewer'] as const;
const TRANSPORTS: readonly WasmTransportKind[] = ['websockets', 'webrtc'] as const;

/** Parsed subset of a `QualityPreset` entry used as a fallback if `apply_preset` arrives alone. */
interface PresetEntry {
  id: string;
  video_bitrate_kbps?: number;
  framerate?: number;
  crf?: number;
  encoder?: string;
  use_paint_over_quality?: boolean;
  ten_bit?: boolean;
  chroma_444?: boolean;
}

/** Configuration passed when constructing `CoreBridge`. */
export interface CoreBridgeOptions {
  bridge: WasmUiBridge;
  dashboardRoot: HTMLElement;
  canvas: HTMLCanvasElement;
  gpuPicture: InterfacePicture | null;
  cpuPicture: CpuPicture | null;
  allowedShells: readonly RustShellId[];
  initialTransport: WasmTransportKind;
  initialPresetsJson: string | null;
  onCaptureChange: (captured: boolean) => void;
}

/** Posts a same-origin control message to `selkies-web-core`. */
function postToCore(message: Record<string, unknown>): void {
  window.postMessage(message, window.location.origin);
}

/** Narrowing helper for optional boolean fields. */
function booleanOr(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined;
}

/** Leaves fullscreen synchronously using the standard or vendor-prefixed API. */
function exitFullscreenSync(): void {
  if (!document.fullscreenElement) return;
  let promise: Promise<void> | undefined;
  if (typeof document.exitFullscreen === 'function') {
    promise = document.exitFullscreen();
  } else if (typeof document.mozCancelFullScreen === 'function') {
    promise = document.mozCancelFullScreen();
  } else if (typeof document.webkitExitFullscreen === 'function') {
    promise = document.webkitExitFullscreen();
  } else if (typeof document.msExitFullscreen === 'function') {
    promise = document.msExitFullscreen();
  }
  if (promise) {
    void Promise.resolve(promise).catch((err: unknown) => {
      console.error('Error exiting fullscreen:', err);
    });
  }
}

/** Parses `"WxH"` resolution strings published on `window.stream_client.resolution`. */
function parseResolution(text: string | undefined): [number, number] {
  if (!text) return [0, 0];
  const match = /^(\d+)x(\d+)$/.exec(text.trim());
  if (!match) return [0, 0];
  return [Number.parseInt(match[1], 10) || 0, Number.parseInt(match[2], 10) || 0];
}

/** Parses a preset catalog JSON string into lookup records for `apply_preset`. */
function parsePresetCatalog(rawJson: string | null): Map<string, PresetEntry> {
  const map = new Map<string, PresetEntry>();
  if (!rawJson) return map;
  const parsed = parseJson(rawJson);
  if (!isRecord(parsed) || !Array.isArray(parsed.presets)) return map;
  for (const item of parsed.presets) {
    if (!isRecord(item)) continue;
    const id = stringOr(item.id);
    if (!id) continue;
    map.set(id, {
      id,
      video_bitrate_kbps: numberOr(item.video_bitrate_kbps),
      framerate: numberOr(item.framerate),
      crf: numberOr(item.crf),
      encoder: stringOr(item.encoder),
      use_paint_over_quality: booleanOr(item.use_paint_over_quality),
      ten_bit: booleanOr(item.ten_bit),
      chroma_444: booleanOr(item.chroma_444),
    });
  }
  return map;
}

/**
 * Fetches `/api/ui/presets` with same-origin credentials and returns the raw
 * catalog JSON text, or `null` when unavailable.
 * @returns Raw JSON string or `null`.
 */
export async function fetchPresetsJson(): Promise<string | null> {
  try {
    const resp = await fetch(`${getRoutePrefix()}/api/ui/presets`, {
      credentials: 'same-origin',
      headers: sessionAuthHeaders(),
      signal: AbortSignal.timeout(3000),
    });
    if (!resp.ok) return null;
    return await resp.text();
  } catch {
    return null;
  }
}

/**
 * Resolves the initial Rust UI shell from persisted user choice, server
 * default, and the server's `allowedShells` policy.
 * @param serverDefault Server-configured default shell name, if any.
 * @param allowedShells Ordered list of shells permitted by server policy.
 * @returns Admitted shell identifier.
 */
export function resolveRustShell(
  serverDefault: string | undefined,
  allowedShells: readonly RustShellId[],
): RustShellId {
  const admitted = allowedShells.length > 0 ? allowedShells : RUST_SHELL_IDS;
  try {
    const stored = localStorage.getItem(`${getStorageAppName()}${RUST_SHELL_STORAGE_SUFFIX}`);
    const parsedStored = oneOf(stored, admitted);
    if (parsedStored) return parsedStored;
  } catch {
    // Storage unavailable in restricted browser contexts.
  }
  const parsedServer = oneOf(serverDefault, admitted);
  if (parsedServer) return parsedServer;
  return admitted[0];
}

/**
 * Connects `WasmUiBridge` to `selkies-web-core`, driving the zero-poll render
 * scheduler, input command dispatch, and `window.__selkiesUiAgent`.
 */
export class CoreBridge {
  private readonly bridge: WasmUiBridge;
  private readonly dashboardRoot: HTMLElement;
  private readonly canvas: HTMLCanvasElement;
  private readonly gpuPicture: InterfacePicture | null;
  private readonly cpuPicture: CpuPicture | null;
  private readonly isGpu: boolean;
  private readonly allowedShells: readonly RustShellId[];
  private readonly onCaptureChange: (captured: boolean) => void;

  private presets: Map<string, PresetEntry>;
  private transport: WasmTransportKind;
  private isViewer: boolean = isViewerUrlMode;
  private viewerGrants: ViewerGrants;
  private lastCaptured = false;
  private disposed = false;

  private rafId: number | null = null;
  private wakeTimerId: ReturnType<typeof setTimeout> | null = null;
  private lastFrameAt: number | null = null;
  private wakeScheduledAt: number | null = null;

  private readonly unsubCoreMessage: () => void;
  private readonly handleStatsEvent = (): void => {
    this.syncStreamStats();
  };

  /**
   * Starts listening to `selkies-web-core` events, seeds cached startup state,
   * and exposes `window.__selkiesUiAgent`.
   * @param options Bridge wiring dependencies and initial policy state.
   */
  constructor(options: CoreBridgeOptions) {
    this.bridge = options.bridge;
    this.dashboardRoot = options.dashboardRoot;
    this.canvas = options.canvas;
    this.gpuPicture = options.gpuPicture;
    this.cpuPicture = options.cpuPicture;
    this.isGpu = options.gpuPicture !== null;
    this.allowedShells = options.allowedShells;
    this.onCaptureChange = options.onCaptureChange;
    this.transport = options.initialTransport;
    this.presets = parsePresetCatalog(options.initialPresetsJson);
    this.viewerGrants = isViewerGrants(window.selkiesViewerGrants) ? window.selkiesViewerGrants : NO_GRANTS;

    this.unsubCoreMessage = onCoreMessage((message) => {
      this.handleCoreMessage(message);
    });
    window.addEventListener(STATS_EVENT, this.handleStatsEvent);

    window.__selkiesUiAgent = (cmd: string): string => {
      const reply = this.bridge.agentDispatch(cmd);
      this.drainCommands();
      this.syncInputCapture();
      this.scheduleFrame();
      return reply;
    };

    this.seedInitialState();
    this.syncInputCapture();
    this.scheduleFrame();

    if (options.initialPresetsJson === null) {
      void fetchPresetsJson().then((json) => {
        if (this.disposed || json === null) return;
        this.presets = parsePresetCatalog(json);
        this.bridge.pushEvent({ type: 'presets', json });
        this.scheduleFrame();
      });
    }
  }

  /**
   * Delivers one DOM-originated UI input event synchronously, draining and
   * executing resulting commands inside the active user gesture.
   * @param input Normalized `WasmUiInput` payload.
   * @returns True when the WASM engine accepted the input payload.
   */
  dispatchInput(input: WasmUiInput): boolean {
    if (this.disposed) return false;
    const accepted = this.bridge.sendInput(input) !== 0;
    this.drainCommands();
    this.syncInputCapture();
    this.scheduleFrame();
    return accepted;
  }

  /**
   * Pushes a host event (such as a theme change) and schedules a redraw.
   * @param dark Whether dark appearance is active.
   */
  notifyTheme(dark: boolean): void {
    if (this.disposed) return;
    this.bridge.pushEvent({ type: 'theme', dark });
    this.scheduleFrame();
  }

  /** Schedules a render pass if one is not already queued. */
  scheduleFrame(): void {
    if (this.disposed || this.rafId !== null) return;
    if (this.wakeTimerId !== null) {
      clearTimeout(this.wakeTimerId);
      this.wakeTimerId = null;
    }
    this.rafId = requestAnimationFrame((now) => {
      this.rafId = null;
      this.renderTick(now);
    });
  }

  /** Tears down listeners, timers, and `window.__selkiesUiAgent`. */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.unsubCoreMessage();
    window.removeEventListener(STATS_EVENT, this.handleStatsEvent);
    if (this.rafId !== null) {
      cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
    if (this.wakeTimerId !== null) {
      clearTimeout(this.wakeTimerId);
      this.wakeTimerId = null;
    }
    if (window.__selkiesUiAgent) {
      delete window.__selkiesUiAgent;
    }
  }

  private seedInitialState(): void {
    const cachedSettings = getLastServerSettings();
    if (cachedSettings) {
      this.bridge.pushEvent({ type: 'server_settings', settings: cachedSettings });
    }
    if (this.isViewer) {
      this.bridge.pushEvent({ type: 'role', role: 'viewer' });
    }
    if (this.viewerGrants.input || this.viewerGrants.pad) {
      this.bridge.pushEvent({
        type: 'viewer_grants',
        input: this.viewerGrants.input,
        pad: this.viewerGrants.pad,
      });
    }
    this.syncStreamStats();
  }

  private renderTick(now: number): void {
    if (this.disposed) return;
    let dtMs = 16;
    if (this.lastFrameAt !== null) {
      dtMs = Math.min(MAX_TICK_DT_MS, Math.max(0, Math.round(now - this.lastFrameAt)));
    } else if (this.wakeScheduledAt !== null) {
      dtMs = Math.max(1, Math.round(now - this.wakeScheduledAt));
      this.wakeScheduledAt = null;
    }
    this.lastFrameAt = now;

    const nextWake = this.bridge.tick(dtMs, this.isGpu);
    this.drainCommands();
    this.syncInputCapture();

    if (this.bridge.changed()) {
      if (this.gpuPicture) {
        this.bridge.drawGpu(this.gpuPicture);
      } else if (this.cpuPicture) {
        this.bridge.drawCpu(this.cpuPicture);
      }
    }

    if (this.bridge.changed() || (nextWake >= 0 && nextWake <= RAF_WAKE_THRESHOLD_MS)) {
      this.scheduleFrame();
    } else if (nextWake > RAF_WAKE_THRESHOLD_MS) {
      this.lastFrameAt = null;
      this.wakeScheduledAt = now;
      this.wakeTimerId = setTimeout(() => {
        this.wakeTimerId = null;
        this.scheduleFrame();
      }, nextWake);
    } else {
      // Completely idle: zero pending RAF callbacks and zero timers.
      this.lastFrameAt = null;
      this.wakeScheduledAt = null;
    }
  }

  private handleCoreMessage(message: Record<string, unknown>): void {
    if (this.disposed) return;
    const type = stringOr(message.type);
    if (!type) return;

    switch (type) {
      case 'serverSettings': {
        const payload = serverSettingsOf(message.payload);
        if (payload) {
          this.bridge.pushEvent({ type: 'server_settings', settings: payload });
          this.scheduleFrame();
        }
        break;
      }
      case 'clientRoleUpdate': {
        const role = oneOf(message.role, ROLES) ?? 'viewer';
        this.isViewer = role === 'viewer';
        this.bridge.pushEvent({ type: 'role', role });
        this.scheduleFrame();
        break;
      }
      case 'viewerGrants': {
        if (isViewerGrants(message)) {
          this.viewerGrants = { input: message.input, pad: message.pad };
          this.bridge.pushEvent({
            type: 'viewer_grants',
            input: message.input,
            pad: message.pad,
          });
          this.scheduleFrame();
        }
        break;
      }
      case 'pipelineStatusUpdate':
      case 'sidebarButtonStatusUpdate': {
        const video = booleanOr(message.video);
        const audio = booleanOr(message.audio);
        const microphone = booleanOr(message.microphone);
        const webcam = booleanOr(message.webcam);
        const gamepad = booleanOr(message.gamepad);
        if (
          video !== undefined ||
          audio !== undefined ||
          microphone !== undefined ||
          webcam !== undefined ||
          gamepad !== undefined
        ) {
          this.bridge.pushEvent({
            type: 'pipeline_status',
            video,
            audio,
            microphone,
            webcam,
            gamepad,
          });
          this.scheduleFrame();
        }
        break;
      }
      case 'gamingModeUpdate': {
        this.bridge.pushEvent({ type: 'gaming_mode', active: message.active === true });
        this.scheduleFrame();
        break;
      }
      case 'toggleDashboard': {
        this.bridge.pushEvent({ type: 'toggle_dashboard' });
        this.drainCommands();
        this.syncInputCapture();
        this.scheduleFrame();
        break;
      }
      case 'fileUpload': {
        this.handleFileUploadToast(message.payload);
        break;
      }
      case 'clipboardContentUpdate': {
        if (typeof message.text === 'string' || message.secret === true) {
          const text = message.secret === true ? 'Clipboard updated (protected)' : 'Clipboard synced';
          this.bridge.pushEvent({ type: 'toast', level: 'info', message: text });
          this.scheduleFrame();
        }
        break;
      }
      case 'transportAdvice': {
        if (message.offer === 'websockets') {
          this.bridge.pushEvent({
            type: 'toast',
            level: 'warn',
            message: 'WebRTC media path failed. Switch to WebSockets if enabled.',
          });
          this.scheduleFrame();
        }
        break;
      }
      default:
        break;
    }
  }

  private handleFileUploadToast(payload: unknown): void {
    const upload = fields(payload);
    const status = stringOr(upload.status);
    const fileName = stringOr(upload.fileName) ?? '';
    const progress = numberOr(upload.progress) ?? 0;
    const errMsg = stringOr(upload.message);
    if (!status) return;

    if (status === 'start') {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'info',
        message: fileName ? `Uploading ${fileName}` : 'Uploading file',
      });
      this.scheduleFrame();
    } else if (status === 'progress') {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'info',
        message: fileName ? `Uploading ${fileName} (${Math.round(progress)}%)` : `Uploading (${Math.round(progress)}%)`,
      });
      this.scheduleFrame();
    } else if (status === 'end') {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'success',
        message: fileName ? `Uploaded ${fileName}` : 'Upload complete',
      });
      this.scheduleFrame();
    } else if (status === 'error') {
      const detail = errMsg ? `: ${errMsg}` : '';
      this.bridge.pushEvent({
        type: 'toast',
        level: 'error',
        message: fileName ? `Upload failed for ${fileName}${detail}` : `Upload failed${detail}`,
      });
      this.scheduleFrame();
    } else if (status === 'warning') {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'warn',
        message: errMsg ?? (fileName ? `Warning: ${fileName}` : 'Session warning'),
      });
      this.scheduleFrame();
    }
  }

  private syncStreamStats(): void {
    const client = window.stream_client;
    const info = window.stream_info;
    const latest = window.stream_stats?.latest;

    if (client) {
      const nextTransport = oneOf(client.transport, TRANSPORTS);
      if (nextTransport && nextTransport !== this.transport) {
        this.transport = nextTransport;
        this.bridge.pushEvent({ type: 'transport', transport: nextTransport });
      }
      this.bridge.pushEvent({
        type: 'connection',
        status: 'connected',
      });
    }

    if (!latest && !client && !info) return;

    const sample = isRecord(latest) ? latest : {};
    const [resW, resH] = parseResolution(client?.resolution);
    const fps = numberOr(sample.fps) ?? numberOr(window.fps) ?? 0;
    const rttMs = numberOr(sample.rtt_ms) ?? numberOr(sample.rtt) ?? 0;
    const jitterMs = numberOr(sample.jitter_ms) ?? numberOr(sample.jitter) ?? 0;
    const decodeMs = numberOr(sample.decode_ms) ?? 0;
    const captureMs = numberOr(sample.capture_ms);
    const encodeMs = numberOr(sample.encode_ms);
    const presentMs = numberOr(sample.present_ms);
    const mbps = numberOr(sample.mbps);
    const videoBitrateKbps =
      numberOr(sample.video_bitrate_kbps) ?? (mbps !== undefined ? Math.round(mbps * 1000) : 0);
    const audioBitrateKbps = numberOr(sample.audio_bitrate_kbps) ?? 0;
    const packetLossPct = numberOr(sample.packet_loss_pct) ?? numberOr(sample.loss_pct) ?? 0;

    this.bridge.pushEvent({
      type: 'stream_stats',
      fps,
      rtt_ms: rttMs,
      jitter_ms: jitterMs,
      decode_ms: decodeMs,
      video_bitrate_kbps: Math.max(0, Math.round(videoBitrateKbps)),
      audio_bitrate_kbps: Math.max(0, Math.round(audioBitrateKbps)),
      packet_loss_pct: packetLossPct,
      width: resW,
      height: resH,
      encode_ms: encodeMs,
      capture_ms: captureMs,
      present_ms: presentMs,
      lost_frames: Math.max(0, Math.round(numberOr(sample.lost_frames) ?? 0)),
      frames_dropped: Math.max(0, Math.round(numberOr(sample.frames_dropped) ?? numberOr(sample.dropped_frames) ?? 0)),
      freezes: Math.max(0, Math.round(numberOr(sample.freezes) ?? 0)),
      nacks: Math.max(0, Math.round(numberOr(sample.nacks) ?? 0)),
      gpu_pct: numberOr(sample.gpu_pct),
      cpu_pct: numberOr(sample.cpu_pct),
      mem_pct: numberOr(sample.mem_pct),
    });
    this.scheduleFrame();
  }

  private drainCommands(): void {
    const commands = this.bridge.takeCommands();
    if (commands.length === 0) return;

    const pendingSettings: Record<string, unknown> = {};
    let hasExplicitSettings = false;
    const appliedPresetIds: string[] = [];

    for (const cmd of commands) {
      if (cmd.kind === 'set_setting') {
        hasExplicitSettings = true;
      }
      this.executeCommand(cmd, pendingSettings, appliedPresetIds);
    }

    // If an ApplyPreset command arrived without accompanying SetSetting entries,
    // expand it from the cached preset catalog so all preset settings post cleanly.
    if (!hasExplicitSettings && appliedPresetIds.length > 0) {
      for (const presetId of appliedPresetIds) {
        this.mergePresetSettings(presetId, pendingSettings);
      }
    }

    if (Object.keys(pendingSettings).length > 0) {
      postToCore({ type: 'settings', settings: pendingSettings });
    }
  }

  private executeCommand(
    cmd: UiCommand,
    pendingSettings: Record<string, unknown>,
    appliedPresetIds: string[],
  ): void {
    switch (cmd.kind) {
      case 'switch_shell': {
        if (this.allowedShells.includes(cmd.data)) {
          try {
            localStorage.setItem(`${getStorageAppName()}${RUST_SHELL_STORAGE_SUFFIX}`, cmd.data);
          } catch {
            // Storage unavailable in restricted browser contexts.
          }
        }
        break;
      }
      case 'set_display_mode': {
        if (cmd.data === 'fullscreen') {
          postToCore({ type: 'requestFullscreen' });
        } else if (cmd.data === 'windowed') {
          exitFullscreenSync();
        }
        break;
      }
      case 'apply_preset': {
        appliedPresetIds.push(cmd.data);
        break;
      }
      case 'set_setting': {
        this.applySettingCommand(cmd.data.key, cmd.data.value, pendingSettings);
        break;
      }
      case 'toggle_stream': {
        const { kind, enabled } = cmd.data;
        if (kind === 'video' || kind === 'audio' || kind === 'microphone') {
          postToCore({ type: 'pipelineControl', pipeline: kind, enabled });
        } else if (kind === 'gamepad') {
          postToCore({ type: 'gamepadControl', enabled });
        } else if (kind === 'clipboard') {
          pendingSettings.clipboard_enabled = enabled;
        }
        break;
      }
      case 'set_recording': {
        void this.toggleRecording(cmd.data);
        break;
      }
      case 'set_input_ownership': {
        const captured = cmd.data === 'osd_captured' || cmd.data === 'hub';
        this.applyInputCapture(captured);
        break;
      }
      case 'wm_action':
        // Seamless multi-window actions apply only to desktop native clients.
        break;
      case 'disconnect': {
        postToCore({ type: 'pipelineControl', pipeline: 'video', enabled: false });
        postToCore({ type: 'pipelineControl', pipeline: 'audio', enabled: false });
        postToCore({ type: 'pipelineControl', pipeline: 'microphone', enabled: false });
        postToCore({ type: 'gamepadControl', enabled: false });
        this.bridge.pushEvent({ type: 'connection', status: 'disconnected' });
        this.bridge.pushEvent({
          type: 'toast',
          level: 'info',
          message: 'Session disconnected',
        });
        break;
      }
    }
  }

  private applySettingCommand(key: string, value: unknown, pendingSettings: Record<string, unknown>): void {
    switch (key) {
      case 'use_css_scaling':
        postToCore({ type: 'setUseCssScaling', value: value === true });
        return;
      case 'hidpi':
        postToCore({ type: 'setUseCssScaling', value: value !== true });
        return;
      case 'use_browser_cursors':
        postToCore({ type: 'setUseBrowserCursors', value: value === true });
        return;
      case 'raw_pointer_motion':
        postToCore({ type: 'setRawPointerMotion', value: value === true });
        return;
      case 'mac_cmd_as_ctrl':
        postToCore({ type: 'setMacCmdAsCtrl', value: value === true });
        return;
      case 'mac_ctrl_click_as_right_click':
        postToCore({ type: 'setMacCtrlClickAsRightClick', value: value === true });
        return;
      case 'mac_option_as_alt':
        postToCore({ type: 'setMacOptionAsAlt', value: value === true });
        return;
      case 'keyboard_keys_only':
        postToCore({ type: 'setKeyboardKeysOnly', value: value === true });
        return;
      case 'ime_preedit':
        postToCore({ type: 'setImePreedit', value });
        return;
      case 'media_artwork':
        postToCore({ type: 'setMediaArtwork', value: value === true });
        return;
      case 'media_keys':
        postToCore({ type: 'setMediaKeys', value: value === true });
        return;
      case 'anti_aliasing':
        postToCore({ type: 'setAntiAliasing', value: value === true });
        return;
      case 'scaleLocallyManual':
        postToCore({ type: 'setScaleLocally', value: value === true });
        return;
      case 'trackpad_speed':
      case 'input.trackpad_speed':
        postToCore({ type: 'setTrackpadSpeed', value: numberOr(value) ?? 1 });
        return;
      case 'touch_scroll':
      case 'input.touch_scroll':
        postToCore({ type: 'setTouchScroll', value: value === true });
        return;
      case 'trackpad_mode':
      case 'input.trackpad_mode':
        postToCore({ type: value === true ? 'touchinput:trackpad' : 'touchinput:touch' });
        return;
      case 'gamepad_rumble':
      case 'gamepad.rumble':
        postToCore({ type: 'setGamepadRumble', value: value === true });
        return;
      case 'audio.volume':
        postToCore({ type: 'setVolume', value: numberOr(value) ?? 100 });
        return;
      case 'audio.mute':
        postToCore({ type: 'setMute', value: value === true });
        return;
      case 'webcam_enabled':
        postToCore({ type: 'pipelineControl', pipeline: 'webcam', enabled: value === true });
        return;
      case 'stats_open':
      case 'statsOpen':
        postToCore({ type: 'statsOpen', open: value === true });
        return;
      case 'color_scheme':
      case 'theme':
      case 'telemetry.theme': {
        const scheme = value === 'light' || value === 'dark' ? value : value === true ? 'dark' : value === false ? 'light' : null;
        if (scheme) {
          try {
            localStorage.setItem('theme', scheme);
          } catch {
            // Storage unavailable.
          }
        }
        postToCore({ type: 'setColorScheme', value: scheme });
        return;
      }
      case 'mode':
      case 'transport':
      case 'enable_dual_mode':
      case 'telemetry.transport_switch': {
        const requested = oneOf(value, TRANSPORTS);
        const target: WasmTransportKind = requested ?? (this.transport === 'websockets' ? 'webrtc' : 'websockets');
        void switchStreamMode(target);
        return;
      }
      case 'gaming_mode':
      case 'input.gaming_mode': {
        if (document.fullscreenElement) {
          exitFullscreenSync();
        } else {
          postToCore({ type: 'requestGamingMode' });
        }
        return;
      }
      case 'show_virtual_keyboard':
      case 'showVirtualKeyboard':
      case 'input.keyboard_button': {
        if (this.isViewer && !this.viewerGrants.input) return;
        showVirtualKeyboard(document.getElementById('overlayInput'));
        return;
      }
      case 'request_file_upload':
      case 'requestFileUpload':
      case 'modal_action_upload':
      case 'files.upload': {
        window.dispatchEvent(new CustomEvent('requestFileUpload'));
        return;
      }
      case 'second_screen':
      case 'display.multi_display_add': {
        const opened = window.open(sessionPageURL('display2-right'), '_blank', 'resizable=yes,scrollbars=yes');
        if (opened) {
          try {
            opened.opener = null;
          } catch {
            // Already navigated away.
          }
        }
        return;
      }
      default:
        pendingSettings[key] = value;
    }
  }

  private mergePresetSettings(presetId: string, pendingSettings: Record<string, unknown>): void {
    const preset = this.presets.get(presetId);
    if (!preset) return;
    if (preset.video_bitrate_kbps !== undefined) pendingSettings.video_bitrate = preset.video_bitrate_kbps;
    if (preset.framerate !== undefined) pendingSettings.framerate = preset.framerate;
    if (preset.crf !== undefined) pendingSettings.video_crf = preset.crf;
    if (preset.encoder !== undefined) pendingSettings.encoder = preset.encoder;
    if (preset.use_paint_over_quality !== undefined) {
      pendingSettings.use_paint_over_quality = preset.use_paint_over_quality;
    }
    if (preset.ten_bit !== undefined) pendingSettings.video_10bit = preset.ten_bit;
    if (preset.chroma_444 !== undefined) pendingSettings.video_fullcolor = preset.chroma_444;
  }

  private async toggleRecording(enabled: boolean): Promise<void> {
    try {
      const resp = await fetch(`${getRoutePrefix()}/api/recording`, {
        method: enabled ? 'POST' : 'DELETE',
        headers: sessionAuthHeaders({ 'Content-Type': 'application/json' }),
        credentials: 'same-origin',
      });
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      if (this.disposed) return;
      this.bridge.pushEvent({ type: 'recording', active: enabled, available: true });
      this.bridge.pushEvent({
        type: 'toast',
        level: 'info',
        message: enabled ? 'Recording started' : 'Recording stopped',
      });
    } catch (err) {
      if (this.disposed) return;
      this.bridge.pushEvent({ type: 'recording', active: !enabled });
      this.bridge.pushEvent({
        type: 'toast',
        level: 'error',
        message: `Recording request failed: ${String(err)}`,
      });
    }
    this.scheduleFrame();
  }

  private syncInputCapture(): void {
    const captured = this.bridge.inputCaptured();
    this.applyInputCapture(captured);
  }

  private applyInputCapture(captured: boolean): void {
    if (captured === this.lastCaptured) return;
    this.lastCaptured = captured;
    this.canvas.style.pointerEvents = captured ? 'auto' : 'none';
    this.dashboardRoot.classList.toggle('allow-native-input', true);
    if (captured) {
      this.canvas.focus({ preventScroll: true });
    } else if (document.activeElement === this.canvas) {
      this.canvas.blur();
    }
    postToCore({ type: 'sidebarVisibilityChanged', isOpen: captured });
    this.onCaptureChange(captured);
  }
}
