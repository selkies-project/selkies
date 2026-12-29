/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The dashboard's own state as the Rust interface shows it, and the interface's
 * picks as the dashboard's own actions.
 *
 * The interface is one more view over `useDashboard` and `useSettings`: what
 * is stored, derived, clamped, and sent to the core is theirs, the same as
 * under every other layout, so a pick made in one is there in the other. A
 * setting goes by its key in the server's settings; the few of the page alone
 * go by the names `crates/selkies-ui` gives them.
 * @module
 */
import type { DisplayChoice } from '@/panels/tools';
import type { Translucency } from '@/layouts/actions';
import type { DashboardState } from '@/state/dashboard';
import { canPlayEncoder, type StreamSettings } from '@/state/settings';
import { setHideOnBlur } from '@/state/hide-on-blur';
import { t } from '@/i18n';
import { getPrefixedKey, isMobileClient, storeItem, storedBool, type ServerSettings } from '@/utils';
import type { PlayerChoice, PlayerState } from '../../../selkies-web-core/lib/media-player.ts';
import { numberOr, stringOr } from '../../../selkies-web-core/lib/narrow.ts';
import { shareablePageURL } from '../../../selkies-web-core/lib/page-url.ts';
import { isApplePlatform, isMacDesktop } from '../../../selkies-web-core/lib/util.ts';
import type { PageNotices } from './page-notices';
import type { WasmDevice } from './wasm-bridge';

/** What the interface shows of the page, taken anew whenever any of it changes. */
export interface Session {
  dashboard: DashboardState;
  settings: StreamSettings;
  hideOnBlur: boolean;
  dark: boolean;
  setTheme: (theme: 'dark' | 'light') => void;
  /** Keeps how see-through the panels are, a grade from 0 to 3, for every layout. */
  setTranslucency: (grade: Translucency) => void;
  player: PlayerState | null;
  players: PlayerChoice[];
  /** The host's displays, where the page can switch between them. */
  displays: DisplayChoice[];
  /** What the page has to say, and what can be done about it. */
  notices: PageNotices;
}

/** The frame rate that follows the display, as it is stored and sent. */
const FOLLOWS_DISPLAY = 'display';
/** Where the volume and whether it is muted are kept, both the page's alone. */
const VOLUME_KEY = 'rust_ui_volume';
const MUTED_KEY = 'rust_ui_muted';

/** The clipboard's switches: the interface's name, the name it is stored and sent under, and the server's. */
const CLIPBOARD_SWITCHES: Readonly<Record<string, string>> = {
  clipboard_send: 'clipboard_in_enabled',
  clipboard_receive: 'clipboard_out_enabled',
  clipboard_seamless: 'clipboard_seamless',
  enable_binary_clipboard: 'enable_binary_clipboard',
  keyboard_shortcuts: 'keyboard_shortcuts',
};

const post = (message: object): void => { window.postMessage(message, window.location.origin); };

/** A stored switch, which a locked server value outranks and an absent pick leaves to the server. */
function storedSwitch(key: string, stored: string, server: ServerSettings | null): boolean {
  const held = server?.[key];
  return held?.locked ? held.value === true : storedBool(stored, held ? held.value === true : true);
}

/**
 * The volume the user left the session at.
 * @returns It in percent.
 */
function storedVolume(): number {
  const stored = Number.parseFloat(localStorage.getItem(getPrefixedKey(VOLUME_KEY)) ?? '');
  return Number.isFinite(stored) ? Math.max(0, Math.min(100, stored)) : 100;
}

/**
 * The value every setting has now.
 * @param session The page's state.
 * @returns The values by the settings' keys.
 */
