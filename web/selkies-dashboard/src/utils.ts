/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Selkies-specific utilities shared by the dashboard's panels and layouts.
 *
 * Storage keys: every localStorage key is prefixed with the storage namespace
 * the streaming cores derive from the page URL (`lib/util.ts`), and the
 * per-display settings gain a `_displayN` suffix on another display than the primary,
 * selected by the `#displayN` URL hash, and the scaling picks name the screen
 * the window is on (`lib/screen-scaling.ts`). The route prefix is the cores'
 * derivation too, so the dashboard and both cores agree on all of them.
 *
 * Core state cache: the core broadcasts `serverSettings` once per connection
 * and `clipboardContentUpdate`, `effectiveCursorState`, and
 * `audioDeviceSelected` only when something changes, but a panel mounts when
 * its menu or section opens, after those messages. The latest of each is
 * cached at module scope so a late mount can seed its state synchronously;
 * the panels' own listeners still pick up later messages.
 * @module
 */

import { getRoutePrefix, getStorageAppName, isMobileClient, isMacDesktop, isDisplayId, selectedDisplayId } from "../../selkies-web-core/lib/util.ts";
import { queryDisplayId, queryViewOnly, urlFragmentKeyword } from "../../selkies-web-core/lib/page-url.ts";
import { hardwareKeyboard } from "../../selkies-web-core/lib/hardware-keyboard.ts";
import type { ServerSettingEntry } from "../../selkies-web-core/lib/conditional-settings.ts";
import { isRecord } from "../../selkies-web-core/lib/narrow.ts";
import { screenScopedKey } from "../../selkies-web-core/lib/screen-scaling.ts";
import { storeItem } from "../../selkies-web-core/lib/page-storage.ts";

export { isMobileClient, hardwareKeyboard, getRoutePrefix, getStorageAppName, storeItem };

/**
 * Union of both streaming cores' `PER_DISPLAY_SETTINGS` lists so the
 * dashboard and whichever core is running agree on which keys get the
 * `_displayN` suffix. The websockets core alone owns `jpeg_quality` and
 * `paint_over_jpeg_quality` (jpeg is websockets framing); a key the running
 * core ignores is inert, while a missing one would make the secondary display
 * write the primary's key.
 */
const PER_DISPLAY_SETTINGS = [
  'framerate', 'video_crf', 'video_fullcolor', 'video_10bit',
  'video_streaming_mode', 'jpeg_quality', 'paint_over_jpeg_quality', 'use_cpu', 'cpu_encode_threading',
  'video_paintover_crf', 'video_paintover_burst_frames', 'use_paint_over_quality', 'video_lossless_still',
  'manual_resolution', 'manual_width', 'manual_height',
  'encoder', 'scaleLocallyManual', 'use_browser_cursors', 'rate_control_mode',
  'video_bitrate', 'force_aligned_resolution', 'scaling_dpi',
];

const urlHash = typeof window !== 'undefined' ? urlFragmentKeyword() : '';
const hashDisplay = /^#display((?:[1-9]\d+|[2-9]))/.exec(urlHash);
const queryDisplay = typeof window !== 'undefined' ? queryDisplayId() : null;
const storedDisplay = urlHash === '' ? selectedDisplayId() : null;
/** Which display this page streams; the core's `displayChanged` message updates it in place. */
export let displayId: string =
  hashDisplay ? `display${hashDisplay[1]}`
    : queryDisplay ?? (storedDisplay && isDisplayId(storedDisplay) ? storedDisplay : 'primary');
export let isSecondaryDisplay = displayId !== 'primary';

/** Updates the display-scoped storage keys and visibility flags after an in-place switch. */
function setPageDisplayId(next: string): void {
  if (!isDisplayId(next)) return;
  displayId = next;
  isSecondaryDisplay = next !== 'primary';
}

