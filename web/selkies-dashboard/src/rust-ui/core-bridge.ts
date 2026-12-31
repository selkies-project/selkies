/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Joins the Rust interface with the page.
 *
 * What the page has comes in through `update`, the dashboard's own state
 * (`session.ts`), of which only what changed is told; the figures
 * (`figures.ts`), the applications (`apps.ts`), and what the core says that no
 * dashboard state holds come as they happen. What the interface asks for is
 * done in `run`, inside the DOM event that caused it, since leaving fullscreen,
 * raising the keyboard, picking files, and opening a window need the user's
 * own gesture.
 *
 * A frame is asked for only when the interface has something to draw or says
 * when it next will, so nothing runs while nothing changes.
 * @module
 */
import { copyText } from '@/lib/copy-text';
import { listSessionFiles, request as fileManagerRequest, trimSlashes } from '@/lib/session-files';
import { controlMedia } from '@/state/media-player';
import { t } from '@/i18n';
import {
  displayLimit,
  getLastClipboardContent,
  getPrefixedKey,
  getRoutePrefix,
  getStorageAppName,
  onCoreMessage,
} from '@/utils';
import { collectDiagnosticsBundle } from '../../../selkies-web-core/lib/diagnostics.ts';
import { trackPosition, type PlayerState } from '../../../selkies-web-core/lib/media-player.ts';
import { errorMessage, fields, isRecord, numberOr, oneOf, parseJson, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import { shareablePageURL } from '../../../selkies-web-core/lib/page-url.ts';
import { sessionAuthHeaders, withSessionToken } from '../../../selkies-web-core/lib/session-token.ts';
import { STATS_EVENT } from '../../../selkies-web-core/lib/stream-stats.ts';
import { AppsFeed } from './apps';
import { CoverFeed, showSentPicture } from './cover';
import { figureEvents, report } from './figures';
import type { CpuPicture, InterfacePicture } from './interface-picture';
import { applyPick, deviceOf, picksOf, restoreVolume, type Session } from './session';
import { lastSentPicture, pageTools, runPageTool } from './page-tools';
import {
  RUST_SHELL_IDS,
  type RustShellId,
  type UiCommand,
  type WasmDisplayMode,
  type WasmEvent,
  type WasmFileEntry,
  type WasmUiBridge,
  type WasmUiInput,
} from './wasm-bridge';

declare global {
  interface Window {
    __selkiesUiAgent?: (cmd: string) => string;
  }
}

/** Storage key suffix for persisting the active Rust UI shell per origin+path namespace. */
export const RUST_SHELL_STORAGE_SUFFIX = '_ui_rust_shell';

/** Prefixed localStorage keys for Rust UI overlay preferences. */
const PREF_ACTIVATOR_KEY = 'rust_ui_activator';
const PREF_ACTIVATOR_AUTO_HIDE_KEY = 'rust_ui_activator_auto_hide';
const PREF_HANDLE_TOLD_KEY = 'rust_ui_handle_told';
const PREF_STATS_OVERLAY_KEY = 'rust_ui_stats_overlay';
/** The dashboard's own names: whether the figures are over the stream, and how see-through the panels are, from 0 to 3. */
const STATS_STRIP_KEY = 'stats_strip';
const TRANSLUCENCY_KEY = 'bar_translucency';
/** How solid the panels are at each of those grades, in percent (`GRADES` in `look.rs`). */
const GRADES = [100, 88, 76, 64] as const;
const PREF_GAMEPAD_RUMBLE_KEY = 'gamepad_rumble';

/** Maximum delta time passed into `tick()` for a single animation step. */
const MAX_TICK_DT_MS = 100;
/** What the interface shows as soon as it is asked for, ahead of the page, which may not do it. */
const SHOWN_AHEAD = ['picks', 'theme', 'touch_gamepad', 'place_screen'] as const;
/** How long after the last of what was asked for the page's own state is shown, by when it has taken it. */
const SHOW_AGAIN_MS = 100;
/** How long the browser has to name the audio devices before it is asked for the leave to. */
const RELIST_MS = 200;
/** How often the position of a track that plays is told while its player is on the screen. */
const TRACK_MS = 1000;
/** How long the pointer rests before the track goes to where it was moved, and the least time between two volumes. */
const SEEK_MS = 250;
const VOLUME_MS = 80;
/** How long a slider of the player's stays where it was let go, by when the player has followed. */
const SETTLE_MS = 1000;

/** Threshold below which a scheduled wakeup stays on `requestAnimationFrame` instead of `setTimeout`. */
const RAF_WAKE_THRESHOLD_MS = 32;

/** Configuration passed when constructing `CoreBridge`. */
export interface CoreBridgeOptions {
  bridge: WasmUiBridge;
  canvas: HTMLCanvasElement;
  gpuPicture: InterfacePicture | null;
  cpuPicture: CpuPicture | null;
  allowedShells: readonly RustShellId[];
  /** Called as the interface takes the keyboard, and as it gives it back. */
  onCaptureChange: (captured: boolean) => void;
  /** Called as the interface opens, and as it shuts. */
  onOpenChange: (open: boolean) => void;
  /** Called whenever the interface may have changed what is written in. */
  onSettled: () => void;
}

/**
 * How much larger than usual the browser is set to show text, apart from its zoom.
 * @returns The scale, 1 as browsers come.
 */
function textScale(): number {
  const probe = document.createElement('span');
  probe.style.cssText = 'position:absolute;visibility:hidden;font:medium sans-serif';
  document.body.append(probe);
  const size = Number.parseFloat(getComputedStyle(probe).fontSize);
  probe.remove();
  return size > 0 ? size / 16 : 1;
}

/**
 * Gives the keyboard back to the session: to the stream's own input, where a client's input method
 * composes. With the focus on nothing the keys would still arrive, and none of what it composes.
 */
export function focusStream(): void {
  document.getElementById('overlayInput')?.focus({ preventScroll: true });
}

/** Posts a same-origin control message to `selkies-web-core`. */
function postToCore(message: Record<string, unknown>): void {
  window.postMessage(message, window.location.origin);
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

/** Joins the interface with the page. */
export class CoreBridge {
  private readonly bridge: WasmUiBridge;
  private readonly canvas: HTMLCanvasElement;
  private readonly gpuPicture: InterfacePicture | null;
  private readonly cpuPicture: CpuPicture | null;
  private readonly isGpu: boolean;
  private readonly allowedShells: readonly RustShellId[];
  private readonly onCaptureChange: (captured: boolean) => void;
  private readonly onOpenChange: (open: boolean) => void;
  private readonly onSettled: () => void;
  private readonly apps: AppsFeed;
  private readonly cover: CoverFeed;

  private session: Session | null = null;
  /** What was last told of each kind, so that what did not change is not told again. */
  private readonly told = new Map<string, string>();
  private lastCaptured = false;
  private lastOpen = false;
  /** What the user may have asked the device for: less motion, more contrast, less glass. */
  private readonly wishes = ['(prefers-reduced-motion: reduce)', '(prefers-contrast: more), (forced-colors: active)', '(prefers-reduced-transparency: reduce)']
    .map((query) => window.matchMedia(query));
  private lastStatsActive = false;
  private lastMediaPanelOpen = false;
  private filesCwd = '';
  /** Whether a folder was ever listed, which then follows the uploads. */
  private filesListed = false;
  /** The diagnostics as last collected, which are copied and saved as they were shown. */
  private diagnostics = '';
  private showAgainTimer: ReturnType<typeof setTimeout> | undefined;
  private trackTimer: ReturnType<typeof setInterval> | undefined;
  /** What the user moves of the player's: the value, how long it stands in for the player's own, and when it was last sent. */
  private readonly moved = new Map<'seek' | 'volume', { value: number; until: number; sent: number; timer: ReturnType<typeof setTimeout> }>();
  private disposed = false;

  private rafId: number | null = null;
  private wakeTimerId: ReturnType<typeof setTimeout> | null = null;
  private lastFrameAt: number | null = null;
  private wakeScheduledAt: number | null = null;

  private readonly unsubCoreMessage: () => void;
  private readonly listDevices = (): void => { this.session?.settings.relistAudioDevices(); };
  private readonly tellFigures = (): void => {
    figureEvents().forEach((event) => { this.tell(event); });
    this.tellConnection();
  };

  /**
   * Starts listening to the page, restores what the interface keeps, and
   * exposes `window.__selkiesUiAgent`.
   * @param options What it joins.
   */
  constructor(options: CoreBridgeOptions) {
    this.bridge = options.bridge;
    this.canvas = options.canvas;
    this.gpuPicture = options.gpuPicture;
    this.cpuPicture = options.cpuPicture;
    this.isGpu = options.gpuPicture !== null;
    this.allowedShells = options.allowedShells;
    this.onCaptureChange = options.onCaptureChange;
    this.onOpenChange = options.onOpenChange;
    this.onSettled = options.onSettled;
    this.apps = new AppsFeed(this.bridge, () => { this.scheduleFrame(); });
    this.cover = new CoverFeed(this.bridge, () => { this.scheduleFrame(); });

    this.unsubCoreMessage = onCoreMessage((message) => { this.hear(message); });
    window.addEventListener(STATS_EVENT, this.tellFigures);
    if ('mediaDevices' in navigator) navigator.mediaDevices.addEventListener('devicechange', this.listDevices);
    this.wishes.forEach((wish) => { wish.addEventListener('change', this.tellEase); });
    window.__selkiesUiAgent = (cmd: string): string => {
      const reply = this.bridge.agentDispatch(cmd);
      this.settle();
      return reply;
    };

    this.tellEase();
    this.restorePersistedPrefs();
    restoreVolume();
    const clipboard = getLastClipboardContent();
    if (clipboard) this.tell({ type: 'clipboard', ...clipboard });
    const picture = lastSentPicture();
    if (picture) void this.showSent(picture);
    this.tellFigures();
    this.settle();
  }

  /** Shows a picture that was put on the session's clipboard, beside what takes it out of sight. */
  private async showSent(picture: File): Promise<void> {
    await showSentPicture(this.bridge, picture);
    if (this.disposed) return;
    if (this.session) this.tell({ type: 'page_tools', tools: pageTools(this.session) });
    this.scheduleFrame();
  }

  /**
   * Takes the page's state as it is now and tells the interface what changed.
   * @param session The state.
   */
  update(session: Session): void {
    if (this.disposed) return;
    const { dashboard: d, settings: s, player } = session;
    const settingsChanged = this.session?.dashboard.serverSettings !== d.serverSettings;
    this.session = session;
    if (d.serverSettings) {
      this.tell({ type: 'server_settings', settings: d.serverSettings });
      if (settingsChanged) this.apps.settingsChanged();
    }
    this.tell({ type: 'role', role: d.isViewer ? 'viewer' : 'controller' });
    this.tell({ type: 'viewer_grants', input: d.viewerGrants.input, pad: d.viewerGrants.pad });
    this.tell({ type: 'transport', transport: s.isWebrtc ? 'webrtc' : 'websockets' });
    this.tell({ type: 'device', device: deviceOf(session) });
    this.tell({ type: 'picks', values: picksOf(session) });
    this.tell({ type: 'gaming_mode', active: d.isGamingMode });
    this.tell({ type: 'theme', dark: session.dark });
    this.tell({ type: 'place_screen', open: d.placements !== null });
    this.tell({ type: 'touch_gamepad', open: d.touchGamepad });
    this.tell({ type: 'page_tools', tools: pageTools(session) });
    this.tell({ type: 'page_notices', notices: session.notices.list });
    this.tellConnection();
    const most = displayLimit(d.serverSettings);
    this.tell({ type: 'screens', open: d.canAddScreen ? 1 : most, most });
    this.tell({
      type: 'audio_devices',
      inputs: s.audioInputDevices.map(({ deviceId, label }) => ({ id: deviceId, label })),
      outputs: s.audioOutputDevices.map(({ deviceId, label }) => ({ id: deviceId, label })),
      selected_input: s.selectedInputDeviceId,
      selected_output: s.selectedOutputDeviceId,
      error: s.audioDeviceError ?? '',
    });
    this.listOpenDevices();
    this.tell({ type: 'media_players', players: session.players.map(({ id, name }) => ({ id, label: name })) });
    this.tellPlayer(player);
    this.cover.show(player?.artwork ?? '');
    this.settle();
  }

  /** Tells the player as it is now, but for what the user has just moved. */
  private tellPlayer(player: PlayerState | null): void {
    const own = (what: 'seek' | 'volume'): number | undefined => {
      const held = this.moved.get(what);
      return held && performance.now() < held.until ? held.value : undefined;
    };
    this.tell({
      type: 'media_player',
      player: player && {
        id: player.id,
        picked: player.picked,
        state: player.state,
        title: player.title,
        artist: player.artist,
        album: player.album,
        can_next: player.canNext,
        can_previous: player.canPrevious,
        can_seek: player.canSeek,
        shuffle: player.shuffle,
        repeat: player.repeat,
        volume: player.volume === null ? null : own('volume') ?? player.volume,
        length_secs: player.length,
        position_secs: own('seek') ?? trackPosition(player),
      },
    });
    this.followTrack();
  }

  /** Tells the position again and again while a track plays on the screen, and at no other time. */
  private followTrack(): void {
    const player = this.session?.player;
    const plays = this.lastMediaPanelOpen && player?.state === 'playing' && player.length > 0;
    if (plays === (this.trackTimer !== undefined)) return;
    clearInterval(this.trackTimer);
    this.trackTimer = plays ? setInterval(() => { this.tellPlayer(this.session?.player ?? null); }, TRACK_MS) : undefined;
  }

  /**
   * Moves the track or the volume: the track once the pointer rests, since a player loads anew at each
   * place, the volume as it goes.
   */
  private move(what: 'seek' | 'volume', value: number): void {
    const now = performance.now();
    const before = this.moved.get(what);
    clearTimeout(before?.timer);
    const sent = before?.sent ?? 0;
    const held = { value, until: now + SETTLE_MS, sent, timer: setTimeout(() => {
      held.sent = performance.now();
      controlMedia(what, value);
      held.timer = setTimeout(() => { this.tellPlayer(this.session?.player ?? null); }, SETTLE_MS);
      held.until = performance.now() + SETTLE_MS;
    }, what === 'seek' ? SEEK_MS : Math.max(0, VOLUME_MS - (now - sent))) };
    this.moved.set(what, held);
  }

  /** Shows the page's own state again, and so takes back what was asked for and did not come about. */
  private readonly showAgain = (): void => {
    SHOWN_AHEAD.forEach((kind) => { this.told.delete(kind); });
    if (this.session) this.update(this.session);
  };

  /** Does so once nothing more is asked for and the page has taken what was. */
  private showAgainSoon(): void {
    clearTimeout(this.showAgainTimer);
    this.showAgainTimer = setTimeout(this.showAgain, SHOW_AGAIN_MS);
  }

  /** A stream is on once the core says so: a microphone may be refused, or be asked about for long. */
  private showStreams(): void {
    this.told.delete('picks');
    if (this.session) this.tell({ type: 'picks', values: picksOf(this.session) });
  }

  /**
   * Delivers one input from the DOM and does what comes of it, inside the
   * user's own gesture.
   * @param input The input.
   * @returns Whether the interface took it.
   */
  dispatchInput(input: WasmUiInput): boolean {
    if (this.disposed) return false;
    const accepted = this.bridge.sendInput(input) !== 0;
    this.settle();
    return accepted;
  }

  /**
   * Opens the interface by its chord, or shuts it.
   * @param keyboard Whether the chord leads the keyboard there and back.
   */
  toggle(keyboard: boolean): void {
    this.happen({ type: 'toggle_dashboard', keyboard });
    this.settle();
  }

  /**
   * Tells the interface that the page went to fullscreen or left it.
   * @param mode How the page is shown now.
   */
  notifyDisplayMode(mode: WasmDisplayMode): void {
    this.tell({ type: 'display_mode', mode });
    this.settle();
  }

  /**
   * Hands the interface the server's presets.
   * @param json The catalog as the server sent it.
   */
  setPresets(json: string): void {
    this.tell({ type: 'presets', json });
  }

  /** Tells the interface something it was not told before. */
  private tell(event: WasmEvent): void {
    if (this.disposed) return;
    const text = JSON.stringify(event);
    if (this.told.get(event.type) === text) return;
    this.told.set(event.type, text);
    this.bridge.pushEvent(event);
    this.scheduleFrame();
  }

  /** Tells the interface something that happened, which it is told every time. */
  private happen(event: WasmEvent): void {
    if (this.disposed) return;
    this.bridge.pushEvent(event);
    this.scheduleFrame();
  }

  /** Does what the interface asks for, and follows whether it has the keyboard, the figures, and the player on screen. */
  private settle(): void {
    if (this.disposed) return;
    this.bridge.takeCommands().forEach((command) => { this.run(command); });
    this.syncInputCapture();
    this.syncOverlaySubscriptions();
    this.onSettled();
    if (this.bridge.changed()) this.scheduleFrame();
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

  /** Stops listening and drawing. */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.unsubCoreMessage();
    this.apps.dispose();
    this.cover.dispose();
    window.removeEventListener(STATS_EVENT, this.tellFigures);
    if ('mediaDevices' in navigator) navigator.mediaDevices.removeEventListener('devicechange', this.listDevices);
    clearTimeout(this.showAgainTimer);
    clearInterval(this.trackTimer);
    this.moved.forEach(({ timer }) => { clearTimeout(timer); });
    this.wishes.forEach((wish) => { wish.removeEventListener('change', this.tellEase); });
    if (this.lastStatsActive) postToCore({ type: 'statsOpen', open: false });
    if (this.lastMediaPanelOpen) postToCore({ type: 'mediaPanelOpen', open: false });
    if (this.rafId !== null) cancelAnimationFrame(this.rafId);
    if (this.wakeTimerId !== null) clearTimeout(this.wakeTimerId);
    delete window.__selkiesUiAgent;
  }

  /** Says whether the server finds the connection poor, where the page is to show it. */
  private tellConnection(): void {
    const poor = window.stream_client?.connection === 'poor' && this.session?.dashboard.renderable.connectionIndicator === true;
    this.tell({ type: 'poor_connection', poor });
  }

  /** Says how the user asked the device to go easy on them. */
  private readonly tellEase = (): void => {
    const [still, contrast, solid] = this.wishes.map((wish) => wish.matches);
    this.tell({ type: 'ease', reduced_motion: still, text_scale: textScale(), more_contrast: contrast, less_glass: solid });
    this.scheduleFrame();
  };

  private restorePersistedPrefs(): void {
    const prefs: Extract<WasmEvent, { type: 'restore_prefs' }> = {
      type: 'restore_prefs',
      pelorus: window.__SELKIES_PELORUS__ === true,
      handle_told: safeGetStorage(getPrefixedKey(PREF_HANDLE_TOLD_KEY)) === 'true',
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
      const x = numberOr(rawStats.x);
      const y = numberOr(rawStats.y);
      if (x !== undefined) prefs.stats_x = x;
      if (y !== undefined) prefs.stats_y = y;
    }

    // How much of them shows is this interface's own, whether they do is every layout's.
    const full = isRecord(rawStats) && numberOr(rawStats.mode) === 2;
    prefs.stats_mode = safeGetStorage(getPrefixedKey(STATS_STRIP_KEY)) !== 'true' ? 0 : full ? 2 : 1;

    const grade = safeGetStorage(getPrefixedKey(TRANSLUCENCY_KEY));
    const solid = grade === null ? undefined : GRADES[Number(grade)];
    if (solid !== undefined) prefs.translucency = solid;

    const rawRumble = safeGetStorage(getPrefixedKey(PREF_GAMEPAD_RUMBLE_KEY));
    if (rawRumble !== null) prefs.gamepad_rumble = rawRumble === 'true';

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
      this.settle();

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

  /** Takes what the core says that the dashboard's state does not hold. */
  private hear(message: Record<string, unknown>): void {
    switch (message.type) {
      case 'fileDialogLimits': this.happen({ type: 'files_refused', refused: message.refused === true }); break;
      case 'toggleDashboard':
        this.toggle(message.keyboard === true);
        break;
      case 'gamepadButtonUpdate': {
        const [index, button, value] = [message.gamepadIndex, message.buttonIndex, message.value].map((n) => numberOr(n));
        if (index !== undefined && button !== undefined && value !== undefined) {
          this.happen({ type: 'gamepad_button', index, button, value });
        }
        break;
      }
      case 'gamepadAxisUpdate': {
        const [index, axis, value] = [message.gamepadIndex, message.axisIndex, message.value].map((n) => numberOr(n));
        if (index !== undefined && axis !== undefined && value !== undefined) {
          this.happen({ type: 'gamepad_axis', index, axis, value });
        }
        break;
      }
      case 'fileUpload':
        if (this.filesListed && fields(message.payload).status === 'end') void this.browseFiles(this.filesCwd);
        break;
      case 'clipboardContentUpdate':
        this.tell({
          type: 'clipboard',
          text: stringOr(message.text) ?? '',
          truncated: message.truncated === true,
          secret: message.secret === true,
        });
        break;
    }
  }

  /** Does one thing the interface asks for. */
  private run({ kind, data }: UiCommand): void {
    const session = this.session;
    const given = fields(data);
    const word = (key: string): string => stringOr(given[key]) ?? '';
    switch (kind) {
      case 'switch_shell': {
        const shell = oneOf(data, this.allowedShells);
        if (shell) safeSetStorage(`${getStorageAppName()}${RUST_SHELL_STORAGE_SUFFIX}`, shell);
        break;
      }
      case 'set_display_mode':
        if ((data === 'fullscreen') !== (document.fullscreenElement !== null)) session?.dashboard.toggleFullscreen();
        break;
      case 'set_setting':
        this.set(word('key'), given.value);
        if (word('key') === 'webcam_enabled') this.showStreams();
        else this.showAgainSoon();
        break;
      case 'toggle_stream':
        this.toggleStream(word('kind'), given.enabled === true);
        this.showStreams();
        break;
      case 'set_recording': void this.toggleRecording(data === true); break;
      case 'disconnect': {
        const d = session?.dashboard;
        if (d?.video) d.toggleVideo();
        if (d?.audio) d.toggleAudio();
        if (d?.microphone) d.toggleMicrophone();
        if (d?.gamepad) d.toggleGamepad();
        break;
      }
      case 'media_control': {
        const value = given.value;
        const action = word('action');
        if ((action === 'seek' || action === 'volume') && typeof value === 'number') {
          this.move(action, value);
          break;
        }
        controlMedia(action, typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean' ? value : undefined);
        break;
      }
      case 'launch_second_display': {
        const d = session?.dashboard;
        const side = oneOf(given.direction, ['up', 'down', 'left', 'right'] as const);
        if (side) {
          // A window the browser refused leaves the question open, for another try.
          if (d && !d.launchWindow(side, d.placements?.[side])) this.showAgainSoon();
        } else if (d) {
          // The interface shut its own question, which the page still has open.
          d.dismissPlacements();
          void d.addScreen().then(() => { this.showAgainSoon(); });
        }
        break;
      }
      case 'set_touch_gamepad':
        if (session && session.dashboard.touchGamepad !== data) session.dashboard.toggleTouchGamepad();
        this.showAgainSoon();
        break;
      case 'set_gamepad_rumble': postToCore({ type: 'setGamepadRumble', value: data === true }); break;
      case 'browse_files': void this.browseFiles(word('path')); break;
      case 'download_file': this.downloadFile(word('path')); break;
      case 'download_folder': this.downloadFolder(word('path')); break;
      case 'create_folder': void this.createFolder(word('path')); break;
      case 'upload_file_to': {
        const directory = trimSlashes(word('directory'));
        window.dispatchEvent(new CustomEvent('requestFileUpload', { detail: { directory } }));
        break;
      }
      case 'apps_action': this.apps.act(word('op'), stringOr(given.app), stringOr(given.job_id)); break;
      case 'request_app_icons':
        if (Array.isArray(given.names)) this.apps.wantIcons(given.names.filter((name): name is string => typeof name === 'string'));
        break;
      case 'copy_share_link':
        this.copy(`${shareablePageURL()}#${word('slot')}`);
        break;
      case 'use_page_notice': this.session?.notices.use(stringOr(data) ?? ''); break;
      case 'other_page_notice': this.session?.notices.other(stringOr(data) ?? ''); break;
      case 'close_page_notice': this.session?.notices.close(stringOr(data) ?? ''); break;
      case 'page_tool':
        if (!session) break;
        runPageTool(session, stringOr(data) ?? '', (picture) => { void this.showSent(picture); });
        this.tell({ type: 'page_tools', tools: pageTools(session) });
        break;
      case 'copy_text': this.copy(stringOr(data) ?? ''); break;
      case 'diagnostics': this.handDiagnostics(stringOr(data) ?? ''); break;
      case 'select_audio_device':
        session?.settings.selectAudioDevice(given.kind === 'input' ? 'input' : 'output', word('device_id'));
        break;
      case 'refresh_video': postToCore({ type: 'requestKeyframe' }); break;
      case 'machine': postToCore({ type: 'machineButton', value: data }); break;
      case 'copy_clipboard_secret': postToCore({ type: 'clipboardCopySecret' }); break;
      case 'set_clipboard_text': postToCore({ type: 'clipboardUpdateFromUI', text: data }); break;
      case 'set_stats_overlay':
        safeSetStorage(getPrefixedKey(PREF_STATS_OVERLAY_KEY), JSON.stringify({ mode: given.mode, x: given.x_frac, y: given.y_frac }));
        session?.dashboard.setStatsOpen(given.mode !== 0);
        break;
      case 'allow_file_prompts': postToCore({ type: 'fileDialogsAllow' }); break;
      case 'handle_told': safeSetStorage(getPrefixedKey(PREF_HANDLE_TOLD_KEY), 'true'); break;
      case 'save_activator_position':
        safeSetStorage(getPrefixedKey(PREF_ACTIVATOR_KEY), JSON.stringify({ x: given.x_frac, y: given.y_frac, edge: given.edge }));
        break;
    }
  }

  /** The size the interface is asking for, whose parts come one by one. */
  private readonly size = { width: 0, height: 0 };

  /** Gives a setting its value. */
  private set(key: string, value: unknown): void {
    const session = this.session;
    if (!session) return;
    switch (key) {
      case 'manual_width': this.size.width = numberOr(value) ?? 0; break;
      case 'manual_height': this.size.height = numberOr(value) ?? 0; break;
      case 'manual_resolution':
        if (value === true) session.settings.choosePreset(`${this.size.width}x${this.size.height}`);
        else session.settings.resetResolution();
        break;
      case 'activator_auto_hide': safeSetStorage(getPrefixedKey(PREF_ACTIVATOR_AUTO_HIDE_KEY), String(value === true)); break;
      case 'translucency': session.setTranslucency(([1, 2, 3] as const).find((grade) => GRADES[grade] === value) ?? 0); break;
      default:
        if (!applyPick(session, key, value)) postToCore({ type: 'settings', settings: { [key]: value } });
        // A switch of the clipboard's is in no state of the dashboard's that would have this told.
        this.tell({ type: 'page_tools', tools: pageTools(session) });
    }
  }

  /** Turns a stream on or off, unless it already is. */
  private toggleStream(kind: string, enabled: boolean): void {
    const d = this.session?.dashboard;
    if (!d) return;
    if (kind === 'video' && d.video !== enabled) d.toggleVideo();
    else if (kind === 'audio' && d.audio !== enabled) d.toggleAudio();
    else if (kind === 'microphone' && d.microphone !== enabled) d.toggleMicrophone();
    else if (kind === 'gamepad' && d.gamepad !== enabled) d.toggleGamepad();
  }

  /** Puts text on this device's clipboard, and says so. */
  private copy(text: string): void {
    void copyText(text, '', t('notifications.copyFailedError')).then((copied) => {
      if (copied) this.happen({ type: 'toast', level: 'success', message: t('sections.stats.diagnosticsCopied') });
    });
  }

  /**
   * Collects the diagnostics, copies or saves what was collected, or copies the stream's report. They are collected
   * before they are asked for, as a browser takes a copy only right after the press.
   */
  private handDiagnostics(what: string): void {
    if (what === 'collect') {
      void this.collectDiagnostics();
      return;
    }
    if (what === 'report') {
      this.copy(report());
      return;
    }
    if (what === 'copy') {
      this.copy(this.diagnostics);
      return;
    }
    const url = URL.createObjectURL(new Blob([this.diagnostics], { type: 'application/json' }));
    this.triggerDownload(url, `selkies-diagnostics-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
    setTimeout(() => { URL.revokeObjectURL(url); }, 60_000);
  }

  /** Collects what the server, the browser, and the interface say of the session, and has it shown. */
  private async collectDiagnostics(): Promise<void> {
    const collected = await collectDiagnosticsBundle();
    this.diagnostics = JSON.stringify({ ...collected, interface: parseJson(this.bridge.diagnostics()) }, null, 2);
    this.happen({ type: 'diagnostics', text: this.diagnostics });
  }

  private async browseFiles(path: string): Promise<void> {
    const normalized = trimSlashes(path);
    this.filesCwd = normalized;
    this.filesListed = true;
    try {
      const items = await listSessionFiles(normalized);
      // Another folder may have been opened meanwhile.
      if (this.disposed || this.filesCwd !== normalized) return;
      const entries: WasmFileEntry[] = items.map((item) => ({
        name: item.name,
        path: item.path,
        is_dir: item.is_dir,
        size: item.size,
        mtime: item.mtime,
      }));
      this.happen({
        type: 'files_list',
        cwd: normalized,
        entries,
        error: null,
      });
    } catch (err) {
      if (this.disposed || this.filesCwd !== normalized) return;
      this.happen({
        type: 'files_list',
        cwd: normalized,
        entries: [],
        error: errorMessage(err),
      });
    }
    this.scheduleFrame();
  }

  private async createFolder(path: string): Promise<void> {
    const normalized = trimSlashes(path);
    if (!normalized) return;
    const folderName = normalized.split('/').pop() ?? normalized;
    try {
      const url = new URL('api/file-manager/mkdir', window.location.href).href;
      await fileManagerRequest(url, { path: normalized });
      if (this.disposed) return;
      this.happen({
        type: 'toast',
        level: 'success',
        message: t('files.folderCreated', { name: folderName }),
      });
      await this.browseFiles(this.filesCwd);
    } catch (err) {
      if (this.disposed) return;
      this.happen({
        type: 'toast',
        level: 'error',
        message: t('files.folderCreateFailed', { error: errorMessage(err) }),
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
    const normalized = trimSlashes(path);
    const url = withSessionToken(`api/file-manager/zip?path=${encodeURIComponent(normalized)}`);
    this.triggerDownload(url);
  }

  private triggerDownload(url: string, name = ''): void {
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = name;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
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
      this.happen({ type: 'recording', active: enabled, available: true });
      this.happen({
        type: 'toast',
        level: 'info',
        message: enabled ? 'Recording started' : 'Recording stopped',
      });
    } catch (err) {
      if (this.disposed) return;
      this.happen({ type: 'recording', active: !enabled });
      this.happen({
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
        this.tellFigures();
      }
    }

    const mediaOpen = this.bridge.mediaPanelOpen();
    if (mediaOpen !== this.lastMediaPanelOpen) {
      this.lastMediaPanelOpen = mediaOpen;
      this.tellPlayer(this.session?.player ?? null);
      postToCore({ type: 'mediaPanelOpen', open: mediaOpen });
    }
  }

  /** Which list of audio devices is open. */
  private openDevices: 'input' | 'output' | null = null;
  /** Whether the browser was asked for the leave to name them since it opened. */
  private askedForNames = false;

  /**
   * Has the audio devices listed as one of their lists is opened and holds
   * none, which merely opening the interface must not ask the browser for.
   * @param shows Whether the control of an id is there.
   */
  followDeviceLists(shows: (id: string) => boolean): void {
    const open = (['input', 'output'] as const).find((kind) => shows(`set:audio_${kind}:`)) ?? null;
    if (open === this.openDevices) return;
    this.openDevices = open;
    this.askedForNames = false;
    if (!open || !this.session?.settings.audioDeviceError) {
      this.listOpenDevices();
      return;
    }
    // The leave may have been given since it was refused; else it is asked for once more.
    this.session.settings.relistAudioDevices();
    setTimeout(() => { if (this.openDevices === open && this.session?.settings.audioDeviceError) this.askForNames(); }, RELIST_MS);
  }

  /** Lists the devices for the list that is open; where the browser names no speakers without the microphone's leave, opening the list asks for it, once. */
  private listOpenDevices(): void {
    const settings = this.session?.settings;
    if (!this.openDevices || !settings) return;
    if (settings.audioOutputsUnnamed) this.askForNames();
    else settings.ensureAudioDevices();
  }

  private askForNames(): void {
    if (this.askedForNames) return;
    this.askedForNames = true;
    this.session?.settings.askForAudioOutputs();
  }

  private syncInputCapture(): void {
    const open = this.bridge.isOpen();
    if (open !== this.lastOpen) {
      this.lastOpen = open;
      if (open) this.session?.settings.relistAudioDevices();
      this.session?.dashboard.reportChromeOpen(open);
      this.onOpenChange(open);
    }
    const captured = this.bridge.inputCaptured();
    if (captured === this.lastCaptured) return;
    this.lastCaptured = captured;
    if (captured && !this.bridge.wantsTextInput()) this.canvas.focus({ preventScroll: true });
    // The element a screen reader knows a control by, or the field over one, may have it as well as the canvas.
    else if (!captured && this.canvas.parentElement?.contains(document.activeElement)) focusStream();
    this.onCaptureChange(captured);
  }
}