export function picksOf({ dashboard: d, settings: s, hideOnBlur }: Session): Record<string, unknown> {
  const width = Number.parseInt(s.manualWidth, 10) || 0;
  const height = Number.parseInt(s.manualHeight, 10) || 0;
  const picks: Record<string, unknown> = {
    transport: s.streamMode,
    encoder: s.encoder,
    webcam_encoder: s.webcamEncoder,
    video_fullcolor: s.videoFullColor,
    video_10bit: s.video10Bit,
    framerate: s.framerateFollows ? FOLLOWS_DISPLAY : s.framerate,
    rate_control_mode: s.rateControlMode,
    video_bitrate: s.videoBitRate,
    video_crf: s.videoCRF,
    video_streaming_mode: s.videoStreamingMode,
    jpeg_quality: s.jpegQuality,
    use_paint_over_quality: s.usePaintOverQuality,
    video_lossless_still: s.videoLosslessStill,
    video_paintover_crf: s.videoPaintoverCRF,
    video_paintover_burst_frames: s.videoPaintoverBurstFrames,
    paint_over_jpeg_quality: s.paintOverJpegQuality,
    use_cpu: s.useCpu,
    cpu_encode_threading: s.cpuEncodeThreading,
    audio_bitrate: s.audioBitRate,
    audio_codec: s.audioCodec,
    audio_target_buffer_ms: String(s.audioBufferSize),
    audio_low_latency_hint: s.audioLowLatencyHint,
    // A size of up to 10 ms is the packet the display runs with.
    audio_frame_duration_ms: String(Math.min(s.audioBufferSize, 10)),
    anti_aliasing: s.antiAliasing,
    use_browser_cursors: s.useBrowserCursors,
    raw_pointer_motion: s.rawPointerMotion,
    mac_cmd_as_ctrl: s.macCmdAsCtrl,
    mac_ctrl_click_as_right_click: s.macCtrlClickAsRightClick,
    mac_option_as_alt: s.macOptionAsAlt,
    keyboard_keys_only: s.keyboardKeysOnly,
    ime_preedit: s.preeditOnPage ? 'page' : 'remote',
    media_artwork: s.mediaArtwork,
    media_keys: s.mediaKeys,
    use_css_scaling: !s.hidpiEnabled,
    force_aligned_resolution: s.forceAlignedResolution,
    scaling_dpi: s.selectedDpi,
    manual_resolution: width > 0 && height > 0,
    manual_width: width,
    manual_height: height,
    scaleLocallyManual: s.scaleLocally,
    trackpad_mode: d.trackpad,
    trackpad_speed: d.trackpadSpeed,
    touch_scroll: d.touchScroll,
    keyboard_button: d.keyboardButton,
    hide_on_blur: hideOnBlur,
    video_enabled: d.video,
    audio_enabled: d.audio,
    microphone_enabled: d.microphone,
    webcam_enabled: d.webcam,
    gamepad_enabled: d.gamepad,
    audio_volume: storedVolume(),
    audio_muted: storedBool(MUTED_KEY, false),
  };
  for (const [key, stored] of Object.entries(CLIPBOARD_SWITCHES)) {
    picks[key] = storedSwitch(key, stored, d.serverSettings);
  }
  return picks;
}

/**
 * What this device can do, which decides what some settings offer.
 * @param session The page's state.
 * @returns The device.
 */
export function deviceOf({ dashboard: d, settings: s }: Session): WasmDevice {
  const barred: Record<string, string> = {};
  for (const mode of s.streamModeOptions) {
    if (mode.disabled) barred[mode.value] = window.isSecureContext ? 'streamingModes.notThisBrowser' : 'streamingModes.needsHttps';
  }
  return {
    browser: true,
    macos: isMacDesktop(),
    apple: isApplePlatform(),
    density: window.devicePixelRatio || 1,
    refresh: s.displayFramerate,
    modes: s.streamModeOptions.map((mode) => mode.value),
    barred,
    full_color: s.show.fullColor,
    ten_bit: s.show.tenBit,
    webcam: navigator.mediaDevices !== undefined,
    speakers: s.isOutputSelectionSupported,
    touch: d.isTouch,
    mobile: isMobileClient,
    address: shareablePageURL(),
    opus_for_pcm: s.audioCodec === 'pcm' && s.pcmBitrateKbps === null,
    unplayable: s.encoderOptions.filter((encoder) => !canPlayEncoder(encoder, s.isWebrtc)),
    transport_note: s.webTransportMissing === null ? '' : t(`streamingModes.missing.${s.webTransportMissing}`),
  };
}

/**
 * Has the page do what a pick in the interface asks.
 * @param session The page's state.
 * @param key The setting's key.
 * @param value The value it is given.
 * @returns Whether the page has such a setting.
 */