/**
 * Viewer-designated URL modes, known before the server answers with a role.
 * The control UI keys off this for its first render so a shared viewer never
 * sees controls it cannot use in the gap before `clientRoleUpdate` arrives.
 */
export const isViewerUrlMode =
  urlHash.toLowerCase().startsWith('#shared') || /^#player[234]$/.test(urlHash.toLowerCase())
  || (typeof window !== 'undefined' && queryViewOnly());

/** Whether the page is a `?view=1` share link, which keeps a display-only dashboard. */
export const isViewOnlyShare = typeof window !== 'undefined' && queryViewOnly();

const storageAppName = getStorageAppName();

/**
 * The localStorage key for a setting on this display, and for the scaling
 * picks on the screen the window is on now (`screenScopedKey`).
 */
export function getPrefixedKey(key: string): string {
  const prefixedKey = `${storageAppName}_${key}`;
  return screenScopedKey(key, (displayId !== 'primary' && PER_DISPLAY_SETTINGS.includes(key))
    ? `${prefixedKey}_${displayId}` : prefixedKey);
}

/** Reads a stored boolean, `fallback` where nothing is stored. */
export function storedBool(key: string, fallback: boolean): boolean {
  const saved = localStorage.getItem(getPrefixedKey(key));
  return saved !== null ? saved === 'true' : fallback;
}

/** The server's description of one setting in the `serverSettings` payload. */
export type ServerSetting = ServerSettingEntry;

/** The `serverSettings` payload: each setting's entry by name. */
export type ServerSettings = Record<string, ServerSettingEntry>;

/** A document printed in the session, as the core hands it over: a blob URL. */
export interface PrintJob { name: string; url: string }

/** The server clipboard preview; a secret arrives as the flag alone, never its text. */
export interface ClipboardPreview { text: string; truncated: boolean; secret: boolean }

/** A message the core posts to the page's window (or the page to itself): an object with a `type`. */
export type CoreMessage = Record<string, unknown>;

/**
 * The server settings a core message carries.
 * @param payload The message's `payload`.
 * @returns The settings, each entry an object, or null where the payload is none.
 */
export function serverSettingsOf(payload: unknown): ServerSettings | null {
  return isServerSettings(payload) ? payload : null;
}

/** Whether a payload is server settings: an object of setting entries, each an object. */
function isServerSettings(payload: unknown): payload is ServerSettings {
  return isRecord(payload) && Object.values(payload).every((entry: unknown): boolean => isRecord(entry));
}

/**
 * Hands `handler` every message the core posts to this window: from this
 * origin, and an object, which is what every message of the core's is. Until
 * the dashboard has mounted, first the last of each type posted before: the
 * core runs ahead of this bundle, and says some things once.
 * @returns The unsubscribe, for an effect's cleanup.
 */
export function onCoreMessage(handler: (message: CoreMessage) => void): () => void {
  const listener = (event: MessageEvent<CoreMessage | null>) => {
    if (event.origin !== window.location.origin) return;
    const message = event.data;
    if (typeof message === 'object' && message !== null) handler(message);
  };
  for (const early of window.__SELKIES_EARLY__?.values() ?? []) if (isRecord(early)) handler(early);
  window.addEventListener('message', listener);
  return () => window.removeEventListener('message', listener);
}

