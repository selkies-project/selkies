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
 * `toggleDashboard`, `fileUpload`, `clipboardContentUpdate`, `transportAdvice`,
 * `mediaPlayer`, `gamepadButtonUpdate`, `gamepadAxisUpdate`,
 * `audioDeviceSelected`, `toggleTouchGamepad`), `appsEvent` store updates, and
 * `selkies-stream-stats` updates, translating them into typed `WasmEvent`
 * payloads.
 *
 * Outbound (WASM to `selkies-web-core`): dispatches every `UiCommand` emitted
 * by the active Rust shell. User-gesture-gated actions (exiting fullscreen,
 * raising the virtual keyboard, triggering the file upload picker, downloading
 * files, and opening a `#display2` window) run synchronously inside the DOM
 * input callback that produced them.
 *
 * Zero-poll rendering: `requestAnimationFrame` is scheduled only when
 * `bridge.changed()` is true or `bridge.tick()` returns a near wakeup; delayed
 * wakeups (such as toast expiration) sleep on `setTimeout`, and settled idle
 * frames schedule neither.
 * @module
 */
import * as yaml from 'js-yaml';
import { listSessionFiles, request as fileManagerRequest } from '@/lib/session-files';
import {
  getLastAudioDevices,
  getLastClipboardContent,
  getLastServerSettings,
  getPrefixedKey,
  getRoutePrefix,
  getStorageAppName,
  isViewerUrlMode,
  onCoreMessage,
  serverSettingsOf,
} from '@/utils';
import {
  appsCatalog,
  appsSnapshot,
  jobFinished,
  jobForApp,
  sendAppsRequest,
  subscribeApps,
} from '../../../selkies-web-core/lib/app-commands.ts';
import { isPlayerState, trackPosition } from '../../../selkies-web-core/lib/media-player.ts';
import { switchStreamMode } from '../../../selkies-web-core/lib/mode-switch.ts';
import {
  errorMessage,
  errorName,
  fields,
  hasFields,
  isRecord,
  numberOr,
  oneOf,
  parseJson,
  stringOr,
} from '../../../selkies-web-core/lib/narrow.ts';
import { sessionPageURL, shareablePageURL } from '../../../selkies-web-core/lib/page-url.ts';
import { sessionAuthHeaders, withSessionToken } from '../../../selkies-web-core/lib/session-token.ts';
import { STATS_EVENT } from '../../../selkies-web-core/lib/stream-stats.ts';
import { NO_GRANTS, isViewerGrants, type ViewerGrants } from '../../../selkies-web-core/lib/viewer-grants.ts';
import { showVirtualKeyboard } from '../../../selkies-web-core/lib/virtual-keyboard.ts';
import type { CpuPicture, InterfacePicture } from './interface-picture';
import {
  RUST_SHELL_IDS,
  type RustShellId,
  type UiCommand,
  type WasmAppEntry,
  type WasmAppJobInfo,
  type WasmAudioDeviceEntry,
  type WasmDisplayMode,
  type WasmEvent,
  type WasmFileEntry,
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

/** Host element ID expected by `universalTouchGamepad`. */
const TOUCH_GAMEPAD_HOST_DIV_ID = 'touch-gamepad-host';

/** Prefixed localStorage keys for Rust UI overlay preferences. */
const PREF_ACTIVATOR_KEY = 'rust_ui_activator';
const PREF_ACTIVATOR_AUTO_HIDE_KEY = 'rust_ui_activator_auto_hide';
const PREF_STATS_OVERLAY_KEY = 'rust_ui_stats_overlay';
const PREF_TRANSLUCENCY_KEY = 'rust_ui_translucency';
const PREF_GAMEPAD_RUMBLE_KEY = 'gamepad_rumble';

/** Maximum delta time passed into `tick()` for a single animation step. */
const MAX_TICK_DT_MS = 100;
/** Threshold below which a scheduled wakeup stays on `requestAnimationFrame` instead of `setTimeout`. */
const RAF_WAKE_THRESHOLD_MS = 32;
/** Fetch timeout for remote or local proot-apps metadata catalogs. */
const APPS_CATALOG_TIMEOUT_MS = 10_000;
/** Fetch timeout for individual application icon assets. */
const APP_ICON_TIMEOUT_MS = 8_000;
/** Square pixel resolution for decoded RGBA8 application icons uploaded to GPU. */
const APP_ICON_SIZE = 48;
/** Maximum number of concurrent application icon fetch/decode operations. */
const MAX_CONCURRENT_ICON_LOADS = 6;

const ROLES = ['controller', 'collaborator', 'viewer'] as const;
const TRANSPORTS: readonly WasmTransportKind[] = ['websockets', 'webrtc'] as const;
const EXPLICIT_DIRECTIONS = ['up', 'down', 'left', 'right'] as const;

const PERSISTED_SERVER_SETTINGS: ReadonlySet<string> = new Set([
  'scaling_dpi',
  'video_bitrate',
  'framerate',
  'encoder',
  'rate_control_mode',
  'video_crf',
  'audio_bitrate',
  'webcam_encoder',
]);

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

/** One entry of the proot-apps metadata YAML catalog. */
interface CatalogApp {
  name: string;
  full_name: string;
  description: string;
  icon?: string;
  category?: string;
  disabled?: boolean;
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

/** Runtime guard validating one catalog app entry from `metadata.yml`. */
function isCatalogApp(entry: unknown): entry is CatalogApp {
  return hasFields(entry, {
    name: 'string',
    full_name: 'string',
    description: 'string',
    icon: ['string', 'undefined'],
    category: ['string', 'undefined'],
    disabled: ['boolean', 'undefined'],
  });
}

/** Loads an image blob via an `HTMLImageElement` fallback (used for SVG icons). */
function loadImageFromBlob(blob: Blob): Promise<HTMLImageElement> {
  return new Promise((resolve, reject) => {
    const objectUrl = URL.createObjectURL(blob);
    const img = new Image();
    img.decoding = 'async';
    img.onload = () => {
      URL.revokeObjectURL(objectUrl);
      resolve(img);
    };
    img.onerror = () => {
      URL.revokeObjectURL(objectUrl);
      reject(new Error('Image decode failed'));
    };
    img.src = objectUrl;
  });
}

/** Rounds a positive pixel dimension down to the nearest even integer. */
function roundDownToEven(value: number): number {
  const n = Math.floor(value);
  return n >= 2 ? n - (n % 2) : 2;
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

/** Safely reads a localStorage item, returning null when storage is unavailable. */
function safeGetStorage(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

/** Safely writes a localStorage item, ignoring quota or privacy restrictions. */
function safeSetStorage(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Storage unavailable in restricted browser contexts.
  }
}

/** Safely removes a localStorage item, ignoring privacy restrictions. */
function safeRemoveStorage(key: string): void {
  try {
    localStorage.removeItem(key);
  } catch {
    // Storage unavailable in restricted browser contexts.
  }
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
  const stored = safeGetStorage(`${getStorageAppName()}${RUST_SHELL_STORAGE_SUFFIX}`);
  const parsedStored = oneOf(stored, admitted);
  if (parsedStored) return parsedStored;
  const parsedServer = oneOf(serverDefault, admitted);
  if (parsedServer) return parsedServer;
  return admitted[0];
}

/**
 * Connects `WasmUiBridge` to `selkies-web-core`, driving the zero-poll render
 * scheduler, live telemetry/media/gamepad/files/apps/audio integration,
 * command dispatch, and `window.__selkiesUiAgent`.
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
  private lastStatsActive = false;
  private lastMediaPanelOpen = false;
  private lastStreamInfoSig = '';
  private disposed = false;

  private touchGamepadSetup = false;
  private touchGamepadVisible = false;
  private touchGamepadHost: HTMLDivElement | null = null;

  private audioDevicesLoaded = false;
  private audioInputs: WasmAudioDeviceEntry[] = [];
  private audioOutputs: WasmAudioDeviceEntry[] = [];
  private selectedAudioInput = '';
  private selectedAudioOutput = '';

  private filesCwd = '';
  private filesBrowsed = false;

  private appsCatalogEntries: CatalogApp[] = [];
  private appsCatalogUrl: string | null = null;
  private appsCatalogIconUrl: ((name: string) => string) | null = null;
  private appsCatalogLocal = true;
  private appsCatalogError: string | null = null;
  private appsCatalogFetching = false;
  private readonly uploadedIcons = new Set<string>();
  private readonly iconQueuedNames = new Set<string>();
  private readonly iconQueue: CatalogApp[] = [];
  private iconActiveLoads = 0;
  private iconCanvas: HTMLCanvasElement | null = null;
  private iconCtx: CanvasRenderingContext2D | null = null;

  private rafId: number | null = null;
  private wakeTimerId: ReturnType<typeof setTimeout> | null = null;
  private lastFrameAt: number | null = null;
  private wakeScheduledAt: number | null = null;

  private readonly unsubCoreMessage: () => void;
  private readonly unsubApps: () => void;
  private readonly handleStatsEvent = (): void => {
    this.syncStreamStats();
  };
  private readonly handleDeviceChange = (): void => {
    void this.enumerateAudioDevices();
  };

  /**
   * Starts listening to `selkies-web-core` events, restores persisted
   * preferences, seeds cached startup state, and exposes
   * `window.__selkiesUiAgent`.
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

    const cachedAudio = getLastAudioDevices();
    this.selectedAudioInput = cachedAudio.input ?? '';
    this.selectedAudioOutput = cachedAudio.output ?? '';

    this.unsubCoreMessage = onCoreMessage((message) => {
      this.handleCoreMessage(message);
    });
    this.unsubApps = subscribeApps(() => {
      this.pushAppsList();
    });
    window.addEventListener(STATS_EVENT, this.handleStatsEvent);
    navigator.mediaDevices?.addEventListener?.('devicechange', this.handleDeviceChange);

    window.__selkiesUiAgent = (cmd: string): string => {
      try {
        const reply = this.bridge.agentDispatch(cmd);
        this.drainCommands();
        this.syncInputCapture();
        this.syncOverlaySubscriptions();
        this.scheduleFrame();
        return reply;
      } catch (err) {
        console.error('[selkies-ui] runtime error:', err);
        return JSON.stringify({ reply: 'error', message: errorMessage(err) });
      }
    };

    this.seedInitialState();
    this.syncInputCapture();
    this.syncOverlaySubscriptions();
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
    try {
      const accepted = this.bridge.sendInput(input) !== 0;
      this.drainCommands();
      this.syncInputCapture();
      this.syncOverlaySubscriptions();
      this.scheduleFrame();
      return accepted;
    } catch (err) {
      console.error('[selkies-ui] runtime error:', err);
      return false;
    }
  }

  /**
   * Pushes a host event (such as a theme change) and schedules a redraw.
   * @param dark Whether dark appearance is active.
   */
  notifyTheme(dark: boolean): void {
    if (this.disposed) return;
    try {
      this.bridge.pushEvent({ type: 'theme', dark });
      this.scheduleFrame();
    } catch (err) {
      console.error('[selkies-ui] runtime error:', err);
    }
  }

  /**
   * Pushes a host display-mode transition (such as `fullscreenchange`) into
   * WASM so the active shell's display mode state stays accurate.
   * @param mode Active display presentation mode.
   */
  notifyDisplayMode(mode: WasmDisplayMode): void {
    if (this.disposed) return;
    try {
      this.bridge.pushEvent({ type: 'display_mode', mode });
      this.scheduleFrame();
    } catch (err) {
      console.error('[selkies-ui] runtime error:', err);
    }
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

  /** Tears down listeners, timers, subscriptions, and `window.__selkiesUiAgent`. */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.unsubCoreMessage();
    this.unsubApps();
    window.removeEventListener(STATS_EVENT, this.handleStatsEvent);
    navigator.mediaDevices?.removeEventListener?.('devicechange', this.handleDeviceChange);
    if (this.lastStatsActive) {
      this.lastStatsActive = false;
      postToCore({ type: 'statsOpen', open: false });
    }
    if (this.lastMediaPanelOpen) {
      this.lastMediaPanelOpen = false;
      postToCore({ type: 'mediaPanelOpen', open: false });
    }
    if (this.touchGamepadVisible && this.touchGamepadSetup) {
      postToCore({
        type: 'TOUCH_GAMEPAD_VISIBILITY',
        payload: { visible: false, targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID },
      });
    }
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
    this.restorePersistedPrefs();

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
    const cachedClipboard = getLastClipboardContent();
    if (cachedClipboard) {
      this.bridge.pushEvent({
        type: 'clipboard',
        text: cachedClipboard.text,
        truncated: cachedClipboard.truncated,
        secret: cachedClipboard.secret,
      });
    }
    this.syncStreamStats();
  }

  private restorePersistedPrefs(): void {
    const prefs: Extract<WasmEvent, { type: 'restore_prefs' }> = {
      type: 'restore_prefs',
      pelorus: window.__SELKIES_PELORUS__ === true,
    };

    const rawActivator = parseJson(safeGetStorage(getPrefixedKey(PREF_ACTIVATOR_KEY)));
    if (isRecord(rawActivator)) {
      const x = numberOr(rawActivator.x);
      const y = numberOr(rawActivator.y);
      const edge = stringOr(rawActivator.edge);
      if (x !== undefined) prefs.activator_x = x;
      if (y !== undefined) prefs.activator_y = y;
      if (edge) prefs.activator_edge = edge;
    }

    const rawAutoHide = safeGetStorage(getPrefixedKey(PREF_ACTIVATOR_AUTO_HIDE_KEY));
    if (rawAutoHide === 'true' || rawAutoHide === 'false') {
      prefs.activator_auto_hide = rawAutoHide === 'true';
    }

    const rawStats = parseJson(safeGetStorage(getPrefixedKey(PREF_STATS_OVERLAY_KEY)));
    if (isRecord(rawStats)) {
      const mode = numberOr(rawStats.mode);
      const x = numberOr(rawStats.x);
      const y = numberOr(rawStats.y);
      if (mode !== undefined) prefs.stats_mode = Math.max(0, Math.min(2, Math.round(mode)));
      if (x !== undefined) prefs.stats_x = x;
      if (y !== undefined) prefs.stats_y = y;
    }

    const rawTranslucency = safeGetStorage(getPrefixedKey(PREF_TRANSLUCENCY_KEY));
    if (rawTranslucency !== null) {
      const parsed = Number.parseInt(rawTranslucency, 10);
      if (Number.isFinite(parsed)) {
        prefs.translucency = Math.max(0, Math.min(100, parsed));
      }
    }

    const rawRumble = safeGetStorage(getPrefixedKey(PREF_GAMEPAD_RUMBLE_KEY));
    if (rawRumble === 'true' || rawRumble === 'false') {
      prefs.gamepad_rumble = rawRumble === 'true';
    }

    this.bridge.pushEvent(prefs);
  }

  private renderTick(now: number): void {
    if (this.disposed) return;
    try {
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
      this.syncOverlaySubscriptions();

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
    } catch (err) {
      console.error('[selkies-ui] runtime error:', err);
      this.lastFrameAt = null;
      this.wakeScheduledAt = null;
    }
  }

  private handleCoreMessage(message: Record<string, unknown>): void {
    if (this.disposed) return;
    try {
      this.handleCoreMessageInner(message);
    } catch (err) {
      console.error('[selkies-ui] runtime error:', err);
    }
  }

  private handleCoreMessageInner(message: Record<string, unknown>): void {
    const type = stringOr(message.type);
    if (!type) return;

    switch (type) {
      case 'serverSettings': {
        const payload = serverSettingsOf(message.payload);
        if (payload) {
          this.bridge.pushEvent({ type: 'server_settings', settings: payload });
          const nextCatalog = appsCatalog(payload, withSessionToken);
          if (this.appsCatalogUrl !== null && nextCatalog.metadata !== this.appsCatalogUrl) {
            void this.ensureAppsCatalog(true);
          } else if (this.appsCatalogEntries.length > 0 || this.appsCatalogError !== null) {
            this.pushAppsList();
          }
          this.scheduleFrame();
        }
        break;
      }
      case 'clientRoleUpdate': {
        const role = oneOf(message.role, ROLES) ?? 'viewer';
        this.isViewer = role === 'viewer';
        this.bridge.pushEvent({ type: 'role', role });
        if (this.isViewer && !this.viewerGrants.pad && this.touchGamepadVisible) {
          this.setTouchGamepadVisible(false);
        }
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
          if (this.isViewer && !message.pad && this.touchGamepadVisible) {
            this.setTouchGamepadVisible(false);
          }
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
        if (gamepad === false && this.touchGamepadVisible) {
          this.setTouchGamepadVisible(false);
        }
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
        this.syncOverlaySubscriptions();
        this.scheduleFrame();
        break;
      }
      case 'toggleTouchGamepad': {
        const next = !this.touchGamepadVisible;
        this.setTouchGamepadVisible(next);
        this.bridge.pushEvent({ type: 'restore_prefs', touch_gamepad: next });
        this.scheduleFrame();
        break;
      }
      case 'mediaPlayer': {
        if (message.player === null) {
          this.bridge.pushEvent({ type: 'media_player', player: null });
          this.syncOverlaySubscriptions();
          this.scheduleFrame();
        } else if (isPlayerState(message.player)) {
          const p = message.player;
          this.bridge.pushEvent({
            type: 'media_player',
            player: {
              id: p.id,
              state: p.state,
              title: p.title,
              artist: p.artist,
              album: p.album,
              can_next: p.canNext,
              can_previous: p.canPrevious,
              can_seek: p.canSeek,
              shuffle: p.shuffle,
              repeat: p.repeat,
              volume: p.volume,
              length_secs: p.length,
              position_secs: trackPosition(p),
            },
          });
          this.syncOverlaySubscriptions();
          this.scheduleFrame();
        }
        break;
      }
      case 'gamepadButtonUpdate': {
        const index = numberOr(message.gamepadIndex);
        const button = numberOr(message.buttonIndex);
        const value = numberOr(message.value);
        if (index !== undefined && button !== undefined && value !== undefined) {
          this.bridge.pushEvent({
            type: 'gamepad_button',
            index: Math.max(0, Math.round(index)),
            button: Math.max(0, Math.min(255, Math.round(button))),
            value,
          });
          this.scheduleFrame();
        }
        break;
      }
      case 'gamepadAxisUpdate': {
        const index = numberOr(message.gamepadIndex);
        const axis = numberOr(message.axisIndex);
        const value = numberOr(message.value);
        if (index !== undefined && axis !== undefined && value !== undefined) {
          this.bridge.pushEvent({
            type: 'gamepad_axis',
            index: Math.max(0, Math.round(index)),
            axis: Math.max(0, Math.min(255, Math.round(axis))),
            value,
          });
          this.scheduleFrame();
        }
        break;
      }
      case 'clipboardContentUpdate': {
        if (typeof message.text === 'string' || message.secret === true) {
          this.bridge.pushEvent({
            type: 'clipboard',
            text: stringOr(message.text) ?? '',
            truncated: message.truncated === true,
            secret: message.secret === true,
          });
          this.scheduleFrame();
        }
        break;
      }
      case 'audioDeviceSelected': {
        const deviceId = stringOr(message.deviceId);
        if (deviceId !== undefined) {
          if (message.context === 'input') {
            this.selectedAudioInput = deviceId;
          } else if (message.context === 'output') {
            this.selectedAudioOutput = deviceId;
          }
          if (this.audioDevicesLoaded) {
            this.pushAudioDevices();
          }
        }
        break;
      }
      case 'fileUpload': {
        this.handleFileUploadToast(message.payload);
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
      if (this.filesBrowsed) {
        void this.browseFiles(this.filesCwd);
      }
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

    if (info || client) {
      const backend = info?.backend ?? '';
      const capture = info?.capture ?? '';
      const zeroCopy = info?.zero_copy === true;
      const encoderName = info
        ? [info.encoder, info.codec ? info.codec.toUpperCase() : ''].filter(Boolean).join(' ')
        : '';
      const hardwareEncode = info?.hardware === true;
      const decoderName = client
        ? [client.decoder_evidence || client.decoder, client.decode_path].filter(Boolean).join(' · ')
        : '';
      const hardwareDecode = client?.decoder === 'hardware';
      const gpuName = info?.gpu || info?.render_gpu || '';
      const resolutionLabel = client?.resolution ?? '';
      const sig = `${backend}|${capture}|${String(zeroCopy)}|${encoderName}|${String(hardwareEncode)}|${decoderName}|${String(hardwareDecode)}|${gpuName}|${resolutionLabel}`;
      if (sig !== this.lastStreamInfoSig) {
        this.lastStreamInfoSig = sig;
        this.bridge.pushEvent({
          type: 'stream_info',
          backend,
          capture,
          zero_copy: zeroCopy,
          encoder_name: encoderName,
          hardware_encode: hardwareEncode,
          decoder_name: decoderName,
          hardware_decode: hardwareDecode,
          gpu_name: gpuName,
          resolution_label: resolutionLabel,
        });
      }
    }

    if (!latest && !client && !info) return;

    const sample = isRecord(latest) ? latest : {};
    const [resW, resH] = parseResolution(client?.resolution);
    const fps = numberOr(sample.fps) ?? numberOr(window.fps) ?? 0;
    const rttMs = numberOr(sample.rtt_ms) ?? numberOr(sample.rtt) ?? 0;
    const jitterMs =
      numberOr(sample.jitter_buffer_ms) ??
      numberOr(sample.audio_buffer_ms) ??
      numberOr(sample.jitter_ms) ??
      numberOr(sample.jitter) ??
      0;
    const decodeMs = numberOr(sample.decode_ms) ?? 0;
    const encodeMs = numberOr(sample.encode_ms);
    const pipeMs = numberOr(sample.pipeline_ms) ?? numberOr(sample.pipe_ms);
    const captureMs =
      numberOr(sample.capture_ms) ??
      (pipeMs !== undefined && encodeMs !== undefined ? Math.max(0, pipeMs - encodeMs) : undefined);
    const presentMs = numberOr(sample.present_ms);
    const mbps = numberOr(sample.video_mbps) ?? numberOr(sample.mbps);
    const videoBitrateKbps =
      numberOr(sample.video_bitrate_kbps) ?? (mbps !== undefined ? Math.round(mbps * 1000) : 0);
    const audioBitrateKbps = numberOr(sample.audio_bitrate_kbps) ?? 0;
    const packetLossPct =
      numberOr(sample.packet_loss_percent) ?? numberOr(sample.packet_loss_pct) ?? numberOr(sample.loss_pct) ?? 0;

    const cpuPct = numberOr(sample.cpu_percent) ?? numberOr(sample.cpu_pct);
    const gpuPct = numberOr(sample.gpu_percent) ?? numberOr(sample.gpu_pct);
    const memUsed = numberOr(sample.mem_used);
    const memTotal = numberOr(sample.mem_total);
    const memPct =
      numberOr(sample.mem_pct) ??
      (memUsed !== undefined && memTotal !== undefined && memTotal > 0
        ? Math.min(100, (100 * memUsed) / memTotal)
        : undefined);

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
      frames_dropped: Math.max(
        0,
        Math.round(
          numberOr(sample.frames_dropped) ??
            numberOr(sample.frames_not_shown) ??
            numberOr(sample.dropped_frames) ??
            0,
        ),
      ),
      freezes: Math.max(0, Math.round(numberOr(sample.freezes) ?? 0)),
      nacks: Math.max(0, Math.round(numberOr(sample.nacks) ?? numberOr(sample.keyframe_requests) ?? 0)),
      gpu_pct: gpuPct,
      cpu_pct: cpuPct,
      mem_pct: memPct,
    });
    this.scheduleFrame();
  }

  private drainCommands(): void {
    const commands = this.bridge.takeCommands();
    if (commands.length === 0) return;

    const pendingSettings: Record<string, unknown> = {};
    let hasExplicitSettings = false;
    const appliedPresetIds: string[] = [];
    const resolutionBatch: { manual?: boolean; width?: number; height?: number } = {};

    for (const cmd of commands) {
      if (cmd.kind === 'set_setting') {
        hasExplicitSettings = true;
      }
      this.executeCommand(cmd, pendingSettings, appliedPresetIds, resolutionBatch);
    }

    if (resolutionBatch.manual === false) {
      safeRemoveStorage(getPrefixedKey('manual_width'));
      safeRemoveStorage(getPrefixedKey('manual_height'));
      postToCore({ type: 'resetResolutionToWindow' });
    } else if (
      resolutionBatch.manual === true &&
      resolutionBatch.width !== undefined &&
      resolutionBatch.height !== undefined &&
      resolutionBatch.width > 0 &&
      resolutionBatch.height > 0
    ) {
      const evenW = roundDownToEven(resolutionBatch.width);
      const evenH = roundDownToEven(resolutionBatch.height);
      safeSetStorage(getPrefixedKey('manual_width'), String(evenW));
      safeSetStorage(getPrefixedKey('manual_height'), String(evenH));
      postToCore({ type: 'setManualResolution', width: evenW, height: evenH });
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
    resolutionBatch: { manual?: boolean; width?: number; height?: number },
  ): void {
    switch (cmd.kind) {
      case 'switch_shell': {
        if (this.allowedShells.includes(cmd.data)) {
          safeSetStorage(`${getStorageAppName()}${RUST_SHELL_STORAGE_SUFFIX}`, cmd.data);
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
        this.applySettingCommand(cmd.data.key, cmd.data.value, pendingSettings, resolutionBatch);
        break;
      }
      case 'toggle_stream': {
        const { kind, enabled } = cmd.data;
        if (kind === 'video' || kind === 'audio' || kind === 'microphone') {
          postToCore({ type: 'pipelineControl', pipeline: kind, enabled });
        } else if (kind === 'gamepad') {
          postToCore({ type: 'gamepadControl', enabled });
          if (!enabled && this.touchGamepadVisible) {
            this.setTouchGamepadVisible(false);
          }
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
        if (this.touchGamepadVisible) {
          this.setTouchGamepadVisible(false);
        }
        this.bridge.pushEvent({ type: 'connection', status: 'disconnected' });
        this.bridge.pushEvent({
          type: 'toast',
          level: 'info',
          message: 'Session disconnected',
        });
        break;
      }
      case 'media_control': {
        const payload: Record<string, unknown> = {
          type: 'mediaControl',
          action: cmd.data.action,
        };
        if (cmd.data.value !== undefined && cmd.data.value !== null) {
          payload.value = cmd.data.value;
        }
        postToCore(payload);
        break;
      }
      case 'launch_second_display': {
        this.launchSecondDisplay(cmd.data.direction);
        break;
      }
      case 'set_touch_gamepad': {
        this.setTouchGamepadVisible(cmd.data);
        break;
      }
      case 'set_gamepad_rumble': {
        safeSetStorage(getPrefixedKey(PREF_GAMEPAD_RUMBLE_KEY), String(cmd.data));
        postToCore({ type: 'setGamepadRumble', value: cmd.data });
        break;
      }
      case 'browse_files': {
        void this.browseFiles(cmd.data.path);
        break;
      }
      case 'download_file': {
        this.downloadFile(cmd.data.path);
        break;
      }
      case 'download_folder': {
        this.downloadFolder(cmd.data.path);
        break;
      }
      case 'create_folder': {
        void this.createFolder(cmd.data.path);
        break;
      }
      case 'upload_file': {
        window.dispatchEvent(new CustomEvent('requestFileUpload', { detail: { directory: this.filesCwd } }));
        break;
      }
      case 'upload_file_to': {
        const directory = cmd.data.directory.replace(/^\/+|\/+$/g, '');
        window.dispatchEvent(new CustomEvent('requestFileUpload', { detail: { directory } }));
        break;
      }
      case 'apps_action': {
        this.executeAppsAction(cmd.data.op, cmd.data.app, cmd.data.job_id);
        break;
      }
      case 'request_app_icons': {
        this.prioritizeAppIcons(cmd.data.names);
        break;
      }
      case 'copy_share_link': {
        this.copyShareLink(cmd.data.slot);
        break;
      }
      case 'select_audio_device': {
        if (cmd.data.kind === 'input') {
          this.selectedAudioInput = cmd.data.device_id;
        } else {
          this.selectedAudioOutput = cmd.data.device_id;
        }
        postToCore({
          type: 'audioDeviceSelected',
          context: cmd.data.kind,
          deviceId: cmd.data.device_id,
        });
        break;
      }
      case 'copy_clipboard_secret': {
        postToCore({ type: 'clipboardCopySecret' });
        break;
      }
      case 'set_clipboard_text': {
        postToCore({ type: 'clipboardUpdateFromUI', text: cmd.data });
        break;
      }
      case 'set_stats_overlay': {
        safeSetStorage(
          getPrefixedKey(PREF_STATS_OVERLAY_KEY),
          JSON.stringify({
            mode: cmd.data.mode,
            x: cmd.data.x_frac,
            y: cmd.data.y_frac,
          }),
        );
        this.syncOverlaySubscriptions();
        break;
      }
      case 'save_activator_position': {
        safeSetStorage(
          getPrefixedKey(PREF_ACTIVATOR_KEY),
          JSON.stringify({
            x: cmd.data.x_frac,
            y: cmd.data.y_frac,
            edge: cmd.data.edge,
          }),
        );
        break;
      }
    }
  }

  private applySettingCommand(
    key: string,
    value: unknown,
    pendingSettings: Record<string, unknown>,
    resolutionBatch: { manual?: boolean; width?: number; height?: number },
  ): void {
    switch (key) {
      case 'activator_auto_hide': {
        safeSetStorage(getPrefixedKey(PREF_ACTIVATOR_AUTO_HIDE_KEY), String(value === true));
        return;
      }
      case 'translucency': {
        const pct = numberOr(value);
        if (pct !== undefined) {
          safeSetStorage(getPrefixedKey(PREF_TRANSLUCENCY_KEY), String(Math.round(pct)));
        }
        return;
      }
      case 'resolution': {
        if (value === 'auto') {
          safeRemoveStorage(getPrefixedKey('manual_width'));
          safeRemoveStorage(getPrefixedKey('manual_height'));
          postToCore({ type: 'resetResolutionToWindow' });
        } else if (typeof value === 'string') {
          const [w, h] = parseResolution(value);
          if (w > 0 && h > 0) {
            const evenW = roundDownToEven(w);
            const evenH = roundDownToEven(h);
            safeSetStorage(getPrefixedKey('manual_width'), String(evenW));
            safeSetStorage(getPrefixedKey('manual_height'), String(evenH));
            postToCore({ type: 'setManualResolution', width: evenW, height: evenH });
          }
        }
        return;
      }
      case 'manual_resolution': {
        const flag = booleanOr(value);
        if (flag !== undefined) resolutionBatch.manual = flag;
        return;
      }
      case 'manual_width': {
        const width = numberOr(value);
        if (width !== undefined) resolutionBatch.width = width;
        return;
      }
      case 'manual_height': {
        const height = numberOr(value);
        if (height !== undefined) resolutionBatch.height = height;
        return;
      }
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
      case 'gamepad.rumble': {
        const enabled = value === true;
        safeSetStorage(getPrefixedKey(PREF_GAMEPAD_RUMBLE_KEY), String(enabled));
        postToCore({ type: 'setGamepadRumble', value: enabled });
        return;
      }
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
        const scheme =
          value === 'light' || value === 'dark'
            ? value
            : value === true
              ? 'dark'
              : value === false
                ? 'light'
                : null;
        if (scheme) {
          safeSetStorage('theme', scheme);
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
        this.launchSecondDisplay('auto');
        return;
      }
      default: {
        if (PERSISTED_SERVER_SETTINGS.has(key) && (typeof value === 'string' || typeof value === 'number')) {
          safeSetStorage(getPrefixedKey(key), String(value));
        }
        pendingSettings[key] = value;
      }
    }
  }

  private setTouchGamepadVisible(visible: boolean): void {
    this.touchGamepadVisible = visible;
    if (visible && !this.touchGamepadHost) {
      const existing = document.getElementById(TOUCH_GAMEPAD_HOST_DIV_ID);
      if (existing instanceof HTMLDivElement) {
        this.touchGamepadHost = existing;
      } else {
        const host = document.createElement('div');
        host.id = TOUCH_GAMEPAD_HOST_DIV_ID;
        document.body.appendChild(host);
        this.touchGamepadHost = host;
      }
    }
    if (visible && !this.touchGamepadSetup) {
      postToCore({
        type: 'TOUCH_GAMEPAD_SETUP',
        payload: { targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID, visible: true },
      });
      this.touchGamepadSetup = true;
    } else if (this.touchGamepadSetup) {
      postToCore({
        type: 'TOUCH_GAMEPAD_VISIBILITY',
        payload: { visible, targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID },
      });
    }
  }

  private openSecondDisplayWindow(direction: string, screen?: ScreenDetailed | null): boolean {
    const url = sessionPageURL(`display2-${direction}`);
    let features = 'resizable=yes,scrollbars=yes';
    if (screen) {
      features += `,left=${screen.availLeft},top=${screen.availTop},width=${screen.availWidth},height=${screen.availHeight}`;
    }
    const opened = window.open(url, '_blank', features);
    if (!opened) {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'warn',
        message: 'Second display window was blocked by the browser.',
      });
      this.scheduleFrame();
      return false;
    }
    try {
      opened.opener = null;
    } catch {
      // Already navigated away.
    }
    return true;
  }

  private launchSecondDisplay(direction: string): void {
    const explicit = oneOf(direction.trim().toLowerCase(), EXPLICIT_DIRECTIONS);
    if (explicit) {
      this.openSecondDisplayWindow(explicit);
      return;
    }
    if ('getScreenDetails' in window && typeof window.getScreenDetails === 'function') {
      void this.launchAutoSecondDisplay();
      return;
    }
    this.openSecondDisplayWindow('right');
  }

  private async launchAutoSecondDisplay(): Promise<void> {
    try {
      const details = await window.getScreenDetails();
      if (this.disposed) return;
      const current = details.currentScreen;
      const others = details.screens.filter((s) => s !== current);
      const found: Partial<Record<'up' | 'down' | 'left' | 'right', ScreenDetailed>> = {};
      for (const s of others) {
        if (!found.right && s.left >= current.left + current.width) found.right = s;
        if (!found.left && s.left + s.width <= current.left) found.left = s;
        if (!found.down && s.top >= current.top + current.height) found.down = s;
        if (!found.up && s.top + s.height <= current.top) found.up = s;
      }
      for (const side of EXPLICIT_DIRECTIONS) {
        const target = found[side];
        if (target) {
          this.openSecondDisplayWindow(side, target);
          return;
        }
      }
    } catch (err) {
      if (errorName(err) !== 'NotAllowedError') {
        console.error('Error querying Window Management API:', err);
      }
    }
    if (!this.disposed) {
      this.openSecondDisplayWindow('right');
    }
  }

  private async browseFiles(path: string): Promise<void> {
    const normalized = path.replace(/^\/+|\/+$/g, '');
    this.filesCwd = normalized;
    this.filesBrowsed = true;
    try {
      const items = await listSessionFiles(normalized);
      if (this.disposed) return;
      const entries: WasmFileEntry[] = items.map((item) => ({
        name: item.name,
        path: item.path,
        is_dir: item.is_dir,
        size: item.size,
        mtime: item.mtime,
      }));
      this.bridge.pushEvent({
        type: 'files_list',
        cwd: normalized,
        entries,
        error: null,
      });
    } catch (err) {
      if (this.disposed) return;
      this.bridge.pushEvent({
        type: 'files_list',
        cwd: normalized,
        entries: [],
        error: errorMessage(err),
      });
    }
    this.scheduleFrame();
  }

  private async createFolder(path: string): Promise<void> {
    const normalized = path.replace(/^\/+|\/+$/g, '');
    if (!normalized) return;
    const folderName = normalized.split('/').pop() ?? normalized;
    try {
      const url = new URL('api/file-manager/mkdir', window.location.href).href;
      await fileManagerRequest(url, { path: normalized });
      if (this.disposed) return;
      this.bridge.pushEvent({
        type: 'toast',
        level: 'success',
        message: `Created folder ${folderName}`,
      });
      await this.browseFiles(this.filesCwd);
    } catch (err) {
      if (this.disposed) return;
      this.bridge.pushEvent({
        type: 'toast',
        level: 'error',
        message: `Failed to create folder: ${errorMessage(err)}`,
      });
      this.scheduleFrame();
    }
  }

  private downloadFile(path: string): void {
    const segments = path
      .replace(/^\/+/, '')
      .split('/')
      .filter(Boolean)
      .map((seg) => encodeURIComponent(seg));
    if (segments.length === 0) return;
    const url = withSessionToken(['api/files', ...segments].join('/'));
    this.triggerDownload(url);
  }

  private downloadFolder(path: string): void {
    const normalized = path.replace(/^\/+|\/+$/g, '');
    const url = withSessionToken(`api/file-manager/zip?path=${encodeURIComponent(normalized)}`);
    this.triggerDownload(url);
  }

  private triggerDownload(url: string): void {
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = '';
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
  }

  private executeAppsAction(op: string, app?: string, jobId?: string): void {
    if (op === 'refresh' || op === 'list') {
      const commandEnabled = getLastServerSettings()?.command_enabled?.value === true;
      if (commandEnabled) {
        sendAppsRequest('list');
      }
      const needsRefetch = this.appsCatalogEntries.length === 0 || this.appsCatalogError !== null;
      void this.ensureAppsCatalog(needsRefetch);
      return;
    }
    if (op === 'launch' || op === 'install' || op === 'remove' || op === 'update') {
      if (app) sendAppsRequest(op, app);
      return;
    }
    if (op === 'cancel' || op === 'clear') {
      const parsedId = jobId !== undefined ? Number.parseInt(jobId, 10) : undefined;
      sendAppsRequest(op, undefined, parsedId !== undefined && Number.isFinite(parsedId) ? parsedId : undefined);
    }
  }

  private async ensureAppsCatalog(force: boolean): Promise<void> {
    const serverSettings = getLastServerSettings();
    const catalog = appsCatalog(serverSettings, withSessionToken);
    if (!force && this.appsCatalogUrl === catalog.metadata && this.appsCatalogEntries.length > 0) {
      this.pushAppsList();
      this.enqueueAppIcons(this.appsCatalogEntries);
      return;
    }
    if (this.appsCatalogFetching) return;
    this.appsCatalogFetching = true;
    try {
      const resp = await fetch(catalog.metadata, {
        credentials: catalog.local ? 'same-origin' : 'omit',
        headers: catalog.local ? sessionAuthHeaders() : undefined,
        signal: AbortSignal.timeout(APPS_CATALOG_TIMEOUT_MS),
      });
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      const text = await resp.text();
      const loaded: unknown = yaml.load(text);
      const listed = fields(loaded).include;
      const entries = Array.isArray(listed) ? listed.filter(isCatalogApp).filter((item) => !item.disabled) : [];
      if (this.disposed) return;
      if (this.appsCatalogUrl !== catalog.metadata) {
        this.uploadedIcons.clear();
        this.iconQueuedNames.clear();
        this.iconQueue.length = 0;
      }
      this.appsCatalogEntries = entries;
      this.appsCatalogUrl = catalog.metadata;
      this.appsCatalogIconUrl = catalog.icon;
      this.appsCatalogLocal = catalog.local;
      this.appsCatalogError = null;
    } catch (err) {
      console.warn('Failed to fetch apps catalog:', err);
      if (!this.disposed) {
        this.appsCatalogUrl = catalog.metadata;
        this.appsCatalogError = `Failed to load apps catalog: ${errorMessage(err)}`;
      }
    } finally {
      this.appsCatalogFetching = false;
    }
    if (!this.disposed) {
      this.pushAppsList();
      if (this.appsCatalogEntries.length > 0) {
        this.enqueueAppIcons(this.appsCatalogEntries);
      }
    }
  }

  private prioritizeAppIcons(names: readonly string[]): void {
    if (names.length === 0 || this.appsCatalogEntries.length === 0) return;
    const requested = new Set(names);
    const matching = this.appsCatalogEntries.filter((entry) => requested.has(entry.name));
    if (matching.length > 0) {
      this.enqueueAppIcons(matching, true);
    }
  }

  private enqueueAppIcons(entries: readonly CatalogApp[], prioritize = false): void {
    if (!this.appsCatalogIconUrl || entries.length === 0) return;
    for (const entry of entries) {
      if (!entry.icon) continue;
      if (this.uploadedIcons.has(entry.name) || this.iconQueuedNames.has(entry.name)) continue;
      this.iconQueuedNames.add(entry.name);
      if (prioritize) {
        this.iconQueue.unshift(entry);
      } else {
        this.iconQueue.push(entry);
      }
    }
    this.pumpIconQueue();
  }

  private pumpIconQueue(): void {
    while (!this.disposed && this.iconActiveLoads < MAX_CONCURRENT_ICON_LOADS && this.iconQueue.length > 0) {
      const entry = this.iconQueue.shift();
      if (!entry) break;
      this.iconActiveLoads += 1;
      void this.loadAndUploadAppIcon(entry).finally(() => {
        this.iconActiveLoads -= 1;
        this.pumpIconQueue();
      });
    }
  }

  private getIconCanvasCtx(): CanvasRenderingContext2D | null {
    if (!this.iconCanvas) {
      const canvas = document.createElement('canvas');
      canvas.width = APP_ICON_SIZE;
      canvas.height = APP_ICON_SIZE;
      this.iconCanvas = canvas;
      this.iconCtx = canvas.getContext('2d', { willReadFrequently: true });
    }
    return this.iconCtx;
  }

  private async loadAndUploadAppIcon(entry: CatalogApp): Promise<void> {
    if (this.disposed || !entry.icon || !this.appsCatalogIconUrl || this.uploadedIcons.has(entry.name)) {
      return;
    }
    const url = this.appsCatalogIconUrl(entry.icon);
    if (!url) return;

    try {
      const resp = await fetch(url, {
        credentials: this.appsCatalogLocal ? 'same-origin' : 'omit',
        headers: this.appsCatalogLocal ? sessionAuthHeaders() : undefined,
        mode: this.appsCatalogLocal ? 'same-origin' : 'cors',
        signal: AbortSignal.timeout(APP_ICON_TIMEOUT_MS),
      });
      if (!resp.ok || this.disposed) return;
      const blob = await resp.blob();
      if (this.disposed || blob.size === 0) return;

      const ctx = this.getIconCanvasCtx();
      if (!ctx) return;

      let bitmap: ImageBitmap | null = null;
      let source: CanvasImageSource;
      let srcW = 0;
      let srcH = 0;
      try {
        if (typeof createImageBitmap === 'function') {
          try {
            bitmap = await createImageBitmap(blob);
            source = bitmap;
            srcW = bitmap.width;
            srcH = bitmap.height;
          } catch {
            const img = await loadImageFromBlob(blob);
            source = img;
            srcW = img.naturalWidth || img.width;
            srcH = img.naturalHeight || img.height;
          }
        } else {
          const img = await loadImageFromBlob(blob);
          source = img;
          srcW = img.naturalWidth || img.width;
          srcH = img.naturalHeight || img.height;
        }
        if (this.disposed || srcW <= 0 || srcH <= 0) return;

        const scale = Math.min(APP_ICON_SIZE / srcW, APP_ICON_SIZE / srcH);
        const dw = Math.max(1, Math.round(srcW * scale));
        const dh = Math.max(1, Math.round(srcH * scale));
        const dx = Math.floor((APP_ICON_SIZE - dw) / 2);
        const dy = Math.floor((APP_ICON_SIZE - dh) / 2);

        ctx.clearRect(0, 0, APP_ICON_SIZE, APP_ICON_SIZE);
        ctx.drawImage(source, dx, dy, dw, dh);
        const imageData = ctx.getImageData(0, 0, APP_ICON_SIZE, APP_ICON_SIZE);
        const rgba = new Uint8Array(imageData.data.buffer, imageData.data.byteOffset, imageData.data.byteLength);
        const texId = this.bridge.uploadIcon(entry.name, APP_ICON_SIZE, APP_ICON_SIZE, rgba);
        if (texId > 0) {
          this.uploadedIcons.add(entry.name);
          this.scheduleFrame();
        }
      } finally {
        bitmap?.close();
      }
    } catch {
      // Fall back silently to the pure-Rust initial medallion on CORS/404/decode errors.
    }
  }

  private pushAppsList(): void {
    if (this.disposed) return;
    const snap = appsSnapshot();
    const installedSet = new Set(snap.installed ?? []);
    const commandEnabled = getLastServerSettings()?.command_enabled?.value === true;
    const entries: WasmAppEntry[] = [];
    const seen = new Set<string>();

    for (const item of this.appsCatalogEntries) {
      seen.add(item.name);
      const job = jobForApp(snap, item.name);
      const pending = job && !jobFinished(job) ? job : null;
      entries.push({
        name: item.name,
        full_name: item.full_name,
        description: item.description,
        category: item.category ?? '',
        icon: item.icon ?? '',
        installed: installedSet.has(item.name),
        running_job: pending ? String(pending.id) : null,
      });
    }

    for (const installedName of installedSet) {
      if (seen.has(installedName)) continue;
      const job = jobForApp(snap, installedName);
      const pending = job && !jobFinished(job) ? job : null;
      entries.push({
        name: installedName,
        full_name: installedName,
        description: '',
        category: '',
        icon: '',
        installed: true,
        running_job: pending ? String(pending.id) : null,
      });
    }

    const jobs: WasmAppJobInfo[] = snap.jobs.map((job) => ({
      id: job.id,
      app: job.app,
      op: job.op,
      state: job.state,
      phase: job.phase,
      progress: job.progress === null ? null : Math.max(0, Math.min(1, job.progress / 100)),
      code: job.code,
      lines: job.lines,
      current: job.current,
    }));

    this.bridge.pushEvent({
      type: 'apps_list',
      entries,
      jobs,
      error: this.appsCatalogError,
      command_enabled: commandEnabled,
    });
    this.scheduleFrame();
  }

  private copyShareLink(slot: string): void {
    const url = `${shareablePageURL()}#${slot}`;
    if (!navigator.clipboard || typeof navigator.clipboard.writeText !== 'function') {
      this.bridge.pushEvent({
        type: 'toast',
        level: 'error',
        message: 'Clipboard API unavailable',
      });
      this.scheduleFrame();
      return;
    }
    void navigator.clipboard.writeText(url).then(
      () => {
        if (this.disposed) return;
        this.bridge.pushEvent({
          type: 'toast',
          level: 'success',
          message: `Copied ${slot} link`,
        });
        this.scheduleFrame();
      },
      (err: unknown) => {
        if (this.disposed) return;
        this.bridge.pushEvent({
          type: 'toast',
          level: 'error',
          message: `Copy failed: ${errorMessage(err)}`,
        });
        this.scheduleFrame();
      },
    );
  }

  private async enumerateAudioDevices(): Promise<void> {
    if (!navigator.mediaDevices || typeof navigator.mediaDevices.enumerateDevices !== 'function') return;
    try {
      const devices = await navigator.mediaDevices.enumerateDevices();
      if (this.disposed) return;
      const inputs: WasmAudioDeviceEntry[] = [];
      const outputs: WasmAudioDeviceEntry[] = [];
      devices.forEach((device, idx) => {
        if (!device.deviceId) return;
        if (device.kind === 'audioinput') {
          inputs.push({ id: device.deviceId, label: device.label || `Microphone ${idx + 1}` });
        } else if (device.kind === 'audiooutput') {
          outputs.push({ id: device.deviceId, label: device.label || `Speaker ${idx + 1}` });
        }
      });
      this.audioInputs = inputs;
      this.audioOutputs = outputs;
      this.audioDevicesLoaded = true;
      this.pushAudioDevices();
    } catch {
      // Permission or device enumeration unavailable.
    }
  }

  private pushAudioDevices(): void {
    if (this.disposed) return;
    this.bridge.pushEvent({
      type: 'audio_devices',
      inputs: this.audioInputs,
      outputs: this.audioOutputs,
      selected_input: this.selectedAudioInput,
      selected_output: this.selectedAudioOutput,
    });
    this.scheduleFrame();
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

  private syncOverlaySubscriptions(): void {
    const statsActive = this.bridge.statsActive();
    if (statsActive !== this.lastStatsActive) {
      this.lastStatsActive = statsActive;
      postToCore({ type: 'statsOpen', open: statsActive });
      if (statsActive) {
        this.syncStreamStats();
      }
    }

    const mediaOpen = this.bridge.mediaPanelOpen();
    if (mediaOpen !== this.lastMediaPanelOpen) {
      this.lastMediaPanelOpen = mediaOpen;
      postToCore({ type: 'mediaPanelOpen', open: mediaOpen });
    }
  }

  private syncInputCapture(): void {
    this.applyInputCapture(this.bridge.inputCaptured());
  }

  private applyInputCapture(captured: boolean): void {
    if (captured === this.lastCaptured) return;
    this.lastCaptured = captured;
    // Always keep pointerEvents = 'none' so pass-through hits reach the live stream canvas directly.
    this.canvas.style.pointerEvents = 'none';
    this.dashboardRoot.classList.toggle('allow-native-input', true);
    if (captured) {
      const activeEl = document.activeElement;
      const textProxyFocused =
        activeEl instanceof HTMLInputElement && this.dashboardRoot.contains(activeEl);
      if (!textProxyFocused && !this.bridge.wantsTextInput()) {
        this.canvas.focus({ preventScroll: true });
      }
      if (!this.audioDevicesLoaded) {
        void this.enumerateAudioDevices();
      }
    } else if (document.activeElement === this.canvas) {
      this.canvas.blur();
    }
    postToCore({ type: 'sidebarVisibilityChanged', isOpen: captured });
    this.onCaptureChange(captured);
  }
}