export function applyPick(session: Session, key: string, value: unknown): boolean {
  const { dashboard: d, settings: s } = session;
  const now = picksOf(session)[key];
  /** Flips a switch that is not already where it is asked to be. */
  const flip = (toggle: () => void): void => { if (value !== now) toggle(); };
  const count = numberOr(value) ?? Number.parseFloat(stringOr(value) ?? '');
  const amount = (give: (v: number) => void): void => { if (Number.isFinite(count)) give(count); };
  const word = stringOr(value) ?? '';

  const stored = CLIPBOARD_SWITCHES[key];
  if (stored) {
    storeItem(getPrefixedKey(stored), String(value === true));
    post({ type: 'settings', settings: { [stored]: value === true } });
    return true;
  }
  switch (key) {
    case 'transport': void s.setStreamMode(word); break;
    case 'encoder': s.setEncoder(word); break;
    case 'webcam_encoder': s.setWebcamEncoder(word); break;
    case 'video_fullcolor': flip(s.toggleFullColor); break;
    case 'video_10bit': flip(s.toggle10Bit); break;
    case 'framerate': {
      const rate = value === FOLLOWS_DISPLAY ? s.displayFramerate : count;
      const stop = s.framerateStops.reduce((best, held, at) =>
        (Math.abs(held - (rate ?? 60)) < Math.abs(s.framerateStops[best] - (rate ?? 60)) ? at : best), 0);
      s.setFramerateIndex(stop);
      break;
    }
    case 'rate_control_mode': s.setRateControlMode(word); break;
    case 'video_bitrate': amount(s.setVideoBitRate); break;
    case 'video_crf': amount(s.setVideoCRF); break;
    case 'video_streaming_mode': flip(s.toggleTurbo); break;
    case 'jpeg_quality': amount(s.setJpegQuality); break;
    case 'use_paint_over_quality': flip(s.togglePaintOver); break;
    case 'video_lossless_still': flip(s.toggleLosslessStill); break;
    case 'video_paintover_crf': amount(s.setVideoPaintoverCRF); break;
    case 'video_paintover_burst_frames': amount(s.setVideoPaintoverBurstFrames); break;
    case 'paint_over_jpeg_quality': amount(s.setPaintOverJpegQuality); break;
    case 'use_cpu': flip(s.toggleCpu); break;
    case 'cpu_encode_threading': flip(s.toggleCpuThreading); break;
    case 'audio_bitrate': amount(s.setAudioBitRate); break;
    case 'audio_codec': s.setAudioCodec(word); break;
    case 'audio_target_buffer_ms': amount(s.setAudioBufferSize); break;
    case 'audio_low_latency_hint': flip(s.toggleAudioLowLatencyHint); break;
    case 'anti_aliasing': flip(s.toggleAntiAliasing); break;
    case 'use_browser_cursors': flip(s.toggleBrowserCursors); break;
    case 'raw_pointer_motion': flip(s.toggleRawPointerMotion); break;
    case 'mac_cmd_as_ctrl': flip(s.toggleMacCmdAsCtrl); break;
    case 'mac_ctrl_click_as_right_click': flip(s.toggleMacCtrlClickAsRightClick); break;
    case 'mac_option_as_alt': flip(s.toggleMacOptionAsAlt); break;
    case 'keyboard_keys_only': flip(s.toggleKeyboardKeysOnly); break;
    case 'ime_preedit': flip(s.togglePreeditOnPage); break;
    case 'media_artwork': flip(s.toggleMediaArtwork); break;
    case 'media_keys': flip(s.toggleMediaKeys); break;
    case 'use_css_scaling': flip(s.toggleHidpi); break;
    case 'force_aligned_resolution': flip(s.toggleForceAligned); break;
    case 'scaling_dpi': s.setDpi(String(value)); break;
    case 'scaleLocallyManual': flip(s.toggleScaleLocally); break;
    case 'trackpad_mode': flip(d.toggleTrackpad); break;
    case 'trackpad_speed': amount(d.setTrackpadSpeed); break;
    case 'touch_scroll': flip(d.toggleTouchScroll); break;
    case 'keyboard_button': flip(d.toggleKeyboardButton); break;
    case 'hide_on_blur': setHideOnBlur(value === true); break;
    case 'webcam_enabled': flip(d.toggleWebcam); break;
    case 'audio_volume':
      amount((percent) => {
        storeItem(getPrefixedKey(VOLUME_KEY), String(percent));
        post({ type: 'setVolume', value: percent / 100 });
      });
      break;
    case 'audio_muted':
      storeItem(getPrefixedKey(MUTED_KEY), String(value === true));
      post({ type: 'setMute', value: value === true });
      break;
    case 'color_scheme': session.setTheme(value === 'light' ? 'light' : 'dark'); break;
    case 'gaming_mode': d.toggleGamingMode(); break;
    case 'show_virtual_keyboard': d.showVirtualKeyboard(); break;
    default: return false;
  }
  return true;
}

/** Hands the core the volume the user left the session at, which it does not keep. */
export function restoreVolume(): void {
  const volume = storedVolume();
  if (volume < 100) post({ type: 'setVolume', value: volume / 100 });
  if (storedBool(MUTED_KEY, false)) post({ type: 'setMute', value: true });
}