let lastServerSettings: ServerSettings | null = null;
let lastClipboardContent: ClipboardPreview | null = null;
let lastDisplays: readonly string[] = [];
let printJobs: PrintJob[] = [];
let lastEffectiveCursorState: boolean | null = null;
let lastAudioRaw: boolean | null = null;
const lastAudioDevices: { input: string | null; output: string | null } = { input: null, output: null };
if (typeof window !== 'undefined') {
  onCoreMessage((message) => {
    if (message.type === 'serverSettings') {
      lastServerSettings = serverSettingsOf(message.payload);
    } else if (message.type === 'displayChanged' && typeof message.displayId === 'string') {
      // Before any panel reads what is stored for the display.
      setPageDisplayId(message.displayId);
    } else if (message.type === 'displaysUpdate') {
      lastDisplays = displaysOf(message.displays);
    } else if (message.type === 'clipboardContentUpdate' && typeof message.text === 'string') {
      lastClipboardContent = { text: message.text, truncated: message.truncated === true,
        secret: message.secret === true };
    } else if (message.type === 'effectiveCursorState' && typeof message.value === 'boolean') {
      lastEffectiveCursorState = message.value;
    } else if (message.type === 'audioCodingUpdate') {
      lastAudioRaw = typeof message.pcm === 'boolean' ? message.pcm : null;
    } else if (message.type === 'audioDeviceSelected' && message.deviceId) {
      if (message.context === 'input') lastAudioDevices.input = String(message.deviceId);
      else if (message.context === 'output') lastAudioDevices.output = String(message.deviceId);
    } else if (message.type === 'printDocument' && typeof message.url === 'string') {
      printJobs = [...printJobs, { name: String(message.name), url: message.url }];
      window.dispatchEvent(new Event('printJobsChanged'));
    }
  });
}

/** Whether the sound arrives as raw samples; null while none has. */
export function getLastAudioRaw(): boolean | null {
  return lastAudioRaw;
}

/** The documents printed so far this page; `printJobsChanged` fires on each. */
export function getPrintJobs(): PrintJob[] {
  return printJobs;
}

/** The display ids a `displaysUpdate` message carries. */
export function displaysOf(displays: unknown): readonly string[] {
  return Array.isArray(displays) ? displays.filter((id: unknown): id is string => typeof id === 'string') : [];
}

/** The displays the session had when the core last said so. */
export function getLastDisplays(): readonly string[] {
  return lastDisplays;
}

/** The last `serverSettings` payload, or null before the first connection. */
export function getLastServerSettings(): ServerSettings | null {
  return lastServerSettings;
}

/** The last server clipboard preview; the core emits it only on clipboard events. */
export function getLastClipboardContent(): ClipboardPreview | null {
  return lastClipboardContent;
}

/**
 * The cursor mode actually in effect (multi-monitor forces browser cursors
 * on), emitted at connect and display-config time.
 */
export function getLastEffectiveCursorState(): boolean | null {
  return lastEffectiveCursorState;
}

/**
 * The dashboard's own audio device picks, which the core keeps for the life
 * of the page; a remounted panel shows them again instead of pretending the
 * defaults are in use.
 */
export function getLastAudioDevices(): { input: string | null; output: string | null } {
  return lastAudioDevices;
}

/**
 * Whether a control is worth rendering: the user can actually change it,
 * meaning not locked and with more than one permitted value.
 */
export function isSettingRenderable(setting: ServerSetting | undefined): boolean {
  if (!setting) return true;
  if (setting.locked === true) return false;
  if (setting.allowed && setting.allowed.length <= 1) return false;
  if (setting.min !== undefined && setting.max !== undefined && setting.min === setting.max) return false;
  return true;
}

/** How many displays the host says it has, up to the eight a page offers: two where it says nothing. */
export function hostDisplayCount(serverSettings: ServerSettings | null): number {
  const reported = Number(serverSettings?.display_count?.value);
  return Number.isFinite(reported) && reported >= 1 ? Math.min(8, Math.trunc(reported)) : 2;
}

/**
 * How many displays the session may have, the primary counted: what the server says, two where it
 * says nothing, and on Windows the monitors its host has.
 */
export function displayLimit(serverSettings: ServerSettings | null): number {
  if (serverSettings?.server_os?.value === 'windows') return hostDisplayCount(serverSettings);
  const limit = Number(serverSettings?.max_displays?.value);
  return Number.isInteger(limit) && limit >= 1 ? limit : 2;
}

/** Every visibility flag the panels and layouts read, from `computeRenderableSettings`. */
export type Renderable = Record<string, boolean>;

/**
 * Derives every visibility flag the panels read from a `serverSettings`
 * payload: the admin's `ui_*` toggles, per-control renderability from each
 * setting's own constraints, the sharing roles, the stream-control menu
 * entries, and the file-transfer directions. Every flag defaults to shown
 * before the payload arrives, except those an absent server cannot offer.
 */
export function computeRenderableSettings(serverSettings: ServerSettings | null): Renderable {
  const s = serverSettings || {};
  const shown = (key: string) => s[key]?.value !== false;
  const r: Renderable = {};

  r.videoSettings = shown('ui_sidebar_show_video_settings');
  r.audioSettings = shown('ui_sidebar_show_audio_settings');
  r.screenSettings = shown('ui_sidebar_show_screen_settings');
  r.stats = shown('ui_sidebar_show_stats');
  r.clipboard = shown('ui_sidebar_show_clipboard') && shown('clipboard_enabled');
  r.files = shown('ui_sidebar_show_files');
  r.apps = shown('ui_sidebar_show_apps');
  r.sharing = shown('ui_sidebar_show_sharing') && shown('enable_sharing');
  r.fullscreen = shown('ui_sidebar_show_fullscreen');
  r.gamingMode = shown('ui_sidebar_show_gaming_mode');
  r.trackpad = shown('ui_sidebar_show_trackpad');
  r.keyboardButton = shown('ui_sidebar_show_keyboard_button');
  r.softButtons = shown('ui_sidebar_show_soft_buttons');
  r.coreButtons = shown('ui_show_core_buttons');
  r.shortcuts = shown('ui_sidebar_show_shortcuts');
  // A host without a gamepad driver says so, and only then: its pads would do nothing.
  r.hostGamepads = s.gamepads_available?.value !== false;
  // A Windows host without Selkies' camera says so: the webcam would reach no application.
  r.hostWebcam = s.webcam_available?.value !== false;
  // Hides the gamepad preview only, never the gamepad input toggle.
  r.gamepads = shown('ui_sidebar_show_gamepads');
  r.chrome = shown('ui_show_sidebar');
  r.connectionIndicator = shown('ui_show_connection_indicator');

  r.encoder = isSettingRenderable(s.encoder);
  r.framerate = isSettingRenderable(s.framerate);
  r.jpegQuality = isSettingRenderable(s.jpeg_quality);
  r.paintOverJpegQuality = isSettingRenderable(s.paint_over_jpeg_quality);
  r.videoCRF = isSettingRenderable(s.video_crf);
  r.videoPaintoverCRF = isSettingRenderable(s.video_paintover_crf);
  r.videoPaintoverBurstFrames = isSettingRenderable(s.video_paintover_burst_frames);
  r.usePaintOverQuality = isSettingRenderable(s.use_paint_over_quality);
  r.videoLosslessStill = isSettingRenderable(s.video_lossless_still);
  r.videoStreamingMode = isSettingRenderable(s.video_streaming_mode);
  r.videoFullColor = isSettingRenderable(s.video_fullcolor);
  r.video10Bit = isSettingRenderable(s.video_10bit);
  r.useCpu = isSettingRenderable(s.use_cpu);
  r.cpuEncodeThreading = isSettingRenderable(s.cpu_encode_threading);
  r.uiScaling = isSettingRenderable(s.scaling_dpi);
  r.binaryClipboard = isSettingRenderable(s.enable_binary_clipboard) && shown('clipboard_enabled');
  // A direction the server refuses is not offered rather than offered dead, nor one whose default is locked.
  r.clipboardUp = shown('clipboard_in_enabled') && isSettingRenderable(s.clipboard_send);
  r.clipboardDown = shown('clipboard_out_enabled') && isSettingRenderable(s.clipboard_receive);
  r.clipboardSeamless = isSettingRenderable(s.clipboard_seamless) && shown('clipboard_enabled');
  r.keyboardShortcuts = isSettingRenderable(s.keyboard_shortcuts);
  r.useBrowserCursors = isSettingRenderable(s.use_browser_cursors);
  r.rawPointerMotion = isSettingRenderable(s.raw_pointer_motion);
  // Offered only where Command exists to remap.
  r.macCmdAsCtrl = isSettingRenderable(s.mac_cmd_as_ctrl) && isMacDesktop();
  // Offered only where Control-click is the right click.
  r.macCtrlClickAsRightClick = isSettingRenderable(s.mac_ctrl_click_as_right_click) && isMacDesktop();
  r.keyboardKeysOnly = isSettingRenderable(s.keyboard_keys_only);
  r.imePreedit = isSettingRenderable(s.ime_preedit);
  // Offered only where Option acts as level-3 shift instead of Alt.
  r.macOptionAsAlt = isSettingRenderable(s.mac_option_as_alt) && isMacDesktop();
  r.media = shown('media_player');
  // Off where the session is no virtual machine, and absent on an older server.
  r.machine = s.vm_controls?.value === true;
  r.mediaArtwork = r.media && isSettingRenderable(s.media_artwork);
  r.mediaKeys = r.media && isSettingRenderable(s.media_keys) && 'mediaSession' in navigator;
  r.videoBitrate = isSettingRenderable(s.video_bitrate);
  r.audioBitrate = isSettingRenderable(s.audio_bitrate);
  r.audioCodec = isSettingRenderable(s.audio_codec);
  r.audioLowLatencyHint = isSettingRenderable(s.audio_low_latency_hint);
  // The HiDPI toggle drives use_css_scaling, inverted.
  r.hidpi = isSettingRenderable(s.use_css_scaling);
  r.forceAlignedResolution = isSettingRenderable(s.force_aligned_resolution);
  r.layout = isSettingRenderable(s.ui_layout);

  r.enableSharing = shown('enable_sharing');
  r.enableShared = shown('enable_shared');
  r.enablePlayer2 = shown('enable_player2');
  r.enablePlayer3 = shown('enable_player3');
  r.enablePlayer4 = shown('enable_player4');
  r.enableDualMode = s.enable_dual_mode?.value === true;

  // There is no server-side video on/off setting.
  r.videoToggle = true;
  r.audioToggle = isSettingRenderable(s.audio_enabled);
  r.microphoneToggle = isSettingRenderable(s.microphone_enabled);
  r.audioInputDevice = r.microphoneToggle || s.microphone_enabled?.value === true;
  r.webcamToggle = isSettingRenderable(s.webcam_enabled) && shown('ui_sidebar_show_webcam');
  r.webcamEncoder = isSettingRenderable(s.webcam_encoder) && r.webcamToggle && r.hostWebcam;
  r.gamepadToggle = isSettingRenderable(s.gamepad_enabled) && r.hostGamepads;
  // Safari has no Web MIDI, nor has a page that did not come over HTTPS.
  r.midiToggle = isSettingRenderable(s.midi_enabled) && 'requestMIDIAccess' in navigator;

  r.enableRateControl = shown('enable_rate_control');
  const transferValue = s.file_transfers?.value;
  const transfers = Array.isArray(transferValue) ? transferValue.filter((t): t is string => typeof t === 'string') : undefined;
  r.fileUpload = transfers !== undefined ? transfers.includes('upload') : true;
  r.fileDownload = transfers !== undefined ? transfers.includes('download') : true;
  // second_screen is effective availability (admin flag and backend capacity).
  r.secondScreen = s.second_screen?.value === true;
  // Duplicate (clone) second display is offered by the Windows backend.
  r.secondScreenDuplicate = s.server_os?.value === 'windows';

  return r;
}

/**
 * The hover text of a labeled control: its label, then its detail after a
 * colon where it has one, so a label the row cut short still reads whole.
 */
export function hint(label: unknown, detail?: string): string | undefined {
  if (typeof label !== "string") return detail;
  return detail ? `${label}: ${detail}` : label;
}
