/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * WebSocket streaming core: the page-side half of the WebSocket transport,
 * started by selkies-core.ts when the stored stream mode is `websockets`.
 *
 * One socket at `<route prefix>/api/websockets` carries the whole session. It
 * is read in a worker (`SOCKET_WORKER_SRC`, reached through
 * `WorkerWebSocket`), which passes audio straight to the decoder and the
 * playback worklet, routes video straight to the video worker while it
 * decodes -- full frames through one decoder, JPEG's stripes decoded and
 * composited there, acked from the socket worker (received id for full
 * frames, presented id for stripes) -- and carries the microphone and
 * webcam encoders' frames out over their own ports: in Chromium nothing
 * occupying the page's thread can interrupt any of them, while Gecko and
 * WebKit's Linux ports hold what the worker sends with that thread
 * (`SOCKET_WORKER_SRC`).
 * Binary messages are typed by their first byte. From the server: `0x01`
 * audio (Opus, with the RED redundancy layout documented on
 * extractOpusFrames, or the bare samples, marked `AUDIO_PCM`), `0x03` a JPEG stripe (`u8 reserved`, `u16 frame id`,
 * `u16 stripe Y`, JPEG data), `0x04` a full video frame (`u8` codec and
 * frame kind, `u16 frame id`, `u16 stripe Y`, `u16 width`, `u16
 * height`, `u16` the id of the frame it predicts from -- its own id when it
 * predicts from nothing or the encoder does not say -- then the coded data),
 * `0x05` a gzip-wrapped control text once the client
 * advertised `_gz,1`, `0x07` padding, dropped unread, once it advertised
 * `_pad,1` (the server probing a cut stream's path), `0x08` the still
 * screen's exact pixels once it advertised `_still,1`, in parts where it
 * advertised `_stillparts,1` first (lib/still-overlay.ts),
 * and `0x09` a piece of a larger message once it advertised `_frag,1`
 * (`u8` flags: `0x02` its first piece, `0x01` the one that completes it,
 * `0x08` a frame a paced path takes longer to carry than the player holds,
 * `0x04` with it, three times longer: the audio starves;
 * then the next bytes of that message), which the reader joins back into the
 * message before anything else reads it (`joinPiece`): the server cuts a
 * video frame that would hold a narrowed path longer than the audio player
 * holds, and writes the audio between its pieces. Pieces marked `0x04` let
 * the player hold more audio, and once `0x08` stops it gives back what it
 * deepened by (AUDIO_PATH_HOLD_MS).
 * From the client: `0x02` microphone Opus, `0x06` webcam frames
 * (startWebcamCapture), and `0x05` gzipped large text once the server echoed
 * `_gz,1`. Text messages are control. `_ping,<n>` is answered `_pong,<n>` at
 * once, which the client advertises as `_ping,1`, as it does the audio it
 * takes beside plain Opus as `_audio,red,pcm`. The client sends `SETTINGS,{json}`,
 * `r,WxH,displayId`, `START_VIDEO`, `STOP_VIDEO`, `START_AUDIO`, `STOP_AUDIO`,
 * `REQUEST_KEYFRAME`, `LOST_FRAME <id>` (a frame the decoder dropped, which
 * the encoder then predicts past), `DECODE_PACE <fps>` (the rate the decoder
 * keeps up with, 0 for any; lib/decode-pace.ts),
 * `CLIENT_FRAME_ACK <id> <heldMs> <sentMs> <receivedBytes>` (`sentMs`: this
 * clock as the ack leaves; `receivedBytes`: the bytes of the binary messages
 * the socket has handed over by then), `cr`, `REQUEST_CLIPBOARD`, the
 * chunked clipboard upload of lib/clipboard-worker-bridge.ts,
 * `cmd,<command>`, `SET_NATIVE_CURSOR_RENDERING,<0|1>`,
 * `vp,<originX>,<originY>,<scaleX>,<scaleY>` (this page's stream box on the
 * user's desktop, relayed to the other displays), and the input verbs of
 * lib/input.ts, its trackpad mode's `_pointer_echo,<0|1>` among them, which
 * the server answers with `pointer,` system actions, and the `midi,` verbs of
 * lib/midi.ts; a session's
 * `caret,` system actions place the IME's composition (`onCaret`, lib/input.ts), and
 * the `machine_pointer,` ones of another machine its pointer (`onMachinePointer`, there).
 * The server sends
 * `MODE websockets`, `AUTH_SUCCESS,{json}`,
 * `ROLE_UPDATE,{json}`, `MK_ACCESS,<0|1>`, `VIDEO_STARTED`, `VIDEO_STOPPED`,
 * `AUDIO_STARTED`, `AUDIO_STOPPED`, `AUDIO_DISABLED`, `MICROPHONE_DISABLED`,
 * `WEBCAM_DISABLED`, `WEBCAM_KEYFRAME`, `CAPTURE_DEMAND <subject> <0|1>`,
 * `PIPELINE_RESETTING <display>`,
 * `DISPLAY_CONFIG_UPDATE,{json}`, `cursor,{json}`, `system,{json}`,
 * `KILL <reason>`, the clipboard family (`clipboard,`, `clipboard_binary,`,
 * `clipboard_start,`, `clipboard_data,`, `clipboard_finish`,
 * `clipboard_reply,`, `clipboard_copied`, `clipboard_secret`), and JSON objects typed
 * `server_settings`, `server_apps`, `pipeline_status`, `stream_resolution`, `stream_info`, and
 * `stream_stats` (lib/stream-stats.ts).
 *
 * Video is decoded with WebCodecs: a JPEG stripe through ImageDecoder and a
 * full frame through a VideoDecoder -- controller or shared viewer alike, in
 * the video worker while the divert holds, on the page as the fallback.
 * Decoded frames reach the screen through the first sink available: a track
 * generator feeding a `<video>`, the worker's OffscreenCanvas, or the page
 * canvas, with JPEG's stripes composited on a back-buffer and blitted whole
 * at frame boundaries. Audio is decoded in a worker and played through an
 * AudioWorklet, the microphone is encoded to Opus in a worker, both on
 * libopus in WASM where the engine has no WebCodecs audio, and the webcam is
 * lib/webcam-capture.ts.
 *
 * Dashboards talk to the core over same-origin window messages. The core
 * handles `setVolume`, `setMute`, `setScaleLocally`, `setSynth`,
 * `showVirtualKeyboard`, `setUseCssScaling`, `setAntiAliasing`,
 * `setUseBrowserCursors`, `setRawPointerMotion`, `setMacCmdAsCtrl`,
 * `setMacCtrlClickAsRightClick`, `setKeyboardKeysOnly`, `setImePreedit`, `setMacOptionAsAlt`, `setMediaKeys`, `setMediaArtwork`, `mediaControl` and `mediaPanelOpen` (lib/media-player.ts), `agentControl` (lib/agents.ts), `setMidi`, `setTrackpadSpeed`, `setTouchScroll`,
 * `setGamepadRumble`, `setManualResolution`, `resetResolutionToWindow`,
 * `settings`, `getStats`, `clipboardUpdateFromUI`, `clipboardImageUpdate`,
 * `clipboardCopySecret`, `pipelineStatusUpdate`, `pipelineControl`, `requestKeyframe`, `audioDeviceSelected`,
 * `gamepadControl`, `requestFullscreen`, `command`, `touchinput:trackpad`,
 * `touchinput:touch`, `sidebarVisibilityChanged`, `statsOpen`, `pagePing`,
 * answered with `pagePong` (lib/page-ping.ts), and
 * `setColorScheme` (lib/color-scheme.ts, which takes it itself), and posts
 * `pipelineStatusUpdate`, `sidebarButtonStatusUpdate`, `serverSettings`, `streamTransport`,
 * `systemApps`, `stats` (to the parent window), `clientRoleUpdate`,
 * `effectiveCursorState`, `scalingDpiFollowed`, `audioCodingUpdate` (whether raw
 * samples or Opus arrive, which a session set to PCM sends while one of its pages
 * plays nothing else),
 * `screenScalingChanged` (lib/screen-scaling.ts), `trackpadModeUpdate`,
 * `clipboardContentUpdate`, the clipboard preview of lib/clipboard-sync.ts,
 * `fileUpload`, `displayRefresh` (the display's measured refresh,
 * lib/display-refresh.ts), `toggleDashboard` (with `keyboard` where the
 * keyboard goes to the dashboard), and `toggleTouchGamepad`. The
 * `window` globals it publishes for the dashboards and the tests are
 * `webrtcInput` (the Input handler), `fps`, `displayRefreshRate` (the same
 * refresh, null until measured), `videoChunksReceived`, `videoDivertOn`, `videoStripeRows`
 * (the row layout the video worker is decoding), `webcamCodec`,
 * `stream_info`, `stream_client`, and `stream_stats` (lib/stream-stats.ts),
 * `currentAudioBufferSize`,
 * `currentAudioBufferDuration`, `currentAudioLevel`,
 * `currentAudioUnderrunSamples`, `currentAudioWorkletDropped`,
 * `currentAudioDropped`, `manual_resolution`, `enable_resize`,
 * `streamResolutionDiverged`, `isAudioInitializing`, `isFallingBack`,
 * `isCleaningUp`, `applyTimestamp`, and `selkiesTransport` (the page-side
 * handle on the session socket, which itself runs in a worker), plus one
 * `window[key]` per server setting mirrored by sanitizeAndStoreSettings.
 *
 * Settings are read from localStorage at init with fallbacks only and persist
 * nothing, so a fresh profile keeps every key unset and server-pushed
 * defaults stay re-pushable; only genuine user actions, and
 * sanitizeAndStoreSettings for keys the user already overrode, write
 * localStorage. Keys in `PER_DISPLAY_SETTINGS` carry a `_display2` suffix on
 * the secondary display. The frame rate asked for follows the display's
 * refresh where the stored choice is `display` or where there is none
 * (`requestedStreamFramerate`).
 * @module
 */

import {
  Input,
  slotList,
  slotPlayerIndex
} from './lib/input.ts';
import { publishViewerGrants } from './lib/viewer-grants.ts';
import {
  createClipboardSync,
  createClipboardGestures,
  createIncomingClipboard,
  createLocalClipboardSender,
  createTaggedClipboardFetch,
  localClipboardBlocker,
  createDeferredClipboardWriter,
  clipboardPreviewMessage,
  digestedPayload,
  keepClipboardCrlf
} from './lib/clipboard-sync.ts';
import { ClipboardWorkerBridge, sendClipboardChunked } from './lib/clipboard-worker-bridge.ts';
import { streamDensity as streamDensityOf, autoScalingDpi, resolutionScalingDpi, publishedScale, capStreamSize, capCssForStream, floorStreamSize, streamFillsBox, autoStreamBox, centeredOffset, pinnedStreamBox, clearPinnedStreamFit, STREAM_FILL_TOLERANCE, STREAM_SIDE_CAP } from './lib/stream-density.ts';
import type { AutoStreamBox } from './lib/stream-density.ts';
import {
  createFileUploader
} from './lib/file-upload.ts';
import { detectKeyboardLayout } from './lib/keyboard-layout.ts';
import { currentColorScheme, onColorSchemeChange } from './lib/color-scheme.ts';
import { installAuthGuard } from './lib/auth-guard.ts';
import { workersBlocked } from './lib/worker-block.ts';
import { getSessionToken, installSessionCookie, sessionAuthHeaders, sessionTokenProtocols } from './lib/session-token.ts';
import { queryDisplayId, queryViewOnly, readUrlFragment, urlFragmentKeyword } from './lib/page-url.ts';
import { nameStream, titleFromSettings } from './lib/page-title.ts';
import { storageKeyForServerKey, resolveSpec, isEncoderBackends, tenBitStream, HIDPI_SPEC, clipboardDirectionOpen } from './lib/conditional-settings.ts';
import { createInputToggles } from './lib/input-toggles.ts';
import { TOUCH_SCROLL_KEY } from './lib/touch-controls.ts';
import { createMediaKeys } from './lib/media-keys.ts';
import { createMediaPlayer } from './lib/media-player.ts';
import { createAgents } from './lib/agents.ts';
import { createMidi } from './lib/midi.ts';
import { endInTab, keepForReload, storeItem } from './lib/page-storage.ts';
import { flipStreamMode, streamModeSettled, storeStreamMode } from './lib/mode-switch.ts';
import { CRASH_SAFE_SETTINGS, holdKeys, holdDisplaySettings, isHeldSetting, releaseHeldSettings, restoreHeldPicks, storedChoice, withoutHeldDerived, holdSetting, type HoldKeys } from './lib/held-settings.ts';
import { getRoutePrefix, getStorageAppName, canDecodeEncoder, canDecodeFullColor, fullColorDecoded, canDecodeTenBit, decoderSupportReady, tenBitDecoded, DECODER_PROBE_TIMEOUT_MS, h264Framing, h264FramingReady, isCaptureRefusal, isSkiaWebKit, displayLabel, entryPageTag, pageTabId, browserId, serverAnswers, rememberCcStart, recalledCcStart, forgetCcStart, decodePaceStreamKey, rememberDecodePace, recalledDecodePace, forgetDecodePace, updateDecodePacePath, type DecodePacePath, type DecodePaceStream, selectedDisplayId, rememberSelectedDisplay, isDisplayId, webTransportBar } from './lib/util.ts';
import { keyboardAssist, showVirtualKeyboard } from './lib/virtual-keyboard.ts';
import {
  wireCodecName, wireFrameIsKey, codecOfEncoder, codecCarriesFullColor, codecCarriesTenBit, codecStringFor,
  avcDescription, annexbToAvcc, sameBytes, decoderColorSpace, PictureCount, PROBE_CODEC_STRINGS, PROBE_FULLCOLOR_STRINGS,
} from './lib/wire-codecs.ts';
// The same module by source, for the video worker's own copy of it.
import wireCodecsSource from './lib/wire-codecs.ts?raw';
import { StreamStats, DecodeCapability, webcodecsDecoder, FIRST_SAMPLE_MS } from './lib/stream-stats.ts';
import { installConsoleDiagnostics } from './lib/diagnostics.ts';
// The decode gate, likewise by source, for the worker's own copy of it.
import decodeGateSource from './lib/decode-gate.ts?raw';
import decodePaceSource from './lib/decode-pace.ts?raw';
import opusModuleSource from './lib/opus-module.ts?raw';
// The session socket over WebTransport, by source, for the socket worker, and
// the module it imports ahead of it.
import webTransportRepairSource from './lib/webtransport-repair.ts?raw';
import webTransportSocketSource from './lib/webtransport-socket.ts?raw';
import type { WebTransportOutcome } from './lib/webtransport-socket.ts';
import { createStripeClock } from './lib/stripe-clock.ts';
import { createChunkStamp } from './lib/chunk-stamp.ts';
import { audioPacketFor, audioReserveFor } from './lib/audio-buffer.ts';
import { createFrameFit } from './lib/fit-frame.ts';
import { anewCanvas, isLost2d, mendLostCanvas } from './lib/lost-canvas.ts';
import { createPresentMeter, watchVideo } from './lib/present-meter.ts';
import { FRAMERATE_DISPLAY, requestedFramerate, watchDisplayRefresh } from './lib/display-refresh.ts';
import { operatorScalingDpi, screenScopedKey, watchScreen } from './lib/screen-scaling.ts';
import type { ScreenWatch } from './lib/screen-scaling.ts';
import { DecodePace } from './lib/decode-pace.ts';
import { DecodeGate } from './lib/decode-gate.ts';
import { WebcamCapture, WEBCAM_ENCODER_PREFERENCES, webcamSizeOf } from './lib/webcam-capture.ts';
import { createPrintJobs, printDocument } from './lib/print-jobs.ts';
import { offerCopiedFiles } from './lib/copied-files.ts';
import { createFileDialogs } from './lib/file-dialogs.ts';
import { forwardAppsEvent } from './lib/app-commands.ts';
import type { ClipboardDigest, ClipboardSkip, LocalClipboardSender } from './lib/clipboard-sync.ts';
import type { DisplayRefreshWatch } from './lib/display-refresh.ts';
import type { PresentFigures, VideoWatch } from './lib/present-meter.ts';
import type { DisplayLayouts, RoleVerdict } from './lib/input.ts';
import { isRoleVerdict } from './lib/input.ts';
import type { EncoderBackends, ServerSettingEntry } from './lib/conditional-settings.ts';
import type { FramerateSpan } from './lib/display-refresh.ts';
import type { StreamInfo, StreamSample } from './lib/stream-stats.ts';
import type { PrintDocument } from './lib/webrtc.ts';
import { isCursorData, isDisplayConfig } from './lib/webrtc.ts';
import { createResumedFrame } from './lib/resumed-frame.ts';
import { createStillOverlay } from './lib/still-overlay.ts';
import { onPageLeave } from './lib/page-leave.ts';
import { createPagePings } from './lib/page-ping.ts';
import { machineTroubleOf, sayNoAgent, showMachineTrouble } from './lib/machine-trouble.ts';
import { asError, elementByTag, errorName, fields, isRecord, messageOf, numberOr, stringOr } from './lib/narrow.ts';

installAuthGuard();
installSessionCookie();

/**
 * Best-effort local keyboard layout, `null` while unknown (and then omitted from
 * settings). Resolved once at script init so it is ready by the time the socket
 * connects; a probe that lands after the initial SETTINGS payload has another
 * sent, whole, since one that names no display is the primary's; never from a
 * shared viewer, which pushes no settings.
 * One that lands earlier rides that payload instead (`initialSettingsSent`):
 * sent alone, it would be the first settings the server sees and start the
 * stream ahead of the payload the session waits to build, full color and all.
 */
let detectedKeyboardLayout: string | null = null;
let initialSettingsSent = false;
const keyboardLayoutProbe = detectKeyboardLayout().then((layout: string | null): string | null => {
    detectedKeyboardLayout = layout;
    return layout;
});

/** Timestamp of the newest Opus frame handed to the decoder; `null` before RED starts. */
let lastAudioTs: number | null = null;
/** Whether the next RED packet is a new socket's first: one that is not newer than `lastAudioTs` starts a count of its own. */
let audioSocketNew = false;
/**
 * Bit of an audio message's second byte that marks where the server's stream
 * pauses. Alone, `[0x01, AUDIO_QUIET]` carries no Opus and is sent where a
 * sound ends: the playback worklet plays out what it holds instead of waiting
 * for more. The silent frame sent right behind it carries the bit too, since
 * its Opus is the end of that sound: the worklet appends it to the sound
 * rather than taking it for a new one.
 */
const AUDIO_QUIET = 0x80;
/**
 * Bit of the same byte that marks an audio message whose bytes after the first
 * two are not Opus but interleaved little-endian `f32` samples, which go to the
 * playback worklet as they are.
 */
const AUDIO_PCM = 0x40;
/**
 * 32-bit wrap-safe comparison of audio timestamps.
 * @param a
 * @param b
 * @returns True when `a` is strictly newer than `b`.
 */
function audioTsNewer(a: number, b: number): boolean {
  const d = (a - b) >>> 0;
  return d !== 0 && d < 0x80000000;
}
/**
 * Parses an audio message body into the ordered Opus frames to decode, using
 * RED redundancy to recover frames the sender dropped under backpressure
 * (pcmflux's delivery ring and the server's audio queue both drop-oldest, and
 * a dropped frame rides along as redundancy in the next packet).
 *
 * `[0x01, AUDIO_QUIET]` alone is the server's mark that its silence gate
 * closed, and carries no frame; in any other message the second byte's
 * `AUDIO_QUIET` bit is left out of `n_red`. `n_red == 0` is the plain path:
 * `[0x01, 0x00] + opus`. `n_red > 0` is
 * `[0x01, n_red, pts32] + n_red * (4-byte header) + 1-byte primary header +
 * block data`, redundant blocks oldest-first and then the primary; each block's
 * timestamp is `pts - tsOffset`. Every frame is decoded at most once, in
 * order: any block newer than the last one already played is taken, so a
 * redundant copy fills the gap left by a dropped primary. The first RED packet
 * anchors on its primary without replaying its redundancy, and so does a new
 * socket's where a server started again counts from zero.
 * @param arrayBuffer The whole binary message, type byte included.
 * @returns Opus frames in decode order; empty for a malformed packet.
 */
function extractOpusFrames(arrayBuffer: ArrayBuffer): ArrayBuffer[] {
  const bytes = new Uint8Array(arrayBuffer);
  if (arrayBuffer.byteLength <= 2) return [];
  const nRed = bytes[1] & ~AUDIO_QUIET;
  if (!nRed) { lastAudioTs = null; return [arrayBuffer.slice(2)]; }
  // With n_red > 0 the bytes after the flag word are headers, not Opus, so a
  // truncated fixed part leaves no primary to salvage.
  if (arrayBuffer.byteLength < 6 + nRed * 4 + 1) { lastAudioTs = null; return []; }
  const pts = ((bytes[2] << 24) | (bytes[3] << 16) | (bytes[4] << 8) | bytes[5]) >>> 0;
  let pos = 6;
  const offsets = [], lens = [];
  for (let i = 0; i < nRed; i++) {
    const field = (bytes[pos + 1] << 16) | (bytes[pos + 2] << 8) | bytes[pos + 3];
    offsets.push((field >> 10) & 0x3fff);
    lens.push(field & 0x3ff);
    pos += 4;
  }
  pos += 1;
  // The declared block lengths must fit the payload: slice() clamps silently,
  // and the primary cannot be located without trustworthy lengths.
  let declared = pos;
  for (let i = 0; i < nRed; i++) { declared += lens[i]; }
  if (declared > arrayBuffer.byteLength) { lastAudioTs = null; return []; }
  const blocks = [];
  for (let i = 0; i < nRed; i++) {
    blocks.push({ ts: (pts - offsets[i]) >>> 0, buf: arrayBuffer.slice(pos, pos + lens[i]) });
    pos += lens[i];
  }
  blocks.push({ ts: pts, buf: arrayBuffer.slice(pos) });
  if (audioSocketNew && lastAudioTs !== null && !audioTsNewer(pts, lastAudioTs)) lastAudioTs = null;
  audioSocketNew = false;
  if (lastAudioTs === null) {
    lastAudioTs = pts;
    return [blocks[blocks.length - 1].buf];
  }
  const out = [];
  let last = lastAudioTs;
  for (const b of blocks) {
    if (audioTsNewer(b.ts, last)) { out.push(b.buf); last = b.ts; }
  }
  lastAudioTs = last;
  return out;
}

/**
 * Starts the WebSocket streaming core in this page. Everything below is
 * closure state of one session; the public surface is the `window` contract
 * described in the module docblock.
 */
export default function websockets(overWebTransport: boolean): void {
installConsoleDiagnostics();
window.selkiesCollectTransportDiagnostics = (): Promise<Record<string, unknown>> => {
  const latest = window.stream_stats?.latest ?? null;
  return Promise.resolve({
    transport: webTransportOn ? 'webtransport' : 'websockets',
    fps: window.fps ?? null,
    rtt_ms: latest?.rtt_ms ?? null,
    throttled: latest?.throttled ?? null,
    audio_buffer_s: window.currentAudioBufferDuration ?? null,
    audio_dropped: window.currentAudioDropped ?? null,
  });
};
let isSecondaryDisplayConnected = false;
/** Display rectangles (+ per-page scale) from the last DISPLAY_CONFIG_UPDATE. */
let latestDisplayLayouts: DisplayLayouts | null = null;
let audioDecoderWorker: Worker | null = null;
/** When `audioDecoderWorker` was started, by `performance.now()`. */
let audioDecoderStartedAt = 0;
/** How long an audio decoder worker runs before an error in it says nothing of the one before. */
const AUDIO_DECODER_PROVEN_MS = 60000;
/** Audio decoder workers of this connection that failed one after another, each within `AUDIO_DECODER_PROVEN_MS` of its start. */
let audioDecoderFailures = 0;
/** Whether audio can be decoded here: the page's policy allows the worker, and it did not fail again after its restart on this connection. */
const audioDecodable = (): boolean => !workersBlocked() && audioDecoderFailures < 2;
/** Whether the playback pipeline was built for low latency (`wantsLowLatencyAudio`). */
let playbackLowLatency = false;
/** The channels it was built for (`getAudioChannelCount`), which raw PCM is read by. */
let playbackChannels = 2;
/** Whether the playback pipeline is the one the settings ask for now. */
const playbackFitsSettings = (): boolean => playbackLowLatency === wantsLowLatencyAudio() && playbackChannels === getAudioChannelCount();
/** Rebuilds the playback pipeline where it was built for other settings; set once a socket opens. */
let refitAudio = (): void => {};
/** Whether the log already says audio stays off under a policy refusing workers. */
let audioRefusedNoted = false;
let canvas: HTMLCanvasElement | null = null;
let canvasContext: CanvasRenderingContext2D | null = null;
/** A message as the session socket delivers it: a browser event, or the plain record the worker socket and a replay hand over. */
interface SocketMessage {
  data: string | ArrayBuffer;
  /** When the socket's worker received it, on the page's wall clock. */
  at?: number;
}

/** How the session socket closed, as a `CloseEvent` or the worker's record of one carries it. */
interface SocketClose {
  code?: number;
  reason?: string;
  wasClean?: boolean;
}

/** A JSON message from the server on the session socket, by its `type`. */
/** The JSON messages the server sends over the socket, by `type`. */
const SERVER_MESSAGE_TYPES: readonly string[] = ['stream_info', 'stream_stats', 'display_settings', 'server_settings',
  'server_apps', 'print_document', 'file_dialog', 'clipboard_files', 'media_player', 'agents', 'pipeline_status', 'stream_resolution'];

/**
 * Whether a parsed socket message is one the server sends: a known `type`
 * with the fields that type's handler reads.
 * @param value What the message parsed to.
 * @returns True for a message the dispatcher takes.
 */
function isServerMessage(value: unknown): value is ServerMessage {
  if (!isRecord(value) || typeof value.type !== 'string') return false;
  const dimension = (v: unknown): boolean => typeof v === 'number' || typeof v === 'string';
  switch (value.type) {
    case 'stream_info': return isRecord(value.info);
    case 'stream_stats': return isRecord(value.stats);
    case 'display_settings':
    case 'server_settings': return isRecord(value.settings);
    case 'server_apps':
    case 'pipeline_status': return true;
    case 'print_document': return typeof value.name === 'string' && typeof value.size_bytes === 'number';
    case 'file_dialog': return typeof value.id === 'string';
    case 'clipboard_files': return Array.isArray(value.files);
    case 'media_player':
    case 'agents': return typeof value.state === 'string';
    case 'stream_resolution': return dimension(value.width) && dimension(value.height);
    default: return false;
  }
}

/**
 * The page's own WebSocket where the core holds a session socket. Every
 * handler the core installs takes what a MessageEvent, CloseEvent or Event
 * carries, so a WebSocket is a SessionSocket; the DOM's handler properties are
 * typed for their own events, which TypeScript cannot match to the socket
 * worker's narrower ones.
 * @param socket The WebSocket.
 * @returns The same socket, typed as a SessionSocket.
 */
function asSessionSocket(socket: WebSocket): SessionSocket;
function asSessionSocket(socket: unknown): unknown {
  return socket;
}

type ServerMessage =
  | { type: 'stream_info'; info: StreamInfo }
  | { type: 'stream_stats'; stats: StreamSample }
  | { type: 'display_settings' | 'server_settings'; displayId?: string; settings: Record<string, ServerSettingEntry> }
  | { type: 'server_apps'; apps?: unknown }
  | ({ type: 'print_document' } & PrintDocument)
  | { type: 'file_dialog'; id: string }
  | { type: 'clipboard_files'; files: unknown[] }
  | { type: 'media_player' | 'agents'; state: string }
  | { type: 'pipeline_status'; video?: boolean; audio?: boolean }
  | { type: 'stream_resolution'; displayId?: string; width: number | string; height: number | string };

/** What the video worker posts to the page; `ack` alone answers a chunk the page handed it. */
type VideoWorkerMessage = { ack?: boolean } & (
  | { type?: undefined }
  | { type: 'error' | 'presented' | 'resumedFrame' }
  | { type: 'decoderError'; gap?: boolean }
  | { type: 'needKeyframe'; reason: string }
  | { type: 'lostFrame'; id: number }
  | { type: 'decodePace'; fps: number | null }
  | { type: 'decodeStats'; bytes: number; decodeMs: number; frames: number; shown: PresentFigures }
  | { type: 'decodeFacts'; format: VideoPixelFormat | null | undefined; hardware: boolean | null }
  | { type: 'wireFirst'; gen: number }
  | { type: 'wireStats'; chunks: number; frames: number; presents?: number; lastId: number; rows?: Record<string, number>; gen: number }
  | { type: 'wireDims'; w: number; h: number }
  | { type: 'mode'; mode: string; jpegDecode?: boolean; track?: MediaStreamTrack }
);

/** What the worker-held socket's worker posts to the page. */
type SocketWorkerMessage =
  | { type: 'message'; data: string | ArrayBuffer; at?: number }
  | { type: 'buffered'; amount: number }
  | { type: 'audioTick' | 'open' | 'error' }
  | { type: 'pagePong'; key: number }
  | { type: 'webtransport'; outcome: WebTransportOutcome }
  | { type: 'silence'; silent: boolean }
  | ({ type: 'close' } & SocketClose);

/** A decoded JPEG stripe: a frame or a bitmap, closed once drawn, or an image, which has nothing to close. */
type StripeImage =
  | (VideoFrame & { width?: undefined; height?: undefined })
  | (ImageBitmap & { displayWidth?: undefined; displayHeight?: undefined })
  | (HTMLImageElement & { displayWidth?: undefined; displayHeight?: undefined; close?: undefined });

/**
 * The worker in which the entry page began a session ahead of the core, for the
 * first socket to load itself into; one that asks for anything else ends it.
 */
function takeEarlySession(ask: WebTransportAsk | undefined): Worker | null {
  const early = window.__SELKIES_SESSION__;
  // Told to one that is not there yet, too.
  window.__SELKIES_SESSION__ = null;
  if (!early) return null;
  if (ask && !ask.trial && ask.offer === early.offer && Object.keys(ask.headers).length === 0) return early.worker;
  early.worker.terminate();
  return null;
}

/** The number of the ping `WorkerWebSocket.drained` sends, which no page's has. */
const DRAIN_PING = -1;

/** What the socket worker asks the server for a WebTransport session with (`openWebTransport`). */
interface WebTransportAsk {
  /** `/api/webtransport` on the page's own origin, with the query of the socket's URL. */
  offer: string;
  headers: Record<string, string>;
  /** How long the session may take to open, in ms. */
  patience: number;
  /** Whether this page has had one: a server not reached is then waited for rather than asked for a WebSocket. */
  again: boolean;
  /** Whether the session is a trial beside the socket in use: it has to show that its path holds, then waits for `take`, and no WebSocket is opened for it. */
  trial?: boolean;
}

/**
 * Whether a session has opened on this page, whether its socket is one now,
 * and how many attempts in a row came to nothing: an offer whose session did
 * not open, or one that was cut before it had held for RECONNECT_STABLE_MS, as
 * a network cuts it that lets a handshake through and little after it.
 */
let webTransportOpened = false;
let webTransportOn = false;
let webTransportFailed = 0;
/** Whether the socket opened last asked for a session first. */
let webTransportAsked = false;
/**
 * Whether the server's mode is WebTransport, what the last attempt at a session
 * came to, and whether the socket was closed here to go from one transport to
 * the other, whose successor then opens at once.
 */
let webTransportWanted = overWebTransport;
let webTransportOutcome: WebTransportOutcome | null = null;
let changingTransport = false;

/** How long a WebTransport session may take to open before the WebSocket is opened instead. */
const WEBTRANSPORT_PATIENCE_MS = 1500;
/** The longest an attempt at one takes, its offer and twice that patience (`openWebTransport`). */
const WEBTRANSPORT_ATTEMPT_MS = 6000;
/**
 * How long a page that fell back to the WebSocket waits before it tries a
 * session beside it (`planTrial`), twice as long after each trial up to the
 * longest wait. Only a session that held for WEBTRANSPORT_HELD_MS starts the
 * waits over, so a network that keeps cutting them has the page go over less
 * and less often.
 */
const WEBTRANSPORT_TRIAL_MS = 10_000;
const WEBTRANSPORT_TRIAL_MAX_MS = 600_000;
const WEBTRANSPORT_HELD_MS = 300_000;
let webTransportWait = WEBTRANSPORT_TRIAL_MS;
/** How long the socket gone over from may take to say it has nothing more to send, and how long its stream may run on beside the next one's. */
const GO_OVER_DRAIN_MS = 1000;
const GO_OVER_MS = 3000;
/** How soon a socket is asked for again beside a silent session, where the server was not reached. */
const BESIDE_AGAIN_MS = 500;
/** The clipboard contents being sent, whose pieces all have to go down one socket. */
let clipboardSends = 0;

/**
 * The session socket as the client drives it: a `WebSocket`, or the
 * worker-held `WorkerWebSocket`, which has the same face and the routes only
 * a worker can offer.
 */
interface SessionSocket {
  readyState: number;
  binaryType: string;
  readonly bufferedAmount: number;
  onopen: (() => void) | null;
  onmessage: ((ev: SocketMessage) => void) | null;
  onerror: ((ev: object) => void) | null;
  onclose: ((ev: SocketClose) => void) | null;
  send(data: string | ArrayBuffer | ArrayBufferView): void;
  close(code?: number, reason?: string): void;
  /** Starts or stops the worker's link sampling. */
  setStats?(open: boolean): void;
  /** Hands the worker the port video goes to. */
  connectVideo?(port: MessagePort): void;
  /** Sends video down that port, or back to the page. */
  setVideoDivert?(on: boolean, ack: string): void;
  /** Hands the worker the port audio goes to. */
  connectAudio?(port: MessagePort): void;
  /** Tells the worker whether audio is wanted. */
  setAudioActive?(active: boolean): void;
  /** Hands the worker a port whose messages it sends. */
  connectSend?(port: MessagePort): void;
  /** Hands the worker the port camera frames arrive on. */
  connectWebcam?(port: MessagePort): void;
  /** Starts the worker's frame acknowledgements over. */
  resetVideoAck?(): void;
  /** Has the worker send a page's ping, numbered on its own counter. */
  ping?(key: number): void;
  /** Told that a WebTransport session went silent, or speaks again. */
  onsilence?: ((silent: boolean) => void) | null;
}
let websocket: SessionSocket | null;
const pagePings = createPagePings();
/**
 * Sends a page's ping on the session socket: through its worker, which numbers
 * it apart from its own probe, or as it is on a socket read on the page.
 * @param key The ping's number.
 * @returns Whether there was a connection to send it on.
 */
function sendPagePing(key: number): boolean {
  if (websocket?.readyState !== WebSocket.OPEN) return false;
  if (websocket.ping) websocket.ping(key);
  else websocket.send(`_sent,${key}`);
  return true;
}
let clientMode: string | null = null;
let clientRole: string | null = null;
let clientSlot: number | number[] | null | undefined = null;
let isTokenAuthMode = false;
/**
 * Whether this page came to control the session and found every place for that
 * taken. It asks for no more than to watch from then on, so that a place which
 * comes free is not taken by a page whose user does not expect it: a reload asks anew.
 */
let watchesOnly = false;
let audioContext: AudioContext | null;
/** Whether the playback context was suspended as it ran, and has not run since. */
let playbackSuspended = false;
/**
 * Whether the playback context was paused from outside the page, so that sound
 * arriving leaves it paused until the system's own play or the next press in
 * the page (`playOnGesture`).
 *
 * WebKit shows a page that plays sound in the system's media controls and
 * answers a pause there by suspending the running context, which the page
 * learns from the state alone. Sound arriving still resumes a context that is
 * suspended for another reason: by a call, before which the state was
 * `interrupted`; and in an engine without an audio session, where no such
 * control reaches the page and Chromium suspends the context itself as it
 * changes the output device. It resumes a paused one too while the microphone
 * is on, even if that went on after the pause, as the sound may be a call's.
 * @returns Whether it was, and is to stay so.
 */
function playbackPaused(): boolean {
  return playbackSuspended && navigator.audioSession?.type === 'playback';
}
let audioWorkletNode: AudioWorkletNode | null;
let audioGainNode: GainNode;
let currentVolume = 1.0;
/** The highest sample played, after the volume, since `onPageLeave` last took it, and what waits for the worklet's next report of it. */
let peakPlayed = 0;
let peakReported: (() => void) | null = null;
/** Whether an embedder muted playback (`setMute`); a volume it sets ends that. */
let playbackMuted = false;
let audioWorkletProcessorPort: MessagePort | null;
window.currentAudioBufferSize = 0;
/**
 * Concealment counters: zero-filled underrun samples and drop-oldest events
 * reported by the playback AudioWorklet, and the main thread's drop-gate hits.
 */
window.currentAudioUnderrunSamples = 0;
window.currentAudioWorkletDropped = 0;
window.currentAudioDropped = 0;
/** Whether the sound arrives as raw samples; null until some has on this connection. */
let audioArrivesRaw: boolean | null = null;

/**
 * Tells the dashboard how the sound arrives, once it changes.
 * @param raw Whether as raw samples; null for a connection that brought none yet.
 */
function noteAudioCoding(raw: boolean | null): void {
  if (raw === null) audioDecoderWorker?.postMessage({ type: 'forgetCoding' });
  if (raw === audioArrivesRaw) return;
  audioArrivesRaw = raw;
  window.postMessage({ type: 'audioCodingUpdate', pcm: raw }, window.location.origin);
}
/**
 * Track-generator sink: decoded VideoFrames are presented through a `<video>`
 * element (GPU-composited, no per-frame 2D-canvas draw) by
 * MediaStreamTrackGenerator on the main thread (Chromium) or the standard
 * worker-only VideoTrackGenerator whose track is transferred back here.
 * Full-frame video only; JPEG, and browsers with neither generator, keep the
 * canvas path.
 */
let videoElement: HTMLVideoElement | null = null;
let videoFrameWriter: WritableStreamDefaultWriter<VideoFrame> | null = null;
let videoTrack: MediaStreamTrack | null = null;
let mstgActive = false;
let mstgLastGeom: string | null = null;
/**
 * Consecutive frames the generator sink dropped for backpressure. A generator
 * whose consumer stopped pulling (a hide/resume starve) stays backpressured
 * forever, so the sink is rebuilt once the count reaches
 * `SINK_STALL_DROP_LIMIT`; any successful write resets it.
 */
let mstgConsecutiveDrops = 0;
const SINK_STALL_DROP_LIMIT = 30;
/**
 * Handoff gate: the main canvas is hidden only once the takeover sink has
 * provably rendered a frame (requestVideoFrameCallback for a `<video>`, a
 * one-time `presented` message for the worker's OffscreenCanvas). Hiding it on
 * the first write flashes black, since the first track frame can arrive before
 * the `<video>` renders and the worker draws asynchronously. `sinkRevealGen`
 * invalidates stale callbacks across deactivate/re-activate.
 */
let mstgRendered = false;
let videoWorkerRendered = false;
let sinkRevealGen = 0;
/** The first frame after a hidden tab's pause (lib/resumed-frame.ts). */
const resumedFrame = createResumedFrame();
/** Whether the browser refused to start the `<video>` sink, until a gesture starts it. */
let sinkPlayRefused = false;
/**
 * Set by the canvas-style writers (applyManualCanvasStyle, resetCanvasStyle,
 * updateCanvasImageRendering); the present paths re-mirror the canvas box onto
 * the `<video>` or worker canvas only while it is set, instead of serializing
 * cssText every frame.
 */
let canvasGeomDirty = true;
let jpegStripeRenderQueue: { image: StripeImage; startY: number; frameId: number; order: number; at: number }[] = [];
/** Numbers the JPEG stripes this page decodes as they arrive, which is the order a row's are drawn in: frame ids start over with every stream. */
let jpegStripesArrived = 0;
/**
 * The newest JPEG stripe of each row the page took itself, as it came, oldest
 * first. A still screen sends a row once, so what came before the video worker
 * was ready is handed over as its divert turns on.
 */
const jpegStripesTaken = new Map<number, ArrayBuffer>();
/** JPEG stripes handed to a decoder that have not reached the queue yet. */
let jpegStripeDecodesPending = 0;
let isVideoPipelineActive = true;
let isAudioPipelineActive = true;
/** Audio paused only because this page streamed the second display; restored on primary. */
let audioPausedForSecondary = false;
let isMicrophoneActive = false;
/** A device switch waiting to reopen the microphone. */
let microphoneSwitchTimer: ReturnType<typeof setTimeout> | null = null;
let isWebcamActive = false;
let isGamepadEnabled: boolean;
let lastReceivedVideoFrameId = -1;
/** When that id arrived, so an ack can report how long it was held. */
let lastReceivedVideoFrameAt = 0;
/** Newest id the page path acked, and when: an unchanged one repeats on the heartbeat. */
let lastAckSentId = -1, lastAckSentAt = 0;
/**
 * When a decoded video frame was last presented, on any path (worker or page, JPEG or
 * full-frame). The no-output watchdog reads it to tell a decoder that produces nothing from
 * a still screen that sends nothing. `NO_OUTPUT_WATCHDOG_MS` is the grace it allows chunks to
 * flow with no frame out before it trips the software-decode retry.
 */
let lastVideoOutputAt = 0;
let lastVideoChunkAt = 0;
let noOutputStalledSince = 0;
const NO_OUTPUT_WATCHDOG_MS = 4000;
/** When this page first asked the engine to take a stream decoder's configuration; 0 until then. */
let firstConfigAskedAt = 0;
let initializationComplete = false;
let audioEnabled = true;
/**
 * Pipelines the user has toggled on this connection. The session's start
 * policy (the server's `*_on_start` settings) is applied once per connection,
 * by `applyStartPolicy` on its first server_settings payload, and never over
 * a choice already made here.
 */
let pipelinesToggledByUser = new Set();
/** Whether this connection's first server_settings payload has been applied.
 * The initial audio request waits for it, so a policy of audio off acts
 * before anything was requested rather than stopping a stream just started. */
let serverSettingsReceived = false;
/** The last server_settings payload, posted again when the display's settings change under the dashboards. */
let lastServerSettings: Record<string, ServerSettingEntry> | null = null;
/** Initialization wanted audio before the settings payload arrived; the
 * payload handler resolves it. */
let pendingInitialAudioStart = false;
let microphoneEnabled = true;
let webcamEnabled = true;
let webcamCapture: WebcamCapture | null = null;
/** Set when a capture the server asked for was refused, so a session whose user said no is
 * not asked again at every demand; the user's own toggle clears it. */
let micDemandRefused = false;
let webcamDemandRefused = false;
/** Codec the webcam uplink is encoding with, or null while idle. The frames
 * themselves go worker to worker over a port, so this is the only place the
 * page can say what they are. */
Object.defineProperty(window, 'webcamCodec', {
  configurable: true,
  get: (): string | null | undefined => (webcamCapture ? webcamCapture.codec : null),
});
// webcam_encoder: the server default, overridden by the stored choice unless locked.
let webcamEncoderPreference = 'auto';
// webcam_max_bitrate in bits per second, the rate the uplink's encoder targets:
// the server's alone, as over WebRTC, where it is the offer's ceiling on the
// camera; undefined until a server_settings payload names it.
let webcamMaxBitrate: number | undefined;
// webcam_width and webcam_height, the size the browser's camera is asked for.
let webcamSize = webcamSizeOf({});
let preferredWebcamDeviceId: string | null = null;
let displayId = 'primary';
let displayPosition = 'right';
/** This page switched to the second display in the same window; it keeps its own density
 * instead of the separate-window secondary's copy of the primary's published scale. */
let sameWindowSecondary = false;
/**
 * Stored settings sent to the server only where they are a choice
 * (`storedChoice`): picked by the user, or the display's while the tab holds
 * it. The core stores every value it applies, so another one may be the echo
 * of a default an older dashboard derived under rules it no longer runs, which
 * sent at connect would set the server's cleanup against what the dashboard
 * shows, or of the threads the server defaulted for the encoder the display
 * ran, which sent would pin them through a later encoder change. One this
 * page's dashboard posted is its own, derived under the rules it runs now, and
 * goes whatever the marker (`postedExplicitOnly`).
 */
const EXPLICIT_ONLY_SETTINGS = ['use_paint_over_quality', 'cpu_encode_threading'];
/** The explicit-only settings this page's dashboard has posted. */
const postedExplicitOnly = new Set();
/** Whether a stored setting is sent to the server. */
const sendsStored = (key: string): boolean => !EXPLICIT_ONLY_SETTINGS.includes(key) || storedChoice(prefixedStorageKey, key) !== null
    || (postedExplicitOnly.has(key) && !isHeldSetting(prefixedStorageKey, key));

const PER_DISPLAY_SETTINGS = [
    'framerate', 'video_crf', 'video_fullcolor', 'video_10bit',
    'video_streaming_mode', 'jpeg_quality', 'paint_over_jpeg_quality', 'use_cpu', 'cpu_encode_threading',
    'video_paintover_crf', 'video_paintover_burst_frames', 'use_paint_over_quality', 'video_lossless_still',
    'manual_resolution', 'manual_width', 'manual_height',
    'encoder', 'scaleLocallyManual', 'use_browser_cursors', 'rate_control_mode',
    'video_bitrate', 'force_aligned_resolution', 'scaling_dpi'
];
let micStream: MediaStream | null = null;
/**
 * The microphone start under way, which a permission prompt holds for as long
 * as the user takes, as `{withdrawn}`: a stop meanwhile withdraws it.
 */
let micPending: { withdrawn: boolean; } | null = null;
let micAudioContext: AudioContext | null = null;
let micSourceNode: MediaStreamAudioSourceNode | null = null;
let micWorkletNode: AudioWorkletNode | null = null;
let micEncodeWorker: Worker | null = null;
/** Opus bitrate the microphone encoder is configured with, and the figure the stats report. */
const MIC_BITRATE = 32000;
/**
 * The sink description `announceSink` last settled on, which the stats report.
 * Each is a name followed by why it was taken, so the name alone is the part
 * before the dash or the semicolon.
 */
let currentSink = '';
let preferredInputDeviceId: string | null = null;
/**
 * The microphone last captured, which the browser may have let the user choose
 * in its own prompt. A start the page makes by itself (a reconnect, the
 * session's demand) opens it again, or the default one where it is gone; a press
 * of the control forgets it.
 */
let lastInputDeviceId: string | undefined;
let preferredOutputDeviceId: string | null = null;
let metricsIntervalId: number | null = null;
let backpressureIntervalId: number | null = null;
/**
 * The session socket's reconnect ladder (`scheduleReconnect`): the pending
 * attempt, whether it reloads the page rather than reconnecting in place, the
 * attempts since the socket last held for RECONNECT_STABLE_MS, the sockets in
 * a row an answering server never opened, when the current socket opened, and
 * the entry page's validators as this page loaded them.
 */
let reconnectTimer: number | null = null;
let reconnectByReload = false;
let reconnectAttempts = 0;
let reconnectUnopened = 0;
let socketOpenedAt = 0;
let entryPageValidators: string | null = null;
/** Opens a new session socket with every handler bound; set by initWebsockets. */
let reopenSessionSocket: (() => void) | null = null;
/** Initializes the playback audio pipeline for a switch back to the primary display; set by initWebsockets. */
let resumeAudioForPrimaryDisplay: (() => void) | null = null;
/**
 * First in-place reconnect after a drop, doubled per attempt up to
 * RECONNECT_MAX_MS: an attempt is one GET while the server is away, so a
 * short ceiling costs it nothing and shortens the wait once it is back.
 */
const RECONNECT_FIRST_MS = 400;
const RECONNECT_MAX_MS = 1000;
/** How long a new socket may stay connecting before the attempt counts as failed. */
const RECONNECT_OPEN_MS = 5000;
/** How long a socket has to stay open for its drop to start the ladder over. */
const RECONNECT_STABLE_MS = 10000;
/** Sockets in a row an answering server never opens before the page reloads instead. */
const RECONNECT_UNOPENED_MAX = 3;
/**
 * A reconnect in place under way, from the drop to the next socket's first
 * frame: the picture holds, the playback pipeline keeps running, and the
 * notice and the rest of the teardown wait RECONNECT_NOTICE_MS
 * (`reconnectNoticeTimer`), most reconnects landing sooner. A socket whose
 * MODE has come by then has landed even without a frame, which a paused
 * video, such as a hidden tab's, never sends: the reconnect ends there and
 * keeps the pipelines the new socket already joined, the notice showing
 * only while video is on and its first frame late. What the user
 * chose of the pipelines rides along in `carriedPipelines` for the next
 * socket, and input in `heldInput` from `inputHeldSince` on.
 */
let reconnectingInPlace = false;
/**
 * Whether the current socket's MODE has come. Until it does, a reconnect in
 * place ends only by its notice timer: the last socket's frames, still
 * decoding or queued when it closed, paint on and are not the next stream
 * starting, and a reconnect they ended would have that MODE show the notice.
 */
let modeSinceOpen = false;
/** Whether this page's opening words, its SETTINGS among them, are out on the current socket. */
let greeted = false;
let reconnectNoticeTimer: number | null = null;
let carriedPipelines: { toggled: Set<unknown>; video: boolean; audio: boolean; microphone: boolean; webcam: boolean; } | null = null;
let heldInput: { message: string; at: number }[] = [];
let inputHeldSince = 0;
const RECONNECT_NOTICE_MS = 1500;
/** How long after a drop input is held for the next socket; held longer, only a key's release still goes. */
const INPUT_HOLD_MS = 2000;
/**
 * Watchdog for a START_VIDEO lost while the tab was hidden, which would leave a
 * black stream. Armed when the tab becomes visible, cleared on the first
 * VIDEO_STARTED or video chunk.
 */
let startVideoWatchdogTimer: number | null = null;
let startVideoWatchdogAttempts = 0;
const START_VIDEO_WATCHDOG_MS = 3000;
const START_VIDEO_WATCHDOG_MAX_ATTEMPTS = 3;
/**
 * How long a tab that just became visible waits for a frame before treating
 * the stream as stopped rather than idle.
 */
const VISIBLE_FRAME_PROBE_MS = 2500;
/**
 * Shared-mode stall watchdog. A shared viewer's stream can die mid-session
 * without notification (the controller's tab-hide stops the broadcast
 * encoder) after the one-shot START_VIDEO watchdog is already cleared. While
 * visible, ready, and unpaused, a gap in video chunks resends START_VIDEO (the
 * server restarts a dead capture and gives a page that lacks a frame its key
 * frame; one that lacks none, on a still screen, gets no answer and costs none),
 * at growing intervals up to the shortest the server takes.
 */
let sharedStallWatchdogId: number | null = null;
let sharedDecoderUnavailableNoticed = false;
let lastSharedVideoChunkTime = 0;
let sharedStallRecoveryAttempts = 0;
let sharedStallNextRecoveryTime = 0;
const SHARED_STALL_TIMEOUT_MS = 3000;
const SHARED_STALL_MAX_BACKOFF_MS = 6000;
const METRICS_INTERVAL_MS = 500;
/**
 * Worklet depth past which the page's own audio relay drops packets: the
 * playback worklet's drop-oldest ceiling, so the relay never holds the queue
 * under a target the worklet deepens to.
 */
const AUDIO_RELAY_CEILING_MS = 80;
/**
 * The playback AudioContext, at the rate every Opus packet decodes to and PCM
 * is captured at. Chromium grants a hint of 0 as the smallest output buffer the
 * platform runs, where the default, `interactive`, is the platform's usual one:
 * 128 samples for 512 on Linux, 128 for 256 on macOS, and on Windows the audio
 * driver's shortest period, where it has one shorter than 10 ms. Gecko and
 * WebKit take the hint and do nothing with it.
 * @param lowLatency Whether to ask for that smallest buffer.
 * @returns The context's options.
 */
const playbackContextOptions = (lowLatency: boolean): AudioContextOptions => ({ sampleRate: 48000, latencyHint: lowLatency ? 0 : 'interactive' });
/**
 * Whether to ask the browser for its smallest output buffer
 * (`audio_low_latency_hint`): off until the setting is on.
 * @returns True where the setting is on.
 */
const wantsLowLatencyAudio = (): boolean => window['audio_low_latency_hint'] === true;

/**
 * The sound the player never lets its reserve shrink under, in milliseconds
 * (lib/audio-buffer.ts): this page's `audio_target_buffer_ms`, its own pick or
 * the server's value.
 * @returns 0 where it is the packet's own duration.
 */
const audioReserveMs = (): number => audioReserveFor(Number(window['audio_target_buffer_ms'] ?? getFloatParam('audio_target_buffer_ms', 0)));
/**
 * What the server's marks on 0x09 pieces say of the audio's path, each for
 * AUDIO_PATH_HOLD_MS after the newest piece so marked: 'starved' (flag 0x04, a
 * paced path takes three times longer to carry the frame than the player
 * holds), 'narrowed' (flag 0x08 alone, longer than the player holds), else
 * 'wide'. Starved, the playback worklet may deepen past its ceiling to
 * AUDIO_STARVED_CEILING_MS less 20 ms of slack, the drop-oldest ceiling and
 * the page's relay at AUDIO_STARVED_CEILING_MS. Once the path is wide again,
 * the worklet goes back to the depth it held before it narrowed. A path only
 * narrowed is not deepened for: there a deeper player only plays later.
 */
type AudioPath = 'wide' | 'narrowed' | 'starved';
const AUDIO_PATH_HOLD_MS = 1000;
/** How long a socket's sound has to be still before the next one's is taken whatever its packets say. */
const AUDIO_LINE_OVER_MS = 60;
const AUDIO_STARVED_CEILING_MS = 270;
/** When the page's own reader last joined a piece marked starved, and narrowed (the socket worker keeps its own). */
let pageStarvedAt = -Infinity, pageNarrowedAt = -Infinity;
/** What the decoder last told of the path the socket worker reads. */
let decoderSaysPath: AudioPath = 'wide';
/** The path the page's own reader reads now. */
const pageReadsPath = (): AudioPath => {
  const now = performance.now();
  if (now - pageStarvedAt < AUDIO_PATH_HOLD_MS) return 'starved';
  return now - pageNarrowedAt < AUDIO_PATH_HOLD_MS ? 'narrowed' : 'wide';
};
/** The worklet depth past which the page's relay drops audio: the worklet's own drop-oldest ceiling, over the reserve the user picked. */
const audioRelayCeiling = (): number => (decoderSaysPath === 'starved' || pageReadsPath() === 'starved'
  ? AUDIO_STARVED_CEILING_MS : AUDIO_RELAY_CEILING_MS + audioReserveMs());
/**
 * The URL an AudioWorklet loads `code` from. A data: URL: WebKit's worklet
 * thread asks the main thread for a Blob URL's origin and waits, while its
 * GStreamer ports start the audio destination with the main thread waiting on
 * the worklet thread, which deadlocks the page.
 * @param code The module's source.
 * @returns
 */
const workletModuleURL = (code: string): string => `data:text/javascript;charset=utf-8,${encodeURIComponent(code)}`;
const BACKPRESSURE_INTERVAL_MS = 50;
/**
 * How often an unchanged frame id is re-acked. The server reads a frame left
 * unanswered for four seconds as a stalled client, and a damage-gated capture
 * sends nothing while the screen is still, so the repeat is what tells an idle
 * client apart from a dead one; the server takes only the first ack of an id
 * as a round trip. For this long after a frame arrived the id is re-acked on
 * every tick instead: each ack carries this clock as it left, and the server
 * tells a path that stopped delivering from one whose answers are held up on
 * their way back by the acks that keep coming while no frame does.
 */
const ACK_HEARTBEAT_MS = 1000;
/** How often the socket worker re-reports a draining send buffer. */
const BUFFERED_DRAIN_MS = 20;
/**
 * How long the socket's `bufferedAmount` stays above what the worker already
 * knows went out before the worker sends a `_sent,<n>` probe, and how long an
 * unanswered probe waits before the next.
 */
const SENT_PROBE_BUSY_MS = 250;
const SENT_PROBE_RETRY_MS = 2000;
/**
 * Raw bytes per clipboard chunk, before base64 expansion, and the socket
 * backlog a transfer waits below before queueing the next.
 *
 * Sized for latency, not capacity: the microphone and every input event share
 * this one ordered socket, and together these bound what they can find queued
 * ahead of them. Well under any server receive ceiling, so the advertised one
 * is not consulted. The chunk is a multiple of 3, to concatenate as base64.
 */
const CLIPBOARD_CHUNK_SIZE = 16383;
const CLIPBOARD_BACKLOG_BYTES = 64 * 1024;
/** Backlog re-check interval; the socket worker re-reports as the socket drains. */
const CLIPBOARD_BACKLOG_POLL_MS = 20;
window.manual_resolution = false;
let manual_width: number | null = null;
let manual_height: number | null = null;
let originalWindowResizeHandler: (() => void) | null = null;
let handleResizeUI_globalRef: (() => void) | null = null;
/** One stripe's decoder and what it is waiting on. */
interface StripeDecoder {
  decoder: VideoDecoder;
  /** What the decoder is configured with, once the engine has taken it. */
  config: VideoDecoderConfig | null;
  /** Chunks that arrived before the decoder was configured. */
  pendingChunks: EncodedVideoChunkInit[];
  width: number;
  height: number;
  /** Whether the stream is length-prefixed, carrying its parameter sets in `description`. */
  framed: boolean;
  description: Uint8Array | null | undefined;
  hasReceivedKeyframe: boolean;
}
/**
 * The page's full-frame video decoder, keyed by the stripe Y its frames
 * carry, which for a full frame is always 0.
 */
let vncStripeDecoders: Record<string, StripeDecoder> = {};
let stripeDecodeSoftErrors: Record<string, { count: number; last: number }> = {};
let wakeLockSentinel: WakeLockSentinel | null = null;
let currentEncoderMode = 'h264enc';
/**
 * Whether an encoder wire value streams video, whole frames through one
 * decoder, rather than JPEG stripes.
 */
const isVideoEncoder = (mode: string): boolean => mode !== 'jpeg';
let useCssScaling = false;
/** Whether the server runs on Wayland, as the last display-config update named it. */
let serverWayland = false;
/** Whether the session takes a touchpad's scroll as a finger's (the display config's `finger_scroll`). */
let serverFingerScroll = false;
/** Whether the session takes a pen's pressure, tilt and eraser (the display config's `pen`). */
let serverPen = false;
/** Whether the session takes fingers as a touchscreen's contacts (the display config's `touch`). */
let serverTouch = false;
/** Whether the session's gamepad slots take a pad's motion (the display config's `gamepad_motion`). */
let serverGamepadMotion = false;
/** Stream pixels per CSS pixel this page requests and draws at (lib/stream-density.ts). */
function streamDensity(): number {
  return streamDensityOf({ useCssScaling, localScale: scalingDPI / 96, manual: window.manual_resolution,
                           displayId: sameWindowSecondary ? 'primary' : displayId, layouts: latestDisplayLayouts,
                           shared: isSharedMode, wayland: serverWayland });
}
/** The density the last request was built on; a change re-requests on a secondary. */
let appliedStreamDensity = 0;
/** The density the last SETTINGS reported as the display scale. */
let reportedStreamDensity = 0;
/** The last automatic request, as stream pixels and the CSS size it was built from. */
let lastRequestedStreamRes: number[] | null = null;
/**
 * The operator's floor on the shorter side of an automatic request
 * (`resize_min_short_side`); 0 for none. Stored as it arrives and read back on
 * load, so a reload's first request is already floored rather than shrinking
 * the live desktop until the settings come.
 */
let resizeMinShortSide = 0;
/**
 * Hands the density to the input layer and, on a secondary whose density
 * moved (a HiDPI or UI-scaling change, or on X11 the primary's scale),
 * requests the stream at it again.
 */
function followStreamDensity(): void {
  const density = streamDensity();
  if (window.webrtcInput && window.webrtcInput.setStreamDensity) {
    window.webrtcInput.setStreamDensity(density);
  }
  const changed = appliedStreamDensity > 0 && Math.abs(density - appliedStreamDensity) > 1e-6;
  appliedStreamDensity = density;
  if (changed && displayId !== 'primary' && !window.manual_resolution && handleResizeUI_globalRef) {
    console.log(`Stream density changed: ${density}.`);
    handleResizeUI_globalRef();
  }
}
let trackpadMode = false;
let scalingDPI = 96;
/**
 * Derives the default `scaling_dpi` (lib/stream-density.ts): from the local
 * display scaling, so the remote desktop's UI matches the local one, or from a
 * manual resolution, which is a framebuffer of its own that the local screen
 * says nothing about. A stored pick overrides either.
 * @returns
 */
function autoDeriveDpi(): number {
  return window.manual_resolution
    ? resolutionScalingDpi(manual_width!, manual_height!)
    : autoScalingDpi();
}

/**
 * The DPI the desktop is asked for: 96 under CSS scaling, where the pick
 * divides the requested resolution instead (lib/stream-density.ts).
 *
 * A manual resolution is the exact framebuffer either way -- a HiDPI toggle
 * must not swing the size the operator asked for -- so there is nothing for
 * the pick to divide there and it governs the desktop, HiDPI or not. Applying
 * it once is not the double scaling that CSS scaling had: the request it would
 * have divided is fixed.
 * @returns
 */
function effectiveScalingDpi(): number {
  return (useCssScaling && !window.manual_resolution) ? 96 : scalingDPI;
}

/**
 * Re-derives `scaling_dpi` while it sits on its automatic default; a stored
 * value is the dashboard's explicit pick and is left alone. The new value is
 * posted as `scalingDpiFollowed` so the dashboards show it.
 * @param reason What changed, for the log.
 * @returns Whether the derived value moved; the caller pushes it.
 */
function followDerivedDpi(reason: string): boolean {
  if (isSharedMode) return false;
  if (getStringParam('scaling_dpi', null) !== null) return false;
  const derived = autoDeriveDpi();
  if (derived === scalingDPI) return false;
  scalingDPI = derived;
  console.log(`DPI follows ${reason}: scaling_dpi -> ${derived}.`);
  window.postMessage({ type: 'scalingDpiFollowed', value: derived }, window.location.origin);
  return true;
}

let lastFollowedDpr = window.devicePixelRatio || 1;
/**
 * Follows a live devicePixelRatio change while `scaling_dpi` sits on its
 * automatic default, re-deriving and pushing it so the remote UI density
 * matches the display the window is on. Called from the resize handler and
 * the density watcher: an OS scaling change can surface as either, and an
 * emulated one as neither, which only the watcher's poll sees.
 * @returns
 */
function maybeFollowDpr(): void {
  const dpr = window.devicePixelRatio || 1;
  if (dpr === lastFollowedDpr) return;
  lastFollowedDpr = dpr;
  if (followDerivedDpi('devicePixelRatio changed')) {
    sendFullSettingsUpdateToServer('devicePixelRatio changed');
  }
}

/** The watch over which screen the window is on, while input is initialized. */
let screenWatch: ScreenWatch | null = null;
/**
 * Applies the scaling picks of the screen the window moved to: the
 * operator's `scaling_dpi`, else its stored UI-scaling pick, else the derived
 * default, and its HiDPI choice off the shared ladder (lib/screen-scaling.ts
 * keys both per screen). A HiDPI change goes through `setUseCssScaling`,
 * which re-requests the stream and pushes the settings with the new DPI; a
 * DPI change alone is pushed here. Neither is stored, since the keys now name
 * the new screen and hold its own picks. The values in force are posted as
 * `screenScalingChanged` for the dashboards. Viewers change nothing.
 * @param screenId The screen the window is on now.
 * @param previous The screen it was on.
 */
function followScreenScaling(screenId: string, previous: string): void {
  if (isSharedMode || clientRole === 'viewer') return;
  const dpr = window.devicePixelRatio || 1;
  if (dpr !== lastFollowedDpr) clearPinnedStreamFit(canvas?.parentElement);
  const dpi = operatorScalingDpi(lastServerSettings)
    ?? (getStringParam('scaling_dpi', null) !== null ? getIntParam('scaling_dpi', 96) : autoDeriveDpi());
  const css = lastServerSettings ? resolvedCssScaling(lastServerSettings) : getBoolParam('useCssScaling', false);
  lastFollowedDpr = dpr;
  console.log(`Screen changed from ${previous} to ${screenId}: scaling_dpi ${dpi}, HiDPI ${css ? 'off' : 'on'}.`);
  const dpiChanged = dpi !== scalingDPI;
  scalingDPI = dpi;
  window.postMessage({ type: 'screenScalingChanged', scaling_dpi: dpi, use_css_scaling: css }, window.location.origin);
  if (css !== useCssScaling) {
    receiveMessage({ origin: window.location.origin, data: { type: 'setUseCssScaling', value: css, persist: false } });
  } else if (dpiChanged) {
    followStreamDensity();
    if (useCssScaling && !window.manual_resolution && typeof handleResizeUI_globalRef === 'function') {
      handleResizeUI_globalRef();
    }
    sendFullSettingsUpdateToServer('screen changed');
  }
}
let antiAliasingEnabled = true;
let clipboard_in_enabled = true;
let clipboard_out_enabled = true;
/** Whether the clipboard follows every change on its own, or only when asked. */
let clipboard_seamless = true;
/**
 * The cursor-rendering preference in force: seeded from localStorage at init,
 * then updated by a dashboard pick (persisted) or a server-pushed value (not
 * persisted, so a later server-side change stays re-pushable).
 */
let use_browser_cursors = true;
/**
 * Applies the cursor preference to the input handler, forced to browser
 * cursors whenever a second display is involved, and posts the value in
 * effect as `effectiveCursorState` so the dashboard toggle reflects the
 * override rather than the preference alone.
 */
function applyEffectiveCursorSetting(): void {
    const userPreference = use_browser_cursors;
    const isMultiMonitorActive = (displayId !== 'primary' || (displayId === 'primary' && isSecondaryDisplayConnected));
    const finalSetting = isMultiMonitorActive ? true : userPreference;
    if (window.webrtcInput && typeof window.webrtcInput.setUseBrowserCursors === 'function') {
        console.log(`Applying effective cursor setting. Multi-monitor: ${isMultiMonitorActive}, User Pref: ${userPreference}, Final: ${finalSetting}`);
        void window.webrtcInput.setUseBrowserCursors(finalSetting);
    }
    try {
        window.postMessage({ type: 'effectiveCursorState', value: finalSetting }, window.location.origin);
    } catch (e) { /* postMessage unavailable */ }
}
/** How far the trackpad moves the pointer: the dashboards' pick, persisted here. */
let trackpadSpeed = 1;
/** Applies the trackpad speed to the input handler. */
function applyTrackpadSpeed(): void {
    if (window.webrtcInput && typeof window.webrtcInput.setTrackpadSpeed === 'function') {
        window.webrtcInput.setTrackpadSpeed(trackpadSpeed);
    }
}
/** Whether a one-finger drag in direct touch scrolls: the dashboards' toggle, persisted here. */
let touchScroll = false;
/** Whether pads play a game's rumble: the dashboards' toggle, persisted here. */
let gamepadRumble = true;
/** Applies the rumble toggle to the input handler. */
function applyGamepadRumble(): void {
    if (window.webrtcInput && typeof window.webrtcInput.setGamepadRumble === 'function') {
        window.webrtcInput.setGamepadRumble(gamepadRumble);
    }
}
/**
 * Whether the client keeps its own chords. Resolved off the stream like the
 * other keyboard settings, since an application in the session may bind the
 * same chords whether or not a settings panel ever mounts.
 */
let keyboardShortcuts = true;
/** Applies the chord setting to the input handler. */
function applyKeyboardShortcuts(): void {
    if (window.webrtcInput && typeof window.webrtcInput.setShortcutsEnabled === 'function') {
        window.webrtcInput.setShortcutsEnabled(keyboardShortcuts);
    }
}
/** Publishes the real viewport height as the `--vh` CSS unit (mobile browser chrome excluded). */
function setRealViewportHeight(): void {
  const vh = window.innerHeight * 0.01;
  document.documentElement.style.setProperty('--vh', `${vh}px`);
}
/** One id per multipart clipboard transfer. */
let clipboardTransferCounter = 0;
const clipboardWorker = new ClipboardWorkerBridge();
/**
 * PNG-normalizes an image on the worker, which is where the decode and
 * re-encode of a large one belong; the page's own canvas covers a worker that
 * cannot do it.
 */
const reencodePngOffThread = (blob: Blob): Promise<Blob> => clipboardWorker.reencodePng(blob).then((r: { result: Blob; mimeType: string; byteLength: number; }): Blob => r.result);
let enable_binary_clipboard = true;
/**
 * Server-clipboard cache, change-only sync, and Ctrl/Cmd+C request queue
 * (lib/clipboard-sync.ts); the send hook late-binds `websocket`.
 */
/**
 * Whether this is a Chromium engine (not the WebKit-backed iOS Chrome): the
 * userAgentData brands are the authoritative signal, `window.chrome` the
 * fallback for older engines.
 */
const isChromium = ((): boolean => {
  const isIOS = /iPad|iPhone|iPod/.test(navigator.userAgent) ||
                (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const isFirefox = /Firefox|FxiOS/.test(navigator.userAgent);
  const isCriOS = /CriOS/.test(navigator.userAgent);
  const brands = (navigator.userAgentData && navigator.userAgentData.brands) || [];
  const isChromiumBrand = brands.some((b: { brand: string; version: string; }): boolean => /Chromium|Google Chrome/.test(b.brand));
  const hasChromeObj = typeof window.chrome !== 'undefined';
  return (isChromiumBrand || hasChromeObj) && !isIOS && !isFirefox && !isCriOS;
})();
/** The still screen's exact pixels over whichever sink shows the stream (lib/still-overlay.ts). */
const stillOverlay = createStillOverlay(() => [canvas, videoWorkerCanvas, videoElement], isChromium, (): void => {
  if (websocket?.readyState === WebSocket.OPEN) websocket.send('_still,lost');
});

const clipboardSync = createClipboardSync({
    isChromium,
    canRead: (): boolean => !!clipboard_in_enabled,
    sendRequest: (): void => {
        if (websocket && websocket.readyState === WebSocket.OPEN) {
            websocket.send('REQUEST_CLIPBOARD');
        }
    },
    digestBytes: async (buf: ArrayBuffer): Promise<ClipboardDigest> => {
        const { byteLength, hash } = await clipboardWorker.hashBytes(buf);
        return digestedPayload(byteLength, hash);
    }
});
/**
 * Retry queue for clipboard writes pushed by the server: a write the engine
 * refuses (no focus, no user activation) waits for the next gesture.
 */
const deferredClipboardWriter = createDeferredClipboardWriter();
/** The server-to-client clipboard and connect-time cache-only fetch (`cr`) tracking, shared with the WebRTC core. */
const incomingClipboard = createIncomingClipboard({
  worker: clipboardWorker,
  clipboardSync,
  writer: deferredClipboardWriter,
  toPng: reencodePngOffThread,
  canWriteLocal: (): boolean => clipboard_out_enabled && clipboard_seamless,
  binaryEnabled: (): boolean => enable_binary_clipboard,
  isChromium,
  onPreview: (text: string, secret: boolean | undefined): void => window.postMessage(clipboardPreviewMessage(text, secret), window.location.origin),
  onImageWritten: (mime: string): Promise<void> => {
    console.log(`Successfully wrote image (${mime}) from server to local clipboard.`);
    window.postMessage({
      type: 'clipboardContentUpdate',
      text: `Image (${mime}) received from session and copied to clipboard.`,
    }, window.location.origin);
    return clipboardSync.captureLocalImageSig();
  },
  onImageWriteFailed: (err: Error): void => notifyClipboardImageWriteFailed(err),
});
const taggedClipboardFetch = createTaggedClipboardFetch();
const armTaggedClipboardReply = (): void => taggedClipboardFetch.arm();
const consumeInitClipboardFetch = (): boolean => taggedClipboardFetch.consume();
/** Local-to-server clipboard sync, built with the connection; the dashboard's own pushes go through it. */
let localClipboardSender: LocalClipboardSender | null = null;

/**
 * Sends content the user named (the clipboard box, the image upload) so it
 * outranks the focus read. Refused before the connection builds the sender.
 * @param data
 * @param [mime]
 * @param [onSkip] Told why nothing was sent.
 * @returns
 */
function sendExplicitClipboard(data: string | ArrayBuffer | Blob, mime?: string, onSkip?: ClipboardSkip): Promise<void> {
  if (!localClipboardSender) {
    if (onSkip) onSkip('not connected', 'clipboardSkipNotConnected');
    return Promise.resolve();
  }
  return localClipboardSender.sendExplicit(data, mime, onSkip);
}

let detectedSharedModeType: string | null = null;
let playerInputTargetIndex: number | undefined = 0;

const urlParams = new URLSearchParams(window.location.search);
const authToken = getSessionToken();

/**
 * The page hash's keyword selects the role: `#display2[-position]` is the
 * secondary display in every auth mode (a token-authenticated page that
 * connected as `primary` would supersede the page already holding it), and
 * without a token `#shared` and `#player2` to `#player4` are the shared-viewer
 * roles. A session token riding the hash beside it is not part of the keyword.
 */
const hash = urlFragmentKeyword();
const hashDisplay = /^#display((?:[1-9]\d+|[2-9]))(?:-(left|right|up|down|duplicate|shared))?/.exec(hash);
const hashDisplayShared = hashDisplay?.[2] === 'shared';
const queryDisplay = queryDisplayId();
const viewOnlyQuery = queryViewOnly();
if (hashDisplay) {
    displayId = `display${hashDisplay[1]}`;
    if (hashDisplay[2] && !hashDisplayShared) displayPosition = hashDisplay[2];
} else if (queryDisplay) {
    displayId = queryDisplay;
} else if (hash === '') {
    const stored = selectedDisplayId();
    if (stored && isDisplayId(stored) && stored !== 'primary') {
        // A tab that switched displays in place keeps its monitor on reload
        // without carrying a display keyword in the URL.
        displayId = stored;
        displayPosition = 'right';
        sameWindowSecondary = true;
    }
}
audioPausedForSecondary = displayId !== 'primary';

if (viewOnlyQuery) {
    detectedSharedModeType = 'shared';
    playerInputTargetIndex = undefined;
}
if (authToken) {
    isTokenAuthMode = true;
    console.log("Client is running in Token Authentication mode.");
} else {
    if (hash === '#shared' || hashDisplayShared) {
        detectedSharedModeType = 'shared';
        playerInputTargetIndex = undefined;
    } else if (hash === '#player2') {
        detectedSharedModeType = 'player2';
        playerInputTargetIndex = 1;
    } else if (hash === '#player3') {
        detectedSharedModeType = 'player3';
        playerInputTargetIndex = 2;
    } else if (hash === '#player4') {
        detectedSharedModeType = 'player4';
        playerInputTargetIndex = 3;
    }
}
/** Shared-viewer handshake state: `idle`, `ready`, or `error`. */
let sharedClientState = 'idle';
/**
 * Whether this shared viewer paused its own video feed on tab-hide; the server
 * drops just this socket from the broadcast while control, cursor, and audio stay.
 */
let sharedVideoPaused = false;
let isSharedMode = detectedSharedModeType !== null;
/**
 * Whether this page plays the session's audio. The page a controller streams a
 * second display on leaves it to the primary's page, open in the same browser;
 * a viewer hears the session whichever display its link names.
 */
const playsAudio = (): boolean => displayId === 'primary' || isSharedMode;
/**
 * Whether the server executes `cmd,` messages, mirroring its `command_enabled`
 * setting; true until a server_settings payload says otherwise, so a server
 * that never advertises the key leaves commands enabled.
 */
let serverCommandEnabled = true;

if (isSharedMode) {
  console.log(`Client is running in ${detectedSharedModeType} mode.`);
}
if (displayId !== 'primary') {
    console.log(`Client is running in Secondary Display mode (${displayId}).`);
}
window.onload = (): void => {
  'use strict';
};

const storageAppName = getStorageAppName();

/**
 * Storage key of the software-decode preference. A hardware H.264 decoder can
 * accept a config and then fail at decode(), which isConfigSupported cannot
 * predict, so the first hard decoder error retries the same encoder on
 * software before the fallback ladder reloads the page and degrades the
 * stream. The choice holds for its tab alone, in the tab's sessionStorage,
 * as the fallback encoder does: the tab's reloads start on software, while
 * any other tab or later visit re-probes hardware at the cost of one failed
 * decode, so an error whose cause has since cleared (a GPU process restart, a
 * stream the server has since fixed) never outlives the tab that met it.
 * Its value says when and why (`fallbackStamp`).
 */
const SOFTWARE_DECODE_KEY = `${storageAppName}_prefer_software_decode`;
/**
 * What a fallback held for its tab is stored as: when it was taken and why, for
 * the tab's later loads to log, the console of the page that took it being gone.
 * @param why
 * @returns
 */
const fallbackStamp = (why: string): string => `${new Date().toISOString()} ${why}`;
/**
 * A stored `fallbackStamp` as text; one stored before stamps were says only that.
 * @param stamp
 * @returns
 */
const readFallbackStamp = (stamp: string): string => {
  const match = /^(\S+) (.+)$/s.exec(stamp || '');
  return match ? `since ${match[1]}: ${match[2]}` : 'since an earlier load';
};
let preferSoftwareDecode = false;
try {
  preferSoftwareDecode = window.sessionStorage.getItem(SOFTWARE_DECODE_KEY) !== null;
} catch (e) {
  console.warn('Selkies: could not read the software-decode preference:', e);
}
/**
 * Whether the one software-decode retry of this session is spent. It is spent
 * whether or not the engine honored the hint, so an engine that ignores it
 * cannot loop the retry. Errors within `SOFTWARE_DECODE_SETTLE_MS` of the
 * switch describe the path just torn down and are absorbed instead of
 * reaching the ladder.
 */
let softwareDecodeAttempted = preferSoftwareDecode;
let softwareDecodeSwitchedAt = Number.NEGATIVE_INFINITY;
const SOFTWARE_DECODE_SETTLE_MS = 3000;
/** When decoding turned to software: the retry's switch, or the load of a tab that prefers it. */
let softwareDecodeSince = preferSoftwareDecode ? 0 : Number.NEGATIVE_INFINITY;
/** Whether the session converted at full range, as its own `stream_info` says. */
let sessionFullRange = false;
/**
 * Take the range a session converted at from its report and hand it to every
 * decoder: no engine reads it out of an H.264 bitstream, so one that is not
 * told renders a full range session wrong.
 * @param info A `stream_info` payload.
 */
const noteSessionRange = (info: StreamInfo | null): void => {
  const full = !!(info && info.full_range);
  if (full === sessionFullRange) return;
  sessionFullRange = full;
  if (videoWorker) {
    try { videoWorker.postMessage({ type: 'wireHints', fullRange: full }); } catch (e) { /* respawns fresh */ }
  }
};
/**
 * Stores or clears the software-decode preference of this tab.
 * @param enabled
 * @param [why] What made it prefer software.
 */
const rememberSoftwareDecode = (enabled: boolean, why: string = ''): void => {
  if (videoWorker) {
    try { videoWorker.postMessage({ type: 'wireHints', software: enabled }); } catch (e) { /* respawns fresh */ }
  }
  preferSoftwareDecode = enabled;
  if (enabled) reconcileDecodePacePath('software');
  try {
    if (enabled) window.sessionStorage.setItem(SOFTWARE_DECODE_KEY, fallbackStamp(why));
    else window.sessionStorage.removeItem(SOFTWARE_DECODE_KEY);
  } catch (e) {
    console.warn('Selkies: could not store the software-decode preference:', e);
  }
};
/**
 * Applies the acceleration preference to a VideoDecoder config; every decoder
 * (main, stripe, SPS-driven, worker) goes through here so they agree. Unset,
 * the UA default picks a hardware decoder when one works.
 * @param config
 * @returns
 */
const decoderConfigFor = (config: VideoDecoderConfig): VideoDecoderConfig =>
  preferSoftwareDecode ? { ...config, hardwareAcceleration: 'prefer-software' } : config;
/**
 * The config a page decoder takes: `config` where the engine supports it, and
 * where only its software preference is refused, the same without it. An
 * engine with no software decoder for the codec (Chromium without FFmpeg's
 * video decoders, as on 32-bit ARM Android) refuses the preference, not the
 * stream, so the preference is dropped rather than the codec. Null where the
 * engine refuses the stream; one that gives no answer within
 * `DECODER_PROBE_TIMEOUT_MS` refuses nothing, and the decoder is tried.
 * @param config A config from `decoderConfigFor`.
 * @returns
 */
async function supportedDecoderConfig(config: VideoDecoderConfig): Promise<VideoDecoderConfig | null> {
  const refused = (asked: VideoDecoderConfig): Promise<boolean> => Promise.race([
    VideoDecoder.isConfigSupported(asked).then((support: VideoDecoderSupport): boolean => !support.supported),
    new Promise<boolean>((resolve) => setTimeout((): void => resolve(false), DECODER_PROBE_TIMEOUT_MS)),
  ]);
  if (!(await refused(config))) return config;
  if (config.hardwareAcceleration !== 'prefer-software') return null;
  const plain = { ...config };
  delete plain.hardwareAcceleration;
  if (await refused(plain)) return null;
  if (preferSoftwareDecode) {
    console.warn(`[decode] This browser has no software decoder for ${config.codec}; leaving the choice of decoder to it.`);
    rememberSoftwareDecode(false);
  }
  return plain;
}

/**
 * Storage key of the decoder crash count the fallback ladder escalates on.
 * The count describes the current troubled stretch, not a lifetime total: a
 * session that decodes video for `HEALTHY_SESSION_MS` retires it, otherwise
 * unrelated faults months apart accumulate until the ladder pins jpeg. The
 * pin holds for its tab alone, and the count stands past it, so a new tab on
 * a decoder that still fails takes JPEG at its first crash.
 */
const CRASH_COUNT_KEY = `${storageAppName}_crash_count`;
const HEALTHY_SESSION_MS = 60000;
let crashCountRetired = false;
/** Clears the crash count once this session has proven healthy; runs on every metrics tick. */
const retireCrashCountWhenHealthy = (): void => {
  if (crashCountRetired || isSharedMode) return;
  if (!((window.fps ?? 0) > 0) || !isVideoEncoder(currentEncoderMode) || performance.now() < HEALTHY_SESSION_MS) return;
  crashCountRetired = true;
  try {
    window.localStorage.removeItem(CRASH_COUNT_KEY);
  } catch (e) {
    console.warn('Selkies: could not clear the decoder crash count:', e);
  }
};
/**
 * A hardware decoder can take its config and then neither output a frame nor raise an error,
 * so nothing signals the fallback ladder and the screen stays black (older iOS and Intel parts
 * do this when fed a stream the part cannot decode). When video chunks keep arriving yet no
 * frame has been presented on any path for `NO_OUTPUT_WATCHDOG_MS`, this trips the same
 * one-shot software-decode retry a decoder error would; its escalation carries on from there,
 * and a real decoder error still gets there first. A still screen sends no chunks, so it never
 * triggers, and the retry is spent once so an engine that ignores the software hint cannot loop.
 * A stream this engine has said it cannot decode produces no output by definition, and neither
 * a retry nor the reset the escalation ends in changes that, so the notice stands instead. A
 * decoder still waiting on the engine's answer to its configuration is not silent but unfed:
 * the page's first answer, which pays for the media stack's warm-up, gets the bound a probe
 * does (`DECODER_PROBE_TIMEOUT_MS`) before the wait counts. A hidden page presents nothing and
 * drops what it decodes, so its silence says nothing about its decoder: the watchdog stands
 * down while the page is hidden, or a background tab that is still sent video would be taken
 * through the retry and the ladder's reloads to JPEG.
 */
function checkVideoOutputWatchdog(): void {
  // A software retry that is also silent has to be able to trip this again, or the
  // one shot is spent on the retry and nothing escalates: `initiateFallback` reads
  // the second trip as the software path having failed too and steps the ladder.
  // The settle window keeps the decoders the switch just replaced from tripping it.
  const retrySettling = softwareDecodeAttempted &&
    performance.now() - softwareDecodeSwitchedAt < SOFTWARE_DECODE_SETTLE_MS;
  if (document.hidden || isSharedMode || window.isFallingBack || retrySettling || codecRefusalUnanswerable ||
      !isVideoPipelineActive || currentEncoderMode === 'jpeg' ||
      typeof VideoDecoder === 'undefined') {
    noOutputStalledSince = 0;
    return;
  }
  const now = performance.now();
  if (now - firstConfigAskedAt < DECODER_PROBE_TIMEOUT_MS
      && Object.values(vncStripeDecoders).some((info: StripeDecoder): boolean => info && info.decoder.state === 'unconfigured')) {
    noOutputStalledSince = 0;
    return;
  }
  // Chunks are still arriving, and the newest one is well ahead of the newest decoded frame:
  // the decoder is ingesting without producing. A still screen sends no fresh chunk, and a
  // healthy decoder's output keeps pace with the chunks, so neither trips this.
  const chunksArriving = now - lastVideoChunkAt < NO_OUTPUT_WATCHDOG_MS;
  const outputBehindChunks = lastVideoChunkAt - lastVideoOutputAt > NO_OUTPUT_WATCHDOG_MS;
  if (!chunksArriving || !outputBehindChunks) {
    noOutputStalledSince = 0;
    return;
  }
  if (noOutputStalledSince === 0) {
    noOutputStalledSince = now;
    return;
  }
  if (now - noOutputStalledSince >= NO_OUTPUT_WATCHDOG_MS) {
    noOutputStalledSince = 0;
    initiateFallback(new Error('decoder produced no output while chunks arrived'), 'no_output');
  }
}

let framerate = 60;
/** The server's framerate setting (`min`, `max`, `default`, `overridden`), once its settings arrived. */
let framerateSpan: FramerateSpan | null = null;
/** The measurement of this page's display (lib/display-refresh.ts); null on a shared viewer. */
let displayRefresh: DisplayRefreshWatch | null = null;
/** The frame rate the last SETTINGS asked for, null where it named none. */
let framerateAsked: number | null = null;
/**
 * The rate this page's decoder keeps up with (lib/decode-pace.ts), null where
 * it keeps up with any: the video worker's where it decodes, else `pagePace`,
 * the page's own full-frame decoder's. The server streams the display no
 * faster (`DECODE_PACE`) while this page's socket lasts, the display itself
 * keeping the rate the page chose, so the applications on it never slow to
 * the page's decoder; that rate stays what the page asks for. A settled pace
 * is kept in `localStorage` per origin, codec, resolution, 4:4:4, and 10-bit
 * so the next session starts there instead of repeating the initial backlog
 * and drop cycle.
 */
let decodePace: number | null = null;
/** Active stream whose decode pace `decodePace`, `pagePace`, and the worker track. */
let decodePaceStream: DecodePaceStream | null = null;
/** Sub-key of `decodePaceStream` in storage, null where decode pacing does not apply. */
let decodePaceKey: string | null = null;
/**
 * Decode path recorded with the active pace (or observed while pacing); if the
 * live decoder later reports the opposite path (hardware vs software), the
 * remembered pace is forgotten and lifted at once.
 */
let decodePaceObservedPath: DecodePacePath | null = null;
/** Last coded video dimensions reported by the active worker or page decoder. */
let decodedStreamWidth = 0;
let decodedStreamHeight = 0;
/** Stream dimensions asked for in the latest SETTINGS, resize, or server realization. */
let requestedStreamWidth = 0;
let requestedStreamHeight = 0;
/**
 * Whether wire dimensions differing from `requestedStreamWidth x requestedStreamHeight`
 * belong to a previous capture being taken over or resized away from, and must
 * not switch decode-pace tracking until the requested size arrives.
 */
let awaitingRequestedStreamSize = false;
const pagePace = new DecodePace();
/** What the page's own full-frame decoder does with each frame, as the video worker's does (lib/decode-gate.ts). */
const pageGate = new DecodeGate();
/** The pictures of the H.264 frames that reach the page, on the engine whose decoder fails past ones left out (the video worker's `decoderFailed`). */
const pagePictures = isSkiaWebKit(navigator.userAgent, navigator.platform) ? new PictureCount() : null;
/** Tells the server the pace, or that there is none. */
function sendDecodePace(): void {
  if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(`DECODE_PACE ${decodePace || 0}`);
}
/** Whether this page owns a display and may persist or assert a decode pace. */
function canPersistDecodePace(): boolean {
  return !isSharedMode && clientRole !== 'viewer';
}
/** The stream frame rate this page asked the server for, or 0 where unset. */
function effectiveDecodePaceLimit(): number {
  const rate = framerateAsked !== null ? framerateAsked : framerate;
  return typeof rate === 'number' && Number.isFinite(rate) && rate > 0 ? rate : 0;
}
/** Whether the active WebCodecs decoder is known to run in hardware or software. */
function currentDecodePath(): DecodePacePath {
  if (!isVideoEncoder(currentEncoderMode)) return 'unknown';
  const decode = videoDivertOn ? workerDecode : pageDecode;
  // Wait for either a forced/refused hardware path or a decoded frame before
  // trusting MediaCapabilities, which can report powerEfficient on streams the
  // engine actually decodes in software (I420).
  if (!preferSoftwareDecode && decode.hardware !== false && decode.format === undefined) return 'unknown';
  return webcodecsDecoder({
    forcedSoftware: preferSoftwareDecode,
    hardwareSupported: decode.hardware,
    format: decode.format,
    capable: decodeCapable.efficient,
  }).decoder;
}
/** Builds the current stream key tuple for decode-pace persistence. */
function currentDecodePaceStream(override?: Partial<DecodePaceStream>): DecodePaceStream {
  let width = override?.width !== undefined ? override.width : decodedStreamWidth;
  let height = override?.height !== undefined ? override.height : decodedStreamHeight;
  if (!(width > 0 && height > 0)) {
    if (window.manual_resolution && manual_width != null && manual_height != null) {
      width = alignResolution(manual_width);
      height = alignResolution(manual_height);
    } else if (requestedStreamWidth > 0 && requestedStreamHeight > 0) {
      width = requestedStreamWidth;
      height = requestedStreamHeight;
    } else {
      width = 0;
      height = 0;
    }
  }
  return {
    encoder: override?.encoder !== undefined ? override.encoder : currentEncoderMode,
    width,
    height,
    fullcolor: override?.fullcolor !== undefined ? override.fullcolor : video_fullcolor,
    tenBit: override?.tenBit !== undefined ? override.tenBit : video_10bit,
  };
}
/** Resets or seeds both the page's and the video worker's `DecodePace` state. */
function resetDecodersPace(seedFps: number | null): void {
  if (seedFps !== null) {
    pagePace.seed(seedFps);
    if (videoWorker) videoWorker.postMessage({ type: 'decodePaceSeed', fps: seedFps });
  } else {
    pagePace.reset();
    if (videoWorker) videoWorker.postMessage({ type: 'decodePaceReset' });
  }
}
/** Clears cached per-stream decoder facts ahead of a codec, chroma, or bit-depth switch. */
function clearObservedDecodeFacts(): void {
  workerDecode.format = undefined;
  workerDecode.hardware = null;
  pageDecode.format = undefined;
  pageDecode.hardware = null;
  pageDecode.probed = '';
}
/**
 * Records the stream size the page asked for or the server realized, holding
 * off wire-dimension pace switches from a capture being taken over or resized
 * away from until a frame arrives at that size.
 * @param w Expected width in physical pixels.
 * @param h Expected height in physical pixels.
 * @param [sync] Whether to update decode-pace tracking immediately.
 */
function expectStreamSize(w: number, h: number, sync: boolean = true): void {
  if (!(w > 0 && h > 0)) return;
  requestedStreamWidth = w;
  requestedStreamHeight = h;
  awaitingRequestedStreamSize = decodedStreamWidth !== w || decodedStreamHeight !== h;
  if (awaitingRequestedStreamSize) {
    decodedStreamWidth = 0;
    decodedStreamHeight = 0;
  }
  if (sync) syncDecodePaceForStream(currentDecodePaceStream({ width: w, height: h }));
}
/**
 * Records the coded size arriving on the wire and switches decode-pace
 * tracking when it changes, ignoring stale frames from a capture being taken
 * over or resized away from until the requested size arrives.
 * @param w Coded width in physical pixels.
 * @param h Coded height in physical pixels.
 */
function observeDecodedStreamSize(w: number, h: number): void {
  if (!(w > 0 && h > 0)) return;
  if (awaitingRequestedStreamSize && requestedStreamWidth > 0 && requestedStreamHeight > 0) {
    if (w !== requestedStreamWidth || h !== requestedStreamHeight) return;
    awaitingRequestedStreamSize = false;
  }
  if (decodedStreamWidth === w && decodedStreamHeight === h) return;
  decodedStreamWidth = w;
  decodedStreamHeight = h;
  syncDecodePaceForStream(currentDecodePaceStream({ width: w, height: h }));
}
/** Applies a stream-switch pace transition to both decoders and, if requested, the server. */
function applyDecodePaceTransition(target: number | null, message: string | null, sendNow: boolean): void {
  resetDecodersPace(target);
  const changed = decodePace !== target;
  decodePace = target;
  if (changed && message) console.info(message);
  if (sendNow && changed) sendDecodePace();
}
/**
 * Switches the active decode-pace tracking to `stream` without erasing the
 * previous stream's stored pace. If the new stream has an unexpired remembered
 * pace below the requested frame rate, seeds both decoders from it and sends
 * `DECODE_PACE`; otherwise lifts any carry-over pace from the old stream.
 * @param stream Stream parameters now active.
 * @param [sendNow] Whether to transmit `DECODE_PACE` immediately when the pace changes.
 */
function syncDecodePaceForStream(stream: DecodePaceStream, sendNow: boolean = true): void {
  if (!canPersistDecodePace()) return;
  const nextKey = decodePaceStreamKey(stream);
  decodePaceStream = nextKey ? stream : null;
  if (nextKey === decodePaceKey) {
    const limit = effectiveDecodePaceLimit();
    if (decodePace !== null && limit > 0 && decodePace >= limit) {
      applyDecodePaceTransition(null, null, sendNow);
    }
    return;
  }
  decodePaceKey = nextKey;
  decodePaceObservedPath = null;
  if (!nextKey) {
    applyDecodePaceTransition(null, null, sendNow);
    return;
  }
  const initialPath: DecodePacePath = preferSoftwareDecode ? 'software' : 'unknown';
  const recalled = recalledDecodePace(stream, initialPath);
  const limit = effectiveDecodePaceLimit();
  if (recalled !== null && (limit <= 0 || recalled.fps < limit)) {
    decodePaceObservedPath = initialPath !== 'unknown' ? initialPath : recalled.path;
    if (initialPath !== 'unknown' && recalled.path === 'unknown') updateDecodePacePath(stream, initialPath);
    applyDecodePaceTransition(recalled.fps, `[decode] starting from remembered pace ${recalled.fps} fps for ${nextKey}.`, sendNow);
  } else {
    applyDecodePaceTransition(null, '[decode] the stream changed; the frame rate is the chosen one again.', sendNow);
  }
}
/**
 * Checks a newly resolved hardware/software decode verdict against the path
 * recorded for the active pace. When the path changes (for example software to
 * hardware after a driver or browser change), the remembered pace is forgotten
 * and lifted at once so the stream is not held back.
 * @param livePath Resolved decode path for the active stream.
 */
function reconcileDecodePacePath(livePath: DecodePacePath): void {
  if (!canPersistDecodePace() || livePath === 'unknown' || !decodePaceStream) return;
  if (decodePaceObservedPath !== null && decodePaceObservedPath !== 'unknown' && decodePaceObservedPath !== livePath) {
    const was = decodePaceObservedPath;
    forgetDecodePace(decodePaceStream);
    decodePaceObservedPath = livePath;
    resetDecodersPace(null);
    if (decodePace !== null) {
      decodePace = null;
      console.info(`[decode] decoder path changed (${was} to ${livePath}); forgetting remembered pace.`);
      sendDecodePace();
    }
    return;
  }
  if (decodePaceObservedPath === null || decodePaceObservedPath === 'unknown') {
    decodePaceObservedPath = livePath;
    updateDecodePacePath(decodePaceStream, livePath);
  }
}
/** Takes a pace a decoder asked for; null lifts it. */
function followDecodePace(fps: number | null): void {
  decodePace = fps;
  console.info(fps === null ? '[decode] the decoder keeps up; the frame rate is the chosen one again.'
    : `[decode] the decoder keeps up with ${fps} fps; asking for that.`);
  sendDecodePace();
  if (!canPersistDecodePace() || !decodePaceStream) return;
  const limit = effectiveDecodePaceLimit();
  if (fps === null || (limit > 0 && fps >= limit)) {
    forgetDecodePace(decodePaceStream);
  } else {
    const livePath = currentDecodePath();
    if (livePath !== 'unknown') decodePaceObservedPath = livePath;
    rememberDecodePace(decodePaceStream, fps, livePath);
  }
}
/** Whether the page's own decoder, not the video worker's, had the stream at the last second closed. */
let pagePaced = true;
setInterval((): void => {
  const pageDecodes = !decodeInWorker || workerDecodeFailed;
  if (pageDecodes !== pagePaced) {
    // The decoder taking over starts from the pace asked for, or nothing would lift it.
    pagePaced = pageDecodes;
    resetDecodersPace(decodePace);
  }
  if (!pageDecodes || !isVideoEncoder(currentEncoderMode)) return;
  const fps = pagePace.second();
  if (fps !== undefined) followDecodePace(fps);
}, 1000);
let video_crf = 25;
let video_fullcolor = false;
let video_10bit = false;
let video_streaming_mode = false;
let jpeg_quality = 60;
let paint_over_jpeg_quality = 90;
let use_cpu = false;
let cpu_encode_threading = true;
let video_paintover_crf = 18;
let video_paintover_burst_frames = 5;
let use_paint_over_quality = true;
let audio_bitrate = 320000;
let videoBitrate = 8000;
let force_aligned_resolution = false;
let status = 'connecting';
let loadingText = '';
const gamepad = {
  gamepadState: 'disconnected',
  gamepadName: 'none',
};
/**
 * What the video worker's decoder turns out, told whenever it changes: the
 * pixel format of its frames and whether the engine has a hardware decoder
 * for its configuration.
 */
const workerDecode: { format: VideoPixelFormat | null | undefined; hardware: boolean | null } = { format: undefined, hardware: null };
/**
 * The same for the page's own full-frame decoder, which serves the stream
 * where the worker does not decode, with its decode figures, gathered only
 * while the stats are open.
 */
const pageDecode: { starts: Map<number, number>; arrivals: Map<number, number>; decodeMs: number; frames: number; format: VideoPixelFormat | null | undefined; hardware: boolean | null; probed: string; config: VideoDecoderConfig | null } = { starts: new Map(), arrivals: new Map(), decodeMs: 0, frames: 0, format: undefined, hardware: null, probed: '', config: null };
/** `MediaCapabilities` on the stream's codec and size, asked once per configuration. */
const decodeCapable = new DecodeCapability();
/** The key frames and lost frames this page asked the server for, and where they stood when the stats opened. */
const requests = { keyframes: 0, lost: 0, keyframesAtOpen: 0, lostAtOpen: 0 };

/**
 * What reaches the screen from the page's own sinks while the stats are open
 * (lib/present-meter.ts): the `<video>` a track generator feeds, which
 * `videoWatch` follows, and the page canvas, whose draws land at the page's
 * next animation frame. `pageDecode.arrivals` holds, by chunk timestamp, when
 * each chunk the page decodes arrived; `notShown` counts from the opening what
 * the page's and the video worker's sinks never showed.
 */
const pageShown = createPresentMeter((land: () => void): number => requestAnimationFrame(land));
let videoWatch: VideoWatch | null = null;
let shownSampledAt = 0, notShown = 0;

/**
 * When a chunk the page decoded arrived, by the timestamp its frame carries,
 * forgotten once read.
 * @param timestamp
 * @returns Epoch ms, NaN where unknown.
 */
function takeArrival(timestamp: number): number {
  const at = pageDecode.arrivals.get(timestamp);
  pageDecode.arrivals.delete(timestamp);
  return at! > 0 ? at! : Number.NaN;
}

/**
 * The receive-to-present delay of the frame the page's `<video>` reports,
 * found by the media time a track generator keeps from the frame's timestamp.
 * @param frame
 * @returns ms, NaN where the frame's arrival is unknown.
 */
const videoDelay = (frame: VideoFrameCallbackMetadata): number =>
  performance.timeOrigin + frame.presentationTime - takeArrival(Math.round(frame.mediaTime * 1e6));

/** Times one frame out of the page's decoder. */
function notePageDecoded(frame: VideoFrame): void {
  const started = pageDecode.starts.get(frame.timestamp);
  if (started === undefined) return;
  pageDecode.starts.delete(frame.timestamp);
  pageDecode.decodeMs += performance.now() - started;
  pageDecode.frames++;
}

/** Asks, once per configuration, whether the engine has a hardware decoder for the page's stream. */
function probePageHardware(config: VideoDecoderConfig): void {
  const probed = `${config.codec}:${config.codedWidth}x${config.codedHeight}`;
  if (probed === pageDecode.probed) return;
  pageDecode.probed = probed;
  VideoDecoder.isConfigSupported({ ...config, hardwareAcceleration: 'prefer-hardware' })
    .then((r: VideoDecoderSupport): void => {
      if (pageDecode.probed !== probed) return;
      pageDecode.hardware = !!r.supported;
      describeClient();
    })
    .catch((): void => {});
}
let streamStatsTimer: number | null = null;
const streamStats = new StreamStats({
  transport: 'websockets',
  send: (message: string): void => {
    if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(message);
    else throw new Error('not connected');
  },
  isViewer: (): boolean => isSharedMode || clientRole === 'viewer',
  onOpenChange: (open: boolean): void => {
    pageDecode.starts.clear();
    pageDecode.arrivals.clear();
    pageDecode.decodeMs = 0;
    pageDecode.frames = 0;
    requests.keyframesAtOpen = requests.keyframes;
    requests.lostAtOpen = requests.lost;
    if (videoWorker) {
      try { videoWorker.postMessage({ type: 'statsOpen', open }); } catch (e) { /* respawns fresh */ }
    }
    if (websocket && typeof websocket.setStats === 'function') websocket.setStats(open);
    pageShown.reset();
    notShown = 0;
    if (videoWatch) videoWatch.stop();
    videoWatch = null;
    clearTimeout(streamStatsTimer);
    streamStatsTimer = null;
    if (!open) return;
    shownSampledAt = performance.now();
    if (videoElement) videoWatch = watchVideo(videoElement, pageShown, videoDelay);
    describeClient();
    const sampleIn = (delay: number): void => {
      streamStatsTimer = setTimeout((): void => {
        sampleStreamStats();
        sampleIn(1000);
      }, delay);
    };
    sampleIn(FIRST_SAMPLE_MS);
  },
});

/**
 * This page's half of the stream (`window.stream_client`), from whichever
 * decoder serves it: the video worker's where the wire is diverted to the
 * worker, else the page's. It moves only with the stream, so the metrics tick
 * keeps it current whether or not anybody looks, and an opening draws it at once.
 * A JPEG stream is decoded by no `VideoDecoder`, so neither a video decoder's
 * word nor the software preference a decoder fallback left says anything of it.
 */
function describeClient(): void {
  const decode = videoDivertOn ? workerDecode : pageDecode;
  const jpeg = currentEncoderMode === 'jpeg';
  const codec = codecOfEncoder(currentEncoderMode);
  const probe = (video_fullcolor && PROBE_FULLCOLOR_STRINGS[codec]) || PROBE_CODEC_STRINGS[codec];
  if (probe && canvas && canvas.width > 0) {
    decodeCapable.ask({ type: 'file', video: { contentType: `video/${codec === 'vp8' ? 'webm' : 'mp4'}; codecs="${probe}"`,
      width: canvas.width, height: canvas.height, bitrate: videoBitrate * 1000, framerate: framerate || 60 } },
    `${probe}:${canvas.width}x${canvas.height}`, describeClient);
  }
  const verdict = webcodecsDecoder({
    forcedSoftware: preferSoftwareDecode && !jpeg,
    hardwareSupported: jpeg ? null : decode.hardware,
    format: jpeg ? undefined : decode.format,
    capable: jpeg ? null : decodeCapable.efficient,
  });
  const decodePathConfirmed = !jpeg && (preferSoftwareDecode || decode.hardware === false || decode.format !== undefined);
  if (decodePathConfirmed) reconcileDecodePacePath(verdict.decoder);
  streamStats.setClient(Object.assign({
    transport: webTransportOn ? 'webtransport' as const : 'websockets' as const,
    codec: codecOfEncoder(currentEncoderMode) || currentEncoderMode,
    resolution: canvas && canvas.width > 0 ? `${canvas.width}x${canvas.height}` : '',
    sink: currentSink.split(/ \u2014 |; /)[0].replace(/\.$/, ''),
    decode_path: jpeg ? jpegDecodePath() : '',
  }, verdict));
}

/**
 * One sample of this page's own figures, for lib/stream-stats.ts. Where the
 * video worker decodes, it is asked for its figures and the sample is taken
 * when they arrive, so both sides cover the same interval.
 */
function sampleStreamStats(): void {
  if (videoWorker && videoWorkerReady) {
    try {
      videoWorker.postMessage({ type: 'decodeStats' });
      return;
    } catch (e) { /* respawns fresh */ }
  }
  takeStreamSample(null);
}

/**
 * The sample's `fps` is the frames the screen was handed a second, where a
 * sink says so: every canvas does, and a `<video>` once it has reported a
 * frame through requestVideoFrameCallback; until then the rate `window.fps`
 * measures stands in.
 * @param worker The video
 *     worker's figures since the last sample, or null where there is no worker.
 */
function takeStreamSample(worker: {bytes: number, decodeMs: number, frames: number, shown: import('./lib/present-meter.ts').PresentFigures} | null): void {
  const decode: { decodeMs: number; frames: number; bytes?: number } = worker && (worker.frames > 0 || worker.bytes > 0) ? worker : { ...pageDecode };
  pageDecode.decodeMs = 0;
  pageDecode.frames = 0;
  if (pageDecode.starts.size > 64) pageDecode.starts.clear();
  if (pageDecode.arrivals.size > 256) pageDecode.arrivals.clear();
  if (decode.bytes) streamStats.noteBytes(decode.bytes);
  describeClient();
  const now = performance.now();
  const seconds = (now - shownSampledAt) / 1000;
  shownSampledAt = now;
  const shown = [pageShown.take(), worker && worker.shown].filter(Boolean);
  const sum = (key: keyof PresentFigures): number => shown.reduce((total: number, figures: PresentFigures | null): number => total + figures![key], 0);
  const video = videoWatch ? videoWatch.read() : { shown: 0, dropped: 0 };
  notShown += sum('superseded') + sum('refused') + video.dropped;
  const unobserved = !!videoWatch && !videoWatch.reported() && (mstgActive || videoWorkerMode === 'vtg');
  const figures: StreamSample = {
    fps: unobserved || !(seconds > 0) ? window.fps : Math.round((sum('presented') + video.shown) / seconds * 10) / 10,
    lost_frames: requests.lost - requests.lostAtOpen,
    frames_not_shown: notShown,
    keyframe_requests: requests.keyframes - requests.keyframesAtOpen,
  };
  if (sum('delays') > 0) figures.present_ms = Math.round(sum('delaySum') / sum('delays') * 100) / 100;
  if (isAudioPipelineActive) figures.audio_buffer_ms = Math.round(window.currentAudioBufferDuration || 0);
  if (isMicrophoneActive) figures.mic = `Opus, ${Math.round(MIC_BITRATE / 1000)} kbps`;
  if (isWebcamActive && webcamCapture) {
    figures.webcam = `${String(webcamCapture.codec || '').toUpperCase()} ${webcamCapture.width}x${webcamCapture.height} at ${webcamCapture.fps} fps`;
  }
  if (decode.frames > 0) figures.decode_ms = Math.round((decode.decodeMs / decode.frames) * 100) / 100;
  streamStats.clientSample(figures);
}
let debug = false;
let streamStarted = false;
/**
 * Nudges the encoder with a few keyframe requests after the handshake until
 * the first frame lands; a freshly connected page has no keyframe loop of its own.
 */
let firstFrameRecoveryTimer: number | null = null;
let inputInitialized = false;
let scaleLocallyManual: boolean;
window.fps = 0;
window.videoChunksReceived = 0;
window.videoDivertOn = false;
/** Stripe row layout the video worker is decoding while the divert holds. */
window.videoStripeRows = {};
let frameCount = 0;
let uniqueWireFrameIdsThisPeriod = new Set();
let lastWireFpsUpdateTime = performance.now();
let lastFpsUpdateTime = performance.now();
let statusDisplayElement: HTMLDivElement;
let playButtonElement: HTMLButtonElement;
let overlayInput: HTMLInputElement;
let rateControlMode = 'cbr';

/**
 * The localStorage key a setting is stored under: the app prefix, a
 * `_display2` suffix for keys in `PER_DISPLAY_SETTINGS` on the secondary
 * display, and the screen for keys kept per screen (lib/screen-scaling.ts).
 * The get/set helpers below all read and write through it.
 * @param key The setting's storage name.
 * @returns The key.
 */
const prefixedStorageKey = (key: string): string => {
  const prefixedKey = `${storageAppName}_${key}`;
  return screenScopedKey(key, (displayId !== 'primary' && PER_DISPLAY_SETTINGS.includes(key))
    ? `${prefixedKey}_${displayId}` : prefixedKey);
};
/**
 * Reads an integer setting from localStorage (`prefixedStorageKey`).
 * @param key
 * @param default_value Returned when the key is unset.
 * @returns
 */
const getIntParam = <D extends number | null>(key: string, default_value: D): number | D => {
  const value = window.localStorage.getItem(prefixedStorageKey(key));
  return (value === null || value === undefined) ? default_value : Number.parseInt(value);
};
/** Float variant of getIntParam, for range settings with fractional bounds. */
const getFloatParam = <D>(key: string, default_value: D): number | D => {
  const value = window.localStorage.getItem(prefixedStorageKey(key));
  const parsed = Number.parseFloat(value ?? '');
  return (value === null || value === undefined || Number.isNaN(parsed)) ? default_value : parsed;
};
/** Stores a setting's value as a string; `null` removes the key. */
const setParam = (key: string, value: number | boolean | string | null | undefined): void => {
  const finalKey = prefixedStorageKey(key);
  if (value === null || value === undefined) {
    window.localStorage.removeItem(finalKey);
  } else {
    storeItem(finalKey, value.toString());
  }
};
/** Stores an integer setting; `null` removes the key. */
const setIntParam = (key: string, value: number | string | null | undefined): void => setParam(key, value);
/** Reads a boolean setting stored as `'true'`/`'false'`. */
const getBoolParam = <D>(key: string, default_value: D): boolean | D => {
  const v = window.localStorage.getItem(prefixedStorageKey(key));
  if (v === null) {
    return default_value;
  }
  return v.toString().toLowerCase() === 'true';
};
/** Stores a boolean setting; `null` removes the key. */
const setBoolParam = (key: string, value: boolean | string | null | undefined): void => setParam(key, value);
/** Reads a string setting. */
const getStringParam = <D>(key: string, default_value: D): string | D => {
  const value = window.localStorage.getItem(prefixedStorageKey(key));
  return (value === null || value === undefined) ? default_value : value;
};
/** Stores a string setting; `null` removes the key. */
const setStringParam = (key: string, value: string | number | null | undefined): void => setParam(key, value);
/**
 * An encoder a fallback chose (the pre-flight's JPEG, a refusal-ladder rung, a
 * crash-ladder step) is stored where a pick is, since the payloads and both
 * dashboards' menus read that key, but the pick it replaced is kept under the
 * `encoderPick` key of `holds` (empty for none) and the tab that took it is
 * marked in its own sessionStorage. The fallback holds for that tab, whose
 * reloads keep it, the crash ladder's among them; any other tab or later visit
 * puts the pick back and decides afresh, so a fallback taken for a fault that
 * has since cleared never outlives the tab that took it. It is sent beside
 * `encoderFallback`, so the server keeps it to this display and seeds no later
 * page or session with it. The tab's mark says when and why (`fallbackStamp`).
 * The keys are those of the display the page is on now.
 */
const holds = (): HoldKeys => holdKeys(prefixedStorageKey, storageAppName);
/** Whether the stored encoder is a fallback rather than the user's pick. */
function encoderIsFallback(): boolean {
  try { return window.localStorage.getItem(holds().encoderPick) !== null; } catch (e) { return false; }
}
/**
 * Stores `encoder` as this tab's fallback, keeping the pick it replaces.
 * @param encoder
 * @param why What made the page fall back.
 */
function storeFallbackEncoder(encoder: string, why: string): void {
  try {
    holdSetting(prefixedStorageKey, 'encoder', encoder);
    keepForReload('sessionStorage', holds().fallbackTab, fallbackStamp(why));
  } catch (e) { /* storage unavailable */ }
}
/** Stores `pick` as the user's own encoder, ending any fallback. */
function storeEncoderPick(pick: string): void {
  try {
    window.localStorage.removeItem(holds().encoderPick);
    window.sessionStorage.removeItem(holds().fallbackTab);
    endInTab('localStorage', prefixedStorageKey('encoder'));
  } catch (e) { /* storage unavailable */ }
  setStringParam('encoder', pick);
}
/**
 * Stores the crash ladder's safe values (`CRASH_SAFE_SETTINGS`) for this tab,
 * keeping the picks they replace, the way the encoder fallback is held.
 * @param why The crash.
 */
function holdCrashSafeSettings(why: string): void {
  try {
    for (const [name, value] of Object.entries(CRASH_SAFE_SETTINGS)) holdSetting(prefixedStorageKey, name, value);
    keepForReload('sessionStorage', holds().fallbackTab, fallbackStamp(why));
  } catch (e) { /* storage unavailable */ }
}
// A tab that holds nothing gets its picks back (lib/held-settings.ts).
restoreHeldPicks(prefixedStorageKey, storageAppName);
// A load that inherits its tab's fallback says what it holds and why.
try {
  const mark = window.sessionStorage.getItem(holds().fallbackTab);
  const pick = window.localStorage.getItem(holds().encoderPick);
  const held = [
    pick !== null ? `the ${getStringParam('encoder', '')} encoder (in place of ${pick || "the server's"})` : '',
    /decoder crash/.test(mark || '') ? "on a decoder crash's safe settings" : '',
  ].filter(Boolean).join(' ');
  if (mark !== null && held) {
    console.warn(`[fallback] This tab streams ${held} ${readFallbackStamp(mark)}. A new tab or visit puts the picks back.`);
  }
  const shared = window.sessionStorage.getItem(holds().displayTab);
  if (shared !== null) {
    console.warn(`[display] This tab streams with what its display does ${readFallbackStamp(shared)}. A new tab or visit puts the picks back.`);
  }
  const software = window.sessionStorage.getItem(SOFTWARE_DECODE_KEY);
  if (software !== null) console.warn(`[fallback] This tab decodes video in software ${readFallbackStamp(software)}.`);
  const crashes = Number(window.localStorage.getItem(CRASH_COUNT_KEY)) || 0;
  if (crashes > 0) {
    console.warn(`[fallback] Decoder crashes in this browser since its last healthy session: ${crashes}; from the third on, a crash takes the jpeg encoder.`);
  }
} catch (e) { /* storage unavailable */ }
/**
 * Reconciles the stored settings with the server's `server_settings` payload
 * and mirrors the result onto `window[key]` for the runtime.
 *
 * Only genuine user overrides are persisted: a server value with no stored
 * override is applied to the runtime but never written to localStorage, so a
 * later server-side change can still be re-pushed. A stored value outside the
 * server's range or allowed list is dropped back to the server default, and a
 * locked setting always wins at runtime without touching the user's key.
 * The stored key can differ from the server's name (storageKeyForServerKey:
 * HiDPI stores as `useCssScaling`), and range settings are read as floats so
 * a fractional pick survives. An operator-overridden boolean with no stored
 * pick is reported as a change so the runtime consumers apply it; a plain
 * value (`audio_channels`) configures pipelines rather than preferences and
 * is mirrored only.
 * @param serverSettings Per-key descriptors carrying
 *     `value`, `default`, `min`, `max`, `allowed`, `locked`, and `overridden`.
 * @returns Settings whose effective value changed and must
 *     be applied by the caller.
 */
/**
 * The `use_css_scaling` the deployment implies, off the shared ladder: a locked
 * or operator value, else the client's explicit pick, else CSS scaling whenever
 * a resolution is configured. Resolved here rather than left to a settings
 * panel, which a dashboard may mount only when it is opened -- until then the
 * session would stream pixel-perfect against a configuration that says
 * otherwise, on every load.
 * @param serverSettings The `server_settings` payload.
 * @returns
 */
function resolvedCssScaling(serverSettings: Record<string, ServerSettingEntry>): boolean {
  const key = prefixedStorageKey('useCssScaling');
  const explicit = window.localStorage.getItem(`${key}_explicit_choice`) === 'true';
  const hidpi = resolveSpec(HIDPI_SPEC, serverSettings,
    { manualActive: !!window.manual_resolution || manual_width! > 0 },
    (): string | null => (explicit ? window.localStorage.getItem(key) : null));
  return HIDPI_SPEC.toServer(hidpi) === true;
}

/** The input handler's on/off settings: raw pointer motion is seeded from its stored pick at init. */
const inputToggles = createInputToggles({
  handler: () => window.webrtcInput,
  readStored: (key: string): string | null => getStringParam(key, null),
  store: (key: string, value: boolean | string): void => { if (typeof value === 'boolean') setBoolParam(key, value); else setStringParam(key, value); },
});

/** The client's media keys, held for the session's player (lib/media-keys.ts). */
const mediaKeys = createMediaKeys({
  send: (message: string): void => { if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(message); },
  readStored: (key: string): string | null => getStringParam(key, null),
  store: setBoolParam,
  turned: (): void => { mediaPlayer.ask(); },
  // Chromium keeps the page a media player while a context that played beside the anchor plays on.
  released: (): void => {
    const context = audioContext;
    if (context?.state === 'running') void context.suspend().then(() => context.resume()).catch(() => { /* closed meanwhile */ });
  },
});

/** The session's media player, for the dashboards and the media keys (lib/media-player.ts). */
const mediaPlayer = createMediaPlayer({
  send: (message: string): void => { if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(message); },
  readStored: (key: string): string | null => getStringParam(key, null),
  store: setBoolParam,
  changed: mediaKeys.follow,
  keysOn: mediaKeys.on,
});

/** The agents at work on the desktop, for the dashboards (lib/agents.ts). */
const agents = createAgents((message: string): void => { if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(message); });

/** The client's MIDI devices, handed to the session (lib/midi.ts). */
const midi = createMidi({
  plays: (): boolean => displayId === 'primary' && !isSharedMode && clientRole !== 'viewer' && !sessionOver,
  send: (message: string): void => { if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(message); },
  readStored: (key: string): string | null => getStringParam(key, null),
  store: setBoolParam,
  changed: (): void => { window.postMessage({ type: 'pipelineStatusUpdate', midi: midi.held() }, window.location.origin); },
});

function sanitizeAndStoreSettings(serverSettings: Record<string, ServerSettingEntry>): Record<string, unknown> {
  console.log("Sanitizing and storing settings based on server payload.");
  const changes: Record<string, unknown> = {};

  for (const key in serverSettings) {
    if (!Object.prototype.hasOwnProperty.call(serverSettings, key)) continue;
    const setting = serverSettings[key];
    const storeKey = storageKeyForServerKey(key);
    const finalKey = prefixedStorageKey(storeKey);
    const wasUnset = window.localStorage.getItem(finalKey) === null;

    if (setting.min !== undefined && setting.max !== undefined) {
      const clientValue = getFloatParam(storeKey, Number(setting.default));
      if (wasUnset) {
        window[key] = clientValue;
      } else if (clientValue < setting.min || clientValue > setting.max) {
        console.log(`Sanitizing '${key}': stored value ${clientValue} out of range [${setting.min}-${setting.max}]. Reverting to server default ${setting.default}.`);
        window.localStorage.removeItem(finalKey);
        window[key] = setting.default;
        changes[key] = setting.default;
      } else {
        window[key] = clientValue;
      }
    }
    else if (setting.allowed !== undefined) {
      const isNumericEnum = !Number.isNaN(Number.parseFloat(setting.allowed[0]));
      const clientValueStr = isNumericEnum
        ? Number.parseFloat(getStringParam(storeKey, String(setting.value))).toString()
        : getStringParam(storeKey, setting.value);
      const applyRuntime = (val: unknown): void => { window[key] = isNumericEnum ? Number.parseFloat(String(val)) : val; };
      if (wasUnset) {
        applyRuntime(setting.value);
      } else if (!(typeof clientValueStr === 'string' && setting.allowed.includes(clientValueStr))) {
        console.log(`Sanitizing '${key}': stored "${clientValueStr}" not in allowed [${setting.allowed.join(', ')}]. Reverting to server default "${setting.value}".`);
        window.localStorage.removeItem(finalKey);
        applyRuntime(setting.value);
        changes[key] = setting.value;
      } else {
        applyRuntime(clientValueStr);
        setStringParam(storeKey, clientValueStr);
      }
    }
    else if (typeof setting.value === 'boolean') {
      const serverValue = setting.value;
      if (setting.locked) {
        const clientValue = getBoolParam(storeKey, !serverValue);
        if (clientValue !== serverValue) {
          console.log(`Sanitizing '${key}': setting is locked by server. Client value ${clientValue} is being overwritten with ${serverValue}.`);
          changes[key] = serverValue;
        }
        window[key] = serverValue;
      } else if (wasUnset) {
        window[key] = serverValue;
        if (setting.overridden) {
          changes[key] = serverValue;
        }
      } else {
        const clientValue = getBoolParam(storeKey, serverValue);
        window[key] = clientValue;
        setBoolParam(storeKey, clientValue);
      }
    }
    else if (setting.value !== undefined) {
      window[key] = setting.value;
    }
  }
  return changes;
}
framerate = getFloatParam('framerate', framerate);
video_crf = getIntParam('video_crf', video_crf);
video_fullcolor = getBoolParam('video_fullcolor', video_fullcolor);
video_10bit = getBoolParam('video_10bit', video_10bit);
video_streaming_mode = getBoolParam('video_streaming_mode', video_streaming_mode);
jpeg_quality = getIntParam('jpeg_quality', jpeg_quality);
paint_over_jpeg_quality = getIntParam('paint_over_jpeg_quality', paint_over_jpeg_quality);
use_cpu = getBoolParam('use_cpu', use_cpu);
cpu_encode_threading = getBoolParam('cpu_encode_threading', cpu_encode_threading);
video_paintover_crf = getIntParam('video_paintover_crf', video_paintover_crf);
video_paintover_burst_frames = getIntParam('video_paintover_burst_frames', video_paintover_burst_frames);
use_paint_over_quality = getBoolParam('use_paint_over_quality', use_paint_over_quality);
audio_bitrate = getIntParam('audio_bitrate', audio_bitrate);
window['audio_low_latency_hint'] = getBoolParam('audio_low_latency_hint', false);
debug = getBoolParam('debug', debug);
currentEncoderMode = getStringParam('encoder', 'h264enc');
webcamEncoderPreference = getStringParam('webcam_encoder', 'auto');
scaleLocallyManual = getBoolParam('scaleLocallyManual', true);
window.manual_resolution = getBoolParam('manual_resolution', false);
isGamepadEnabled = getBoolParam('isGamepadEnabled', true);
useCssScaling = getBoolParam('useCssScaling', false);
trackpadMode = getBoolParam('trackpadMode', false);
rateControlMode = getStringParam('rate_control_mode', rateControlMode);
videoBitrate = getIntParam('video_bitrate', videoBitrate);
antiAliasingEnabled = getBoolParam('antiAliasingEnabled', true);
use_browser_cursors = getBoolParam('use_browser_cursors', true);
inputToggles.seed('raw_pointer_motion', getBoolParam('raw_pointer_motion', Input.rawPointerMotion));
trackpadSpeed = getFloatParam('trackpad_speed', 1);
gamepadRumble = getBoolParam('gamepad_rumble', true);
touchScroll = getBoolParam(TOUCH_SCROLL_KEY, false);
resizeMinShortSide = getIntParam('resize_min_short_side', 0);
enable_binary_clipboard = getBoolParam('enable_binary_clipboard', enable_binary_clipboard);
clipboard_in_enabled = getBoolParam('clipboard_in_enabled', true);
clipboard_seamless = getBoolParam('clipboard_seamless', true);
keyboardShortcuts = getBoolParam('keyboard_shortcuts', true);
clipboard_out_enabled = getBoolParam('clipboard_out_enabled', true);
const printJobs = createPrintJobs({ automatic: getBoolParam('print_auto', true) });
force_aligned_resolution = getBoolParam('force_aligned_resolution', force_aligned_resolution);

if (isSharedMode) {
    manual_width = 1280;
    manual_height = 720;
    console.log(`Shared mode: Initialized manual_width/Height to ${manual_width}x${manual_height}`);
} else {
    manual_width = getIntParam('manual_width', null);
    manual_height = getIntParam('manual_height', null);
}

if (getStringParam('scaling_dpi', null) === null) {
  scalingDPI = autoDeriveDpi();
} else {
  scalingDPI = getIntParam('scaling_dpi', 96);
}

/**
 * Gaming mode is fullscreen holding the pointer and the keyboard; plain
 * fullscreen holds neither. A transport switch rebuilds Input, so the mode it
 * was in is carried over.
 */
let gamingModeActive = false;

/**
 * Enters fullscreen through the input handler, which owns both modes; before
 * it exists only plain fullscreen is possible.
 * @param gaming Whether to hold the pointer and the keyboard.
 */
const enterFullscreen = (gaming: boolean): void => {
  gamingModeActive = !!gaming;
  const input = window.webrtcInput;
  if (input && gaming && typeof input.enterGamingMode === 'function') {
    input.enterGamingMode();
  } else if (input && typeof input.enterFullscreen === 'function') {
    input.enterFullscreen();
  } else if (document.fullscreenElement === null) {
    // Gaming mode before the input handler exists: the browser's own keyboard
    // lock, where it has one, is all that can be asked for.
    document.documentElement.requestFullscreen(gaming ? { keyboardLock: 'browser' } : undefined)
      .catch((): void => {});
  }
};

/** Hides the start overlay and keeps the screen awake once the user starts the stream. */
const playStream = (): void => {
  if (playButtonElement) playButtonElement.classList.add('hidden');
  if (statusDisplayElement) statusDisplayElement.classList.add('hidden');
  void requestWakeLock();
  console.log("playStream called in WebSocket mode - UI elements hidden.");
};

/** What keeps the picture of the machine this session shows away (`machineTroubleOf`). */
let machineTrouble: string | null = null;
/** Whether the server takes this page's input, which `MK_ACCESS` says in secure mode. */
let inputTaken = true;

/** Asks for another connection to a machine that refused; the settings that follow say how it went. */
const connectMachineAgain = (): void => {
  if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send('vnc');
};

/**
 * Takes what a settings payload says of the machine, over its last picture too.
 * With nothing to say of it, the notice of an unanswerable codec refusal comes
 * back, which a reconnect wrote over as well.
 * @param trouble What `machineTroubleOf` read.
 */
const followMachineTrouble = (trouble: string | null): void => {
  const was = machineTrouble;
  machineTrouble = trouble;
  if (trouble || was) updateStatusDisplay();
  if (trouble) return;
  if (codecRefusalUnanswerable) showCodecRefusal();
  else if (was && streamStarted) hideStreamOverlay();
};

/**
 * Shows what keeps the machine's picture away, else `loadingText`, or else the
 * sentence-cased `status` word (the internal value stays lower-case for
 * comparisons).
 */
const updateStatusDisplay = (): void => {
  if (statusDisplayElement && machineTrouble) {
    const mayAsk = inputTaken && !isSharedMode && clientRole !== 'viewer';
    showMachineTrouble(statusDisplayElement, machineTrouble, mayAsk ? connectMachineAgain : null);
  } else if (statusDisplayElement) {
    const _statusText = loadingText || status;
    statusDisplayElement.textContent = _statusText ? _statusText.charAt(0).toUpperCase() + _statusText.slice(1) : _statusText;
  }
};

/**
 * Prefixes a log line with the wall-clock time.
 * @param msg
 * @returns
 */
window.applyTimestamp = (msg: unknown): string => {
  const now = new Date();
  const ts = `${now.getHours()}:${now.getMinutes()}:${now.getSeconds()}`;
  return `[${ts}] ${msg}`;
};

/**
 * Floors a dimension to the encoder's alignment: 16 when
 * `force_aligned_resolution` is set, 2 otherwise.
 * @param num
 * @returns
 */
const alignResolution = (num: number): number => {
  const alignment = force_aligned_resolution ? 16 : 2;
  return Math.floor(num / alignment) * alignment;
};

/**
 * An automatic request in stream pixels raised to the operator's floor
 * (`floorStreamSize`), aligned.
 * @param size Width and height.
 * @returns
 */
const floorRequest = (size: number[]): number[] =>
  floorStreamSize(size[0], size[1], resizeMinShortSide, force_aligned_resolution ? 16 : 2);


/**
 * Whether the page has MediaStreamTrackGenerator (Chromium only). The standard
 * VideoTrackGenerator is a DedicatedWorker global, so only the video worker can
 * report it, which is why the worker is started before this is consulted.
 *
 * Sink priority: the worker's VideoTrackGenerator, then this, then the worker's
 * OffscreenCanvas, then the page's own canvas. Which of the generators an engine
 * has is probed, never assumed: both come and go with browser releases.
 */
const supportsWindowMSTG = (typeof MediaStreamTrackGenerator !== 'undefined');

/**
 * Whether the worker video sink is enabled (`?offscreen_worker=false` turns
 * it off). The worker hosts either the standard VideoTrackGenerator, whose
 * MediaStreamTrack is transferred back for `<video>.srcObject`, or, where it
 * has none, an OffscreenCanvas it composites onto.
 */
let USE_OFFSCREEN_WORKER = false;
let videoWorker: Worker | null = null;
/**
 * Canvas the worker composites on in `canvas` mode; separate from the main
 * canvas so the JPEG-stripe path is unaffected.
 */
let videoWorkerCanvas: HTMLCanvasElement | null = null;
/** Composite JPEG stripes in the worker; capability-gated at first use. */
let stripeCompositeEnabled = true;
let videoWorkerActive = false;
let videoWorkerReady = false;
/** Sink the worker reported from its self-probe: `vtg`, `canvas`, or `null` while handshaking. */
let videoWorkerMode: string | null = null;
/** VideoTrackGenerator track transferred back from the worker in `vtg` mode. */
let videoWorkerTrack: MediaStreamTrack | null = null;
let videoWorkerCanvasTransferred = false;
let videoWorkerLastGeom: string | null = null;
/**
 * Frames in flight to the worker, which acks each one it consumed; new frames
 * are dropped at the cap so GPU VideoFrames cannot pile up and stall the decoder.
 */
let videoWorkerInFlight = 0;
const VIDEO_WORKER_MAX_IN_FLIGHT = 3;
/**
 * Whether the worker hosts the VideoDecoder (non-shared full-frame H.264 on
 * Safari and Firefox), so decode and present both stay off the main thread
 * and only encoded bytes cross the boundary. The `workerDecoder*` fields track
 * the config last pushed to it; `workerKeyframeCodec` is the SPS codec of the
 * last keyframe, sticky on a parse miss, since a codec string that oscillates
 * reconfigures the worker decoder at every boundary and leaves each delta
 * frame that changed it waiting for a key frame, stalling playback;
 * `workerDecodeFailed` sticks on a worker decoder error and routes decoding
 * back to the main thread, with the worker sink or the 2D canvas presenting.
 */
let decodeInWorker = false;
let workerDecoderCodec: string | null = null, workerDecoderW = 0, workerDecoderH = 0;
let workerKeyframeCodec: string | null = null;
let workerDecodeFailed = false;
// Whether 0x03/0x04 currently bypass the page (see updateVideoDivert), and
// the wire frames the video worker counted since the last metrics tick.
let videoDivertOn = false;
/** Whether the running divert is JPEG's, which acks presented ids. */
let videoDivertStriped = false;
let divertedWireFramesThisPeriod = 0;
/** Whether the worker reported it can decode JPEG, for JPEG's divert gate. */
let videoWorkerJpegDecode = false;
/** Worker spawns attempted, capping respawn churn where Worker() cannot run. */
let videoWorkerSpawnAttempts = 0;
/**
 * A transferred canvas whose element never mirrors the worker's committed
 * size is a placeholder nothing will ever display (Playwright's WebKit);
 * latched after a grace period so presentation returns to the page canvas.
 */
let videoWorkerSinkInert = false;
let workerSinkInertSince = 0;

/**
 * Watches the canvas-mode placeholder actually take committed frames: its
 * element mirrors the worker-side size on the first commit everywhere the
 * sink works, so one that stays at the default size while the worker reports
 * presenting is inert, and presentation falls back to the page canvas.
 * @returns
 */
function checkWorkerSinkAlive(): void {
  const inertNow = videoWorkerMode === 'canvas' && videoWorkerRendered &&
    videoWorkerCanvas && canvas && canvas.width >= 640 && videoWorkerCanvas.width < 640;
  if (!inertNow) { workerSinkInertSince = 0; return; }
  const now = performance.now();
  if (!workerSinkInertSince) { workerSinkInertSince = now; return; }
  if (now - workerSinkInertSince > 1500) {
    videoWorkerSinkInert = true;
    console.info('[Selkies] worker canvas placeholder never took a committed frame; presenting on the page canvas instead.');
    deactivateVideoWorker();
  }
}
const VIDEO_WORKER_SRC = `
${decodeGateSource.replace(/^export /gm, '')}
${decodePaceSource.replace(/^export /gm, '')}
// Video sink and optional in-worker decoder. The sink is a worker-only
// VideoTrackGenerator (its track transferred to the page for <video>.srcObject) or a
// transferred OffscreenCanvas. Encoded chunks are decoded here so no decoded frame
// crosses the thread boundary; a frame transferred in (m.frame) is the warm-up path.
let mode = null, oc = null, ctx = null, writer = null, closed = false, presented = false, tellNextFrame = false;
let dec = null, decConfig = null;
const gate = new DecodeGate();
// The frame rate the page asks the server for while the decoder cannot keep up (lib/decode-pace.ts).
// The page owns stream transitions and seeds or resets this instance when the stream changes.
const pace = new DecodePace();
// Decode figures, gathered only while the page has its stats open and posted as it samples.
let statsOpen = false, statsBytes = 0, statsDecodeMs = 0, statsFrames = 0;
// What reaches the screen from here (lib/present-meter.ts): a canvas draw lands
// at this thread's next animation frame, and the arrival the socket's thread
// dated a frame with is kept by its decode timestamp until then. WebKit's Linux
// ports commit a worker canvas by a task queued behind the draw and run a busy
// worker's animation frames only once its queue drains, which would fold draws
// it committed one by one into one; there a draw lands at the next task.
const createPresentMeter = ${createPresentMeter.toString()};
const isSkiaWebKit = ${isSkiaWebKit.toString()};
const shown = createPresentMeter(typeof requestAnimationFrame !== 'function' ? null
  : isSkiaWebKit(navigator.userAgent, navigator.platform) ? (land) => setTimeout(land, 0)
  : (land) => requestAnimationFrame(land));
const arrivedAt = new Map();
let compositeArrival = -Infinity;
const arrivalOf = (timestamp) => {
  const at = arrivedAt.get(timestamp);
  arrivedAt.delete(timestamp);
  return at > 0 ? at : NaN;
};
// What the decoder turns out, told to the page whenever it changes (tellFacts).
let statsFormat, statsHardware = null, statsProbed = null, toldFormat, toldHardware = null;
const decodeStarts = new Map();
function noteDecoded(f) {
  const started = decodeStarts.get(f.timestamp);
  if (started === undefined) return;
  decodeStarts.delete(f.timestamp);
  statsDecodeMs += performance.now() - started;
  statsFrames++;
}
// Whether the engine has a hardware decoder for the configured stream, asked once per configuration.
function probeHardware(codec, w, h) {
  const probed = codec + ':' + w + 'x' + h;
  if (probed === statsProbed || typeof VideoDecoder === 'undefined') return;
  statsProbed = probed;
  VideoDecoder.isConfigSupported({ codec: codec, codedWidth: w, codedHeight: h, hardwareAcceleration: 'prefer-hardware' })
    .then((r) => { if (statsProbed === probed) { statsHardware = !!r.supported; tellFacts(); } })
    .catch(() => {});
}
// Tells the page, once per change, the pixel format of the decoder's frames and
// whether the engine has a hardware decoder for its configuration.
function tellFacts() {
  if (statsFormat === toldFormat && statsHardware === toldHardware) return;
  toldFormat = statsFormat; toldHardware = statsHardware;
  self.postMessage({ type: 'decodeFacts', format: statsFormat, hardware: statsHardware });
}
function setStatsOpen(open) {
  statsOpen = open;
  decodeStarts.clear();
  statsBytes = 0; statsDecodeMs = 0; statsFrames = 0;
  shown.reset(); arrivedAt.clear(); compositeArrival = -Infinity;
}
// The figures since the page's last sample, posted when it takes the next.
function postDecodeStats() {
  self.postMessage({ type: 'decodeStats', bytes: statsBytes, decodeMs: statsDecodeMs, frames: statsFrames, shown: shown.take() });
  statsBytes = 0; statsDecodeMs = 0; statsFrames = 0;
  if (decodeStarts.size > 64) decodeStarts.clear();
  if (arrivedAt.size > 64) arrivedAt.clear();
}
// Consecutive backpressure drops; a stalled consumer never resumes on its own.
let sinkDrops = 0;
// Keyframe-request throttle while decode is backed up.
let lastNeedKey = 0;
const sendNeedKey = (reason) => {
  const now = Date.now();
  if (now - lastNeedKey < 800) return;
  lastNeedKey = now;
  self.postMessage({ type: 'needKeyframe', reason });
};
const ack = () => self.postMessage({ ack: true });
// The decoded frame waiting for the canvas and when it arrived, and when the
// canvas last finished a draw and how long that draw took.
let waiting = null, waitingAt = NaN, drawQueued = false, drawnAt = -Infinity, drawCost = 0;

// Answers the page's tellNextFrame once a frame has gone to the sink.
function tellFrame() {
  if (!tellNextFrame) return;
  tellNextFrame = false;
  self.postMessage({ type: 'resumedFrame' });
}

// Present one decoded VideoFrame on the active sink, which consumes it; at is
// when it arrived, NaN where unknown. While this thread keeps up with the
// canvas, that is, has been free of drawing for as long as its last draw took,
// a frame is drawn at once, since a timer would only add its own delay.
// Otherwise the canvas takes only the newest frame, drawn by a zero-delay
// timer once the work queued ahead of it has run (WebKit fires a worker's
// timers only while no message waits): a drawImage of a VideoFrame costs
// WebKit 5 to 25 ms and at times over 100, so drawing every frame saturates
// this thread, whose timers then starve while the decode queue grows until
// the gate drops frames. A frame replaced before its draw is closed and
// counted as not shown.
function present(f, at) {
  presentedFrames++;
  if (statsOpen) noteDecoded(f);
  if (mode === 'vtg' && writer && !closed) {
    // Drop on sink backpressure.
    if (writer.desiredSize !== null && writer.desiredSize <= 0) {
      f.close();
      if (statsOpen) shown.refused();
      if (++sinkDrops >= 30) { closed = true; self.postMessage({ type: 'error' }); }
      return;
    }
    sinkDrops = 0;
    // write() consumes/closes f on success; on reject (writable errored) it does NOT, so close it here to avoid leaking the frame.
    writer.write(f).catch(() => { try { f.close(); } catch (_) {} closed = true; self.postMessage({ type: 'error' }); });
    tellFrame();
    return;
  }
  if (!ctx) { f.close(); return; }
  dropWaiting();
  waiting = f;
  waitingAt = at;
  if (drawQueued) return;
  if (performance.now() - drawnAt >= drawCost) { drawWaiting(); return; }
  drawQueued = true;
  setTimeout(drawWaiting, 0);
}

// Closes the frame waiting for the canvas, replaced by a newer one or left
// behind by the decoder that made it.
function dropWaiting() {
  if (!waiting) return;
  waiting.close();
  waiting = null;
  if (statsOpen) shown.superseded(1);
}

function drawWaiting() {
  drawQueued = false;
  const f = waiting, at = waitingAt;
  if (!f) return;
  waiting = null;
  try {
    if (oc.width !== f.displayWidth || oc.height !== f.displayHeight) { oc.width = f.displayWidth; oc.height = f.displayHeight; }
    const start = performance.now();
    ctx.drawImage(f, 0, 0);
    drawnAt = performance.now();
    drawCost = drawnAt - start;
    if (statsOpen) shown.drawn(at);
    tellFrame();
    // Tell the page the OffscreenCanvas has real content so it can hide the
    // main canvas (hiding it before this point flashes black).
    if (!presented) { presented = true; self.postMessage({ type: 'presented' }); }
  } finally { f.close(); }
}

function closeDecoder() {
  dropWaiting();
  if (dec) { try { if (dec.state !== 'closed') dec.close(); } catch (_) {} dec = null; }
  gate.configured();
  wireCodec = null; wireW = 0; wireH = 0; wireDesc = null;
  statsFormat = undefined; statsHardware = null; statsProbed = null;
  toldFormat = undefined; toldHardware = null;
}

// Tells the page of a decoder that failed, and whether it did past pictures it was
// not given (DecodeGate.hasGap). H.264 on WebKit's Linux ports goes through
// GStreamer's avdec_h264 where nothing outranks it, which fails at the first frame
// that predicts past others left out. It decodes the stream all the same, so what
// it takes is a key frame, not another decoder. The pictures are counted for that
// decoder alone.
function decoderFailed() {
  const gap = gate.hasGap();
  closeDecoder();
  self.postMessage({ type: 'decoderError', gap: gap });
}

function configureDecoder(codec, w, h, software, description) {
  closeDecoder();
  startWireStats();
  try {
    dec = new VideoDecoder({ output: (f) => {
                               pace.decoded(); statsFormat = f.format; tellFacts();
                               const at = statsOpen ? arrivalOf(f.timestamp) : NaN;
                               present(decConfig ? fitFrameToStream(f, decConfig.codedWidth, decConfig.codedHeight) : f, at);
                             },
                             error: decoderFailed });
    // configure() is synchronous, so the next chunk decodes without an async gap and
    // an unsupported config surfaces via error(). The page owns the acceleration
    // preference; unset, the UA default takes a hardware decoder where there is one,
    // and the pinned SPS level keeps it from re-initializing mid-stream.
    const cfg = { codec: codec, codedWidth: w, codedHeight: h, optimizeForLatency: true };
    if (software) cfg.hardwareAcceleration = 'prefer-software';
    if (description) cfg.description = description;
    cfg.colorSpace = decoderColorSpace(codec, wireFullRange);
    dec.configure(cfg);
    decConfig = cfg;
    probeHardware(codec, w, h);
    // A keyframe is required after (re)configure.
    gate.configured();
    return true;
  } catch (err) { closeDecoder(); self.postMessage({ type: 'decoderError' }); return false; }
}

// frameId and reference come off the wire header; a frame that names itself
// predicts from nothing the encoder can say (DecodeGate). picture is its count
// (PictureCount), where the pictures are counted.
function decodeChunk(key, data, timestamp, frameId, reference, at, picture) {
  if (!dec || dec.state !== 'configured') return;
  const decision = gate.decide(key, frameId, reference, dec.decodeQueueSize, picture);
  pace.decided(dec.decodeQueueSize, decision !== 'decode');
  if (decision === 'lost') { self.postMessage({ type: 'lostFrame', id: frameId }); return; }
  if (decision === 'flush') {
    try { dec.reset(); dec.configure(decConfig); }
    catch (err) { closeDecoder(); self.postMessage({ type: 'decoderError' }); return; }
  } else if (decision !== 'decode') { sendNeedKey(decision); return; }
  if (statsOpen) {
    decodeStarts.set(timestamp, performance.now());
    if (at > 0) arrivedAt.set(Math.trunc(timestamp), at);
  }
  try { dec.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: timestamp, data: data })); }
  catch (err) { closeDecoder(); self.postMessage({ type: 'decoderError' }); }
}

// Raw stripes routed straight from the socket worker, so decode and
// presentation never touch the page. The header is parsed here and the codec
// is derived from each keyframe's SPS; hints carry the page's fallback guess
// and acceleration preference. Wire stats go up once a second for the page's
// counters, watchdogs, and fps, with the row layout this side is decoding.
let wireCodec = null, wireW = 0, wireH = 0, wireHint = null, wireSoftware = false, wireChromium = false;
// The range the session converted at, and the one each decoder was configured
// with: a decoder outlives the report that names the range, so a change has to
// reach it as a reconfigure rather than only the next configure.
let wireFullRange = false, wireRange = false;
// H.264 as this engine takes it: Annex B as sent, or length-prefixed NAL units
// behind the key frame's avcC description where Annex B is refused.
let wireAvcc = false, wireDesc = null;
const avcFramed = (codec) => wireAvcc && typeof codec === 'string' && codec.startsWith('avc1');
// The codec the page's encoder streams; frames of another are the stream it
// just left, still in flight, and must not build (and lose) a decoder here.
let wireExpect = null;
let wireChunks = 0, wireFrames = 0, wireLastId = -1, wireStatsTimer = null, wireGen = 0;
// A stream's first frame is told at once: the page starts by it, and what waits
// for the picture, the dashboard for one, would wait for the second to pass.
function countWireFrame(frameId) {
  if (wireLastId < 0) self.postMessage({ type: 'wireFirst', gen: wireGen });
  wireFrames++; wireLastId = frameId;
}
// Also runs for a decoder the page feeds chunk by chunk, whose presented frames
// the page's watchdog and decode pace read from here alike.
function startWireStats() {
  if (wireStatsTimer) return;
  wireStatsTimer = setInterval(() => {
    if (!wireChunks && !presentedFrames) return;
    const rows = {};
    if (stripedOn) {
      for (const y in jpegRowHeights) rows[y] = jpegRowHeights[y];
    } else if (dec && wireH > 0) {
      rows[0] = wireH;
    }
    self.postMessage({ type: 'wireStats', gen: wireGen, chunks: wireChunks, frames: wireFrames, lastId: wireLastId, presents: presentedFrames, rows: rows });
    wireChunks = 0; wireFrames = 0; presentedFrames = 0;
    if (!stripedOn && dec) {
      const fps = pace.second();
      if (fps !== undefined) self.postMessage({ type: 'decodePace', fps: fps });
    }
  }, 1000);
}
// The codec helpers by source: a bundler renames the module bindings they
// share, which a stringified function would carry in here unresolved.
${wireCodecsSource.replace(/^export /gm, '')}
const pictures = isSkiaWebKit(navigator.userAgent, navigator.platform) ? new PictureCount() : null;

// JPEG, the striped mode, decodes, composites, and presents in here: each
// stripe decoded in the worker and drawn onto a persistent back-buffer so
// undamaged rows survive, presented by the page's rule -- last row landed, or
// the socket and decoders proven quiet (the stripe clock), else at the
// frame-id boundary -- with the presented id going back over the wire port so
// the server paces against what reached the screen.
const createStripeClock = ${createStripeClock.toString()};
const createChunkStamp = ${createChunkStamp.toString()};
const createFrameFit = ${createFrameFit.toString()};
const mendLostCanvas = ${mendLostCanvas.toString()};
const fitFrameToStream = createFrameFit();
const chunkStamp = createChunkStamp();
let stripedOn = false, wirePort = null;
let jpegLastRow = {}, jpegRowHeights = {}, jpegPending = 0;
// Stripes are numbered as they arrive, which is the order a row's are drawn
// in: frame ids start over with every stream. Those the page hands over came
// before any off the wire, so theirs run below zero. jpegEpoch counts the
// times striped mode ended: a decode begun before the last of them still
// counts out of jpegPending as it lands, and is never drawn.
let jpegArrivals = 0, jpegHandedOver = -(2 ** 32), jpegEpoch = 0;
let stripeBack = null, stripeBackCtx = null, unwatchStripeBack = () => {};
let stripeGeomW = 0, stripeGeomH = 0, stripeGeomKnown = false;
let stripePendingId = null, stripeDirty = false, stripeBottom = false;
let settleTimer = null;
let presentedFrames = 0, wireDimsW = 0, wireDimsH = 0;
const stripeClock = createStripeClock();

function closeStripeState() {
  jpegLastRow = {}; jpegRowHeights = {}; jpegEpoch++;
  stripePendingId = null; stripeDirty = false; stripeBottom = false;
  if (settleTimer) { clearTimeout(settleTimer); settleTimer = null; }
}

// Safari before it took contexts back has no word for it.
const isLost = (context) => !!(context && context.isContextLost && context.isContextLost());
// What the canvases held is gone with their contexts; the key frame that answers the last of them to
// return paints both whole.
function askAfterLoss() {
  if (!isLost(ctx) && !isLost(stripeBackCtx)) self.postMessage({ type: 'needKeyframe', reason: 'canvas_lost' });
}

function makeStripeBack(w, h) {
  const made = new OffscreenCanvas(w, h);
  stripeBack = made;
  stripeBackCtx = made.getContext('2d', { desynchronized: true, alpha: false });
  unwatchStripeBack();
  unwatchStripeBack = mendLostCanvas(made, () => isLost(stripeBackCtx), askAfterLoss, () => {
    makeStripeBack(made.width, made.height);
    askAfterLoss();
  });
}

// Grows to cover every stripe seen; an explicit geometry change rebuilds it.
function stripeEnsureBack(minW, minH) {
  const w = Math.max(stripeGeomW, minW), h = Math.max(stripeGeomH, minH);
  if (!(w > 0) || !(h > 0)) return false;
  if (!stripeBack) {
    makeStripeBack(w, h);
  } else if (stripeBack.width < w || stripeBack.height < h) {
    const old = stripeBack;
    makeStripeBack(Math.max(old.width, w), Math.max(old.height, h));
    try { stripeBackCtx.drawImage(old, 0, 0); } catch (err) {}
  }
  return true;
}

function stripeDrained() {
  return jpegPending === 0;
}

function stripePresent() {
  if (!stripeBack || !stripeDirty) return;
  stripeDirty = false; stripeBottom = false;
  presentedFrames++;
  const at = compositeArrival > 0 ? compositeArrival : NaN;
  compositeArrival = -Infinity;
  if (stripePendingId !== null && wirePort) {
    try { wirePort.postMessage({ presentedId: stripePendingId }); } catch (err) {}
  }
  // A shared viewer learns JPEG's geometry from the composite itself.
  if (!stripeGeomKnown && (stripeBack.width !== wireDimsW || stripeBack.height !== wireDimsH)) {
    wireDimsW = stripeBack.width; wireDimsH = stripeBack.height;
    self.postMessage({ type: 'wireDims', w: wireDimsW, h: wireDimsH });
  }
  if (mode === 'vtg' && writer && !closed) {
    let f = null;
    try { f = new VideoFrame(stripeBack, { timestamp: performance.now() * 1000 }); }
    catch (err) { return; }
    present(f, at);
    return;
  }
  if (ctx) {
    if (oc.width !== stripeBack.width || oc.height !== stripeBack.height) {
      oc.width = stripeBack.width; oc.height = stripeBack.height;
    }
    try { ctx.drawImage(stripeBack, 0, 0); } catch (err) {}
    tellFrame();
    if (statsOpen) shown.drawn(at);
    if (!presented) { presented = true; self.postMessage({ type: 'presented' }); }
  }
}

function stripeScheduleSettle() {
  if (settleTimer) return;
  const wait = Math.max(1, Math.ceil(stripeClock.settleWaitMs()));
  settleTimer = setTimeout(() => {
    settleTimer = null;
    if (!stripeDirty) return;
    if (stripeDrained() && stripeClock.settled()) { stripePresent(); return; }
    stripeScheduleSettle();
  }, wait);
}

// A new frame id proves the previous frame complete, so it goes up first
// unless quiet already presented it.
function stripeBoundary(frameId) {
  if (stripePendingId !== null && frameId !== stripePendingId && stripeDirty &&
      !(stripeDrained() && stripeClock.settled())) {
    stripePresent();
  }
  stripePendingId = frameId;
}

function stripeMaybePresent() {
  if (!stripeDirty) return;
  if (stripeDrained() && (stripeBottom || stripeClock.settled())) { stripePresent(); return; }
  stripeScheduleSettle();
}

// Draws one decoded stripe at its row offset; always consumes the image. at is
// when the stripe arrived; the composite dates from its newest.
function stripeCompose(image, y, h, frameId, arrival, at) {
  const w = image.displayWidth !== undefined ? image.displayWidth : image.width;
  if (!stripeEnsureBack(w, y + h)) { try { image.close(); } catch (err) {} return; }
  // A handed-over row joins the frame the wire is on, if it has begun one.
  if (arrival > 0 || stripePendingId === null) stripeBoundary(frameId);
  if (at > compositeArrival) compositeArrival = at;
  try { stripeBackCtx.drawImage(image, 0, y); stripeDirty = true; } catch (err) {}
  try { image.close(); } catch (err) {}
  if (stripeGeomKnown && y + h >= stripeGeomH) stripeBottom = true;
  stripeMaybePresent();
}

// One stripe off the wire, or one the page took before the divert reached the
// socket's thread and hands over: it counted that one itself.
function onJpegStripe(buffer, at, handedOver) {
  if (buffer.byteLength < 7) return;
  const head = new Uint8Array(buffer, 0, 6);
  const frameId = (head[2] << 8) | head[3];
  const y = (head[4] << 8) | head[5];
  if (!handedOver) {
    wireChunks++;
    if (frameId !== wireLastId) countWireFrame(frameId);
    stripeClock.note(frameId);
  }
  const data = buffer.slice(6);
  if (data.byteLength === 0) return;
  const arrival = handedOver ? ++jpegHandedOver : ++jpegArrivals, epoch = jpegEpoch;
  const done = (image) => {
    jpegPending--;
    if (image && epoch !== jpegEpoch) { try { image.close(); } catch (err) {} image = null; }
    if (!image) { stripeMaybePresent(); return; }
    if (jpegLastRow[y] > arrival) {
      try { image.close(); } catch (err) {}
      stripeMaybePresent();
      return;
    }
    jpegLastRow[y] = arrival;
    const h = image.displayHeight !== undefined ? image.displayHeight : image.height;
    jpegRowHeights[y] = h;
    stripeCompose(image, y, h, frameId, arrival, at);
  };
  if (typeof ImageDecoder !== 'undefined') {
    let d = null;
    try { d = new ImageDecoder({ data: data, type: 'image/jpeg' }); }
    catch (err) { return; }
    jpegPending++;
    d.decode().then((r) => { try { d.close(); } catch (err) {} done(r.image); })
      .catch(() => { try { d.close(); } catch (err) {} done(null); });
  } else if (typeof createImageBitmap === 'function') {
    jpegPending++;
    createImageBitmap(new Blob([data], { type: 'image/jpeg' })).then(done).catch(() => done(null));
  }
}

// A wire message is the bytes, or while the page has its stats open, the bytes
// with the arrival the socket's thread dated them with.
function onWire(message) {
  const buffer = message instanceof ArrayBuffer ? message : message && message.buffer;
  const at = message instanceof ArrayBuffer ? NaN : message && message.at;
  if (!(buffer instanceof ArrayBuffer) || buffer.byteLength < 1) return;
  statsBytes += buffer.byteLength;
  if (stripedOn) {
    const type = new Uint8Array(buffer, 0, 1)[0];
    if (type === 0x03) onJpegStripe(buffer, at, false);
    return;
  }
  if (buffer.byteLength < 13) return;
  const head = new Uint8Array(buffer, 0, 12);
  if (wireExpect && wireCodecName(head[1]) !== wireExpect) return;
  const key = wireFrameIsKey(head[1]);
  const frameId = (head[2] << 8) | head[3];
  const w = (head[6] << 8) | head[7];
  const h = (head[8] << 8) | head[9];
  const reference = (head[10] << 8) | head[11];
  wireChunks++;
  if (frameId !== wireLastId) countWireFrame(frameId);
  const payload = buffer.slice(12);
  const bytes = new Uint8Array(payload);
  let codec = wireCodec;
  if (key) codec = codecStringFor(wireCodecName(head[1]), bytes, w, h, 0, false, wireChromium);
  else if (!codec) codec = wireHint;
  if (!codec) { sendNeedKey('no_codec'); return; }
  const framed = avcFramed(codec);
  const desc = key && framed ? avcDescription(bytes) : wireDesc;
  if (!dec || dec.state !== 'configured' || codec !== wireCodec || w !== wireW || h !== wireH
      || wireRange !== wireFullRange || (key && framed && !sameBytes(desc, wireDesc))) {
    // Only a keyframe may (re)configure: deltas against a lost state are noise.
    if (!key) { sendNeedKey('no_key'); return; }
    if (!configureDecoder(codec, w, h, wireSoftware, desc)) return;
    wireCodec = codec; wireW = w; wireH = h; wireDesc = desc; wireRange = wireFullRange;
    self.postMessage({ type: 'wireDims', w: w, h: h });
  }
  const picture = pictures && codec.startsWith('avc1') ? pictures.next(bytes) : undefined;
  decodeChunk(key, framed ? annexbToAvcc(bytes) : payload, chunkStamp(), frameId, reference, at, picture);
}

const jpegCaps = {
  jpegDecode: typeof ImageDecoder !== 'undefined' || typeof createImageBitmap === 'function',
};
if (typeof VideoTrackGenerator !== 'undefined') {
  try {
    const g = new VideoTrackGenerator();
    writer = g.writable.getWriter();
    mode = 'vtg';
    self.postMessage(Object.assign({ type: 'mode', mode: 'vtg', track: g.track }, jpegCaps), [g.track]);
  } catch (e) { self.postMessage(Object.assign({ type: 'mode', mode: 'canvas' }, jpegCaps)); }
} else {
  self.postMessage(Object.assign({ type: 'mode', mode: 'canvas' }, jpegCaps));
}

self.onmessage = (e) => {
  const m = e.data;
  // WebKit's Skia ports race the page's paint on an accelerated worker canvas and crash
  // the web process; an unaccelerated one stays out of the race.
  if (m.canvas) {
    oc = m.canvas;
    ctx = oc.getContext('2d', { desynchronized: true, willReadFrequently: isSkiaWebKit(navigator.userAgent, navigator.platform) });
    // A canvas handed over is not to be had again: the page makes another, and a worker for it.
    mendLostCanvas(oc, () => isLost(ctx), askAfterLoss, () => {
      self.postMessage({ type: 'needKeyframe', reason: 'canvas_lost' });
      self.postMessage({ type: 'error' });
    });
    if (!mode) mode = 'canvas';
    return;
  }
  if (m.type === 'decoderConfig') { configureDecoder(m.codec, m.codedWidth, m.codedHeight, m.software, m.description || null); return; }
  if (m.type === 'closeDecoder') { closeDecoder(); return; }
  if (m.type === 'decodePaceReset') { pace.reset(); return; }
  if (m.type === 'decodePaceSeed') { pace.seed(m.fps); return; }
  if (m.type === 'statsOpen') { setStatsOpen(!!m.open); return; }
  if (m.type === 'decodeStats') { postDecodeStats(); return; }
  if (m.type === 'chunk') {
    // Not ready yet; the page will resend a keyframe.
    decodeChunk(m.key, m.data, m.timestamp, m.frameId, m.reference, m.at, m.picture);
    return;
  }
  if (m.type === 'wireIn') {
    if (m.codecHint) wireHint = m.codecHint;
    wireSoftware = !!m.software;
    wireChromium = !!m.chromium;
    wireAvcc = !!m.avcc;
    wireFullRange = !!m.fullRange;
    // Another socket: the counts start over under the page's generation for
    // this wiring, and the last one's port is let go, its frames stale, with
    // the first message of the new one, up to which its stream may run on.
    wireGen = m.gen || 0;
    wireChunks = 0; wireFrames = 0; wireLastId = -1; presentedFrames = 0;
    wirePort ??= m.port;
    m.port.onmessage = (ev) => {
      if (wirePort !== m.port) {
        if (wirePort) wirePort.onmessage = null;
        wirePort = m.port;
      }
      onWire(ev.data);
    };
    startWireStats();
    return;
  }
  if (m.type === 'stripe') { if (stripedOn) onJpegStripe(m.buffer, NaN, true); return; }
  if (m.type === 'tellNextFrame') { tellNextFrame = true; return; }
  if (m.type === 'wireMode') {
    const striped = !!m.striped;
    wireExpect = m.codec || null;
    if (striped !== stripedOn) {
      stripedOn = striped;
      // The sink re-announces in the new mode, so the page re-hides its
      // canvas even when the old mode had already consumed 'presented'.
      presented = false;
      if (striped) closeDecoder(); else closeStripeState();
    }
    return;
  }
  if (m.type === 'wireGeom') {
    const know = m.w > 0 && m.h > 0;
    if (know && (m.w !== stripeGeomW || m.h !== stripeGeomH)) {
      stripeGeomW = m.w; stripeGeomH = m.h;
      if (stripeBack && (stripeBack.width !== m.w || stripeBack.height !== m.h)) {
        // A real geometry change; the server keyframes it, so stale rows go.
        stripeBack = null; stripeBackCtx = null;
        stripeDirty = false; stripePendingId = null;
        jpegLastRow = {}; jpegRowHeights = {};
      }
    }
    stripeGeomKnown = stripeGeomKnown || know;
    return;
  }
  if (m.type === 'wireHints') {
    if (m.codecHint) wireHint = m.codecHint;
    if (m.software !== undefined) wireSoftware = !!m.software;
    if (m.fullRange !== undefined && !!m.fullRange !== wireFullRange) {
      wireFullRange = !!m.fullRange;
      if (dec) sendNeedKey('color_range');
    }
    if (m.chromium !== undefined) wireChromium = !!m.chromium;
    if (m.avcc !== undefined) wireAvcc = !!m.avcc;
    return;
  }
  // Fallback: a main-thread-decoded frame transferred in.
  if (m.frame) {
    present(m.frame, m.at);
    ack();
  }
};`;

/**
 * Creates the main-thread (Chromium) track generator; the worker-only
 * VideoTrackGenerator is handled by the video worker instead.
 * @returns
 */
function createVideoTrackGenerator(): {track: MediaStreamTrack, writable: WritableStream} | null {
  try {
    if (typeof MediaStreamTrackGenerator !== 'undefined') {
      const g = new MediaStreamTrackGenerator({ kind: 'video' });
      return { track: g, writable: g.writable };
    }
  } catch (e) {
    console.warn('MediaStreamTrackGenerator unavailable, using canvas:', e);
  }
  return null;
}

/**
 * Starts the `<video>` sink. Safari under its default autoplay setting can
 * leave even this muted element paused without a user gesture, black behind
 * its own play glyph; `playOnGesture` then starts it on the next press or key.
 */
function playSinkVideo(): void {
  if (!videoElement || !videoElement.paused || !videoElement.srcObject) return;
  const p: Promise<void> | undefined = videoElement.play();
  if (p === undefined) return;
  p.catch((e: Error): void => {
    if (!videoElement!.paused || sinkPlayRefused) return;
    sinkPlayRefused = true;
    console.warn(`Video playback refused (${e && e.name}): the browser waits for a user gesture; the next press or key starts it.`);
  });
}

/**
 * Starts what the browser held back for want of a user gesture: a paused
 * `<video>` sink and a suspended audio context. Listens in the capture phase
 * on the window, so the stream overlay's own handlers cannot keep the press
 * from it. A sink started this way shows only frames written after it, so a
 * refused one asks for a key frame as it plays: a still screen would not send
 * one on its own, and the sink's play promise waits for a frame to show.
 */
function playOnGesture(): void {
  if (videoElement && videoElement.paused && videoElement.srcObject) {
    const p: Promise<void> | undefined = videoElement.play();
    if (sinkPlayRefused) requestKeyframe();
    if (p !== undefined) {
      p.then((): void => {
        if (!sinkPlayRefused) return;
        sinkPlayRefused = false;
        console.log('Video playback started on a user gesture.');
      }, (): void => {});
    }
  }
  if (audioContext && audioContext.state === 'suspended') audioContext.resume().catch((): void => {});
}

/**
 * Lazily wires the `<video>` element to a fresh track generator; a writable
 * that later errors or closes falls back to the canvas so the element never freezes.
 * @returns True when the writer is ready.
 */
function ensureMstgWriter(): boolean {
  if (videoFrameWriter) return true;
  if (!videoElement) return false;
  const gen = createVideoTrackGenerator();
  if (!gen) return false;
  videoTrack = gen.track;
  try { videoFrameWriter = gen.writable.getWriter(); }
  catch (e) { console.warn('track writer failed:', e); try { videoTrack.stop(); } catch (_) {} videoTrack = null; return false; }
  const closed: Promise<void> | undefined = videoFrameWriter.closed;
  if (closed !== undefined) {
    const w = videoFrameWriter;
    closed.catch((): void => { if (videoFrameWriter === w) deactivateMstg(); });
  }
  try { videoElement.srcObject = new MediaStream([videoTrack]); }
  catch (e) {
    console.warn('srcObject failed:', e);
    videoFrameWriter.close().catch((): void => {}); videoFrameWriter = null;
    try { videoTrack.stop(); } catch (_) {} videoTrack = null;
    return false;
  }
  playSinkVideo();
  return true;
}

/** Closes the track generator writer and detaches its stream from the `<video>`. */
function teardownMstgWriter(): void {
  if (videoFrameWriter) { videoFrameWriter.close().catch((): void => {}); videoFrameWriter = null; }
  if (videoTrack) { try { videoTrack.stop(); } catch (e) {} videoTrack = null; }
  if (videoElement) { try { videoElement.srcObject = null; } catch (e) {} }
}

/**
 * Presents a VideoFrame through the main-thread track generator, showing the
 * `<video>` and hiding the canvas once it has rendered. Until then the frame
 * is also painted on the canvas, since a fresh connection has nothing there
 * yet and an empty `<video>` would show black. The resize handlers re-show
 * the canvas with a fresh transform, so it is re-hidden every frame and its
 * box re-mirrored whenever it changed; a backpressured sink drops the frame
 * rather than building latency.
 * @param frame
 * @returns True when consumed (the caller must not close it), false
 *     to fall back to the canvas.
 */
function presentFrameToVideo(frame: VideoFrame): boolean {
  if (!ensureMstgWriter()) return false;
  if (!mstgActive) {
    mstgActive = true;
    mstgLastGeom = null;
    mstgRendered = false;
    // Only one sink may be shown. The worker canvas holds the last composite of
    // the JPEG mode just left, and it would cover this <video> until a reload.
    if (videoWorkerActive && videoWorkerMode !== 'vtg' && videoWorkerCanvas) {
      videoWorkerActive = false;
      videoWorkerRendered = false;
      videoWorkerCanvas.style.display = 'none';
    }
    if (videoElement) {
      videoElement.style.display = 'block';
      videoElement.style.objectFit = 'fill';
      playSinkVideo();
      if (typeof videoElement.requestVideoFrameCallback === 'function') {
        const gen = ++sinkRevealGen;
        videoElement.requestVideoFrameCallback((): void => {
          if (gen !== sinkRevealGen || !mstgActive) return;
          mstgRendered = true;
          if (canvas) canvas.style.display = 'none';
        });
      } else {
        // Rendering cannot be observed here; assume the frame was presented.
        mstgRendered = true;
      }
    }
  }
  if (canvas && videoElement) {
    if (mstgRendered && canvas.style.display !== 'none') canvas.style.display = 'none';
    if (canvasGeomDirty || mstgLastGeom === null) {
      mstgLastGeom = canvas.style.cssText;
      videoElement.style.cssText = mstgLastGeom;
      videoElement.style.display = 'block';
      videoElement.style.objectFit = 'fill';
      canvasGeomDirty = false;
    }
  }
  if (!mstgRendered && canvas && canvasContext && canvas.width > 0 && canvas.height > 0) {
    try { canvasContext.drawImage(frame, 0, 0); } catch (e) {}
  }
  if (videoFrameWriter!.desiredSize !== null && videoFrameWriter!.desiredSize <= 0) {
    frame.close();
    if (streamStats.open) pageShown.refused();
    if (++mstgConsecutiveDrops >= SINK_STALL_DROP_LIMIT) {
      console.warn(`Video track sink stalled (${mstgConsecutiveDrops} consecutive drops); rebuilding it.`);
      deactivateMstg();
    }
    return true;
  }
  mstgConsecutiveDrops = 0;
  const activeWriter = videoFrameWriter;
  videoFrameWriter!.write(frame).catch((): void => {
    try { frame.close(); } catch (e) {}
    if (videoFrameWriter === activeWriter) deactivateMstg();
  });
  resumedFrame.handed(videoElement);
  return true;
}

/**
 * Tells the video worker the display geometry, which sizes the back-buffer
 * its JPEG composite persists on; the canvas buffer is stream-resolution
 * physical pixels, exactly the space stripe offsets address.
 * @returns
 */
function syncWireGeom(): void {
  if (!videoWorker || !canvas || !(canvas.width > 0) || !(canvas.height > 0)) return;
  try { videoWorker.postMessage({ type: 'wireGeom', w: canvas.width, h: canvas.height }); }
  catch (e) { /* respawns fresh */ }
}

/** The latest wiring of a socket to the video worker, which its wireStats echo. */
let videoWireGen = 0;

/**
 * Connects the socket worker to the video worker, so diverted stripes reach
 * decode without the page's thread on them; a fresh channel per call, for a
 * restarted transport or video worker. The divert itself stays off until
 * updateVideoDivert turns it on.
 * @returns
 */
function wireSocketToVideoWorker(): void {
  if (!videoWorker || !websocket || typeof websocket.connectVideo !== 'function') return;
  const channel = new MessageChannel();
  try {
    videoWorker.postMessage({
      type: 'wireIn', port: channel.port1, gen: ++videoWireGen,
      codecHint: workerKeyframeCodec, software: preferSoftwareDecode, chromium: isChromium,
      avcc: h264Framing() === 'avcc', fullRange: sessionFullRange,
    }, [channel.port1]);
    // The framing probe may still be running when the worker is wired; its
    // answer is forwarded once it lands, so a stripe decoder built before it
    // does not feed Annex B to an engine that refuses it.
    const worker = videoWorker;
    void h264FramingReady.then((answer: string): void => {
      if (videoWorker !== worker) return;
      try { worker.postMessage({ type: 'wireHints', avcc: answer === 'avcc' }); } catch (e) { /* respawns fresh */ }
    });
    websocket.connectVideo(channel.port2);
  } catch (e) {
    console.warn('Could not connect the socket worker to the video worker:', e);
  }
  syncWireGeom();
  updateVideoDivert(true);
}

/**
 * Points the socket worker's divert at the current truth: on while the video
 * worker is the decoder for a full-frame video encoder and healthy, or, for
 * JPEG's stripes, while it can decode and composite them (any sink; gated off
 * with the worker escape hatch). Called wherever any input flips -- the
 * worker's mode reply, its deactivation or decoder failure, an encoder
 * switch, a rebuilt transport. Striped acks report the presented id, so a
 * client that cannot render sheds load exactly as the page path does.
 * @param [force] Resend even when the value is unchanged, for a
 *     transport whose worker started fresh and holds the default.
 * @returns
 */
function updateVideoDivert(force?: boolean): void {
  // The next paint tick spawns JPEG's worker and takes down the sink a mode left.
  wakePaintLoop();
  const striped = currentEncoderMode === 'jpeg';
  const stripedReady = USE_OFFSCREEN_WORKER && videoWorkerReady && videoWorkerJpegDecode;
  const on = !!(websocket && typeof websocket.setVideoDivert === 'function' &&
    videoWorkerReady && !workerDecodeFailed &&
    (striped ? stripedReady : decodeInWorker));
  if (videoWorker) {
    try {
      videoWorker.postMessage({ type: 'wireMode', striped, codec: striped ? null : codecOfEncoder(currentEncoderMode) });
    } catch (e) { /* respawns fresh */ }
  }
  // The striped flag is part of the state: a full-frame divert rolling into
  // JPEG's keeps `on` but changes the ack source and the sink upkeep.
  if (on === videoDivertOn && striped === videoDivertStriped && !force) return;
  videoDivertOn = on;
  videoDivertStriped = striped;
  window.videoDivertOn = on;
  if (!on) window.videoStripeRows = {};
  if (websocket && typeof websocket.setVideoDivert === 'function') {
    websocket.setVideoDivert(on, striped ? 'present' : 'receive');
  }
  // The diverted wire feeds the worker sink directly, so the page-side present
  // helpers that would normally reveal it never run; shown from here instead.
  if (on) {
    if (striped) {
      // The worker decodes now; a page-built decoder would only sit
      // configured behind it until the next resize or reconnect.
      clearAllVncStripeDecoders();
      // Newest first, whose frame id is the one the worker then acks.
      for (const buffer of [...jpegStripesTaken.values()].reverse()) handStripeOver(buffer);
      cleanupJpegStripeQueue();
    }
    syncWireGeom();
    activateWorkerSinkDisplay();
  }
}

/**
 * Gives the video worker a JPEG stripe that reached the page.
 * @param buffer The stripe's message, which moves to the worker.
 */
function handStripeOver(buffer: ArrayBuffer): void {
  try { videoWorker?.postMessage({ type: 'stripe', buffer }, [buffer]); } catch (e) { /* respawns fresh */ }
}

/** Sink descriptions already announced, so a re-handshake never repeats one. */
const announcedSinks = new Set();
/**
 * Says where frames are being presented, once per distinct sink. Every path
 * that settles presentation announces through this, including the fall back to
 * the page canvas when a worker sink fails: a session whose sink is not the one
 * it asked for says so as plainly as one that got it.
 * @param description
 */
/**
 * How a JPEG stripe becomes a picture on this engine: `ImageDecoder` where
 * WebCodecs offers it, `createImageBitmap` otherwise, and neither where the
 * engine has no path at all. Named with where it runs, since the video worker
 * decodes for the page when it reported that it can.
 * @returns
 */
function jpegDecodePath(): string {
  const where = videoWorkerActive && videoWorkerJpegDecode ? ' in the video worker' : ' on the page';
  if (typeof ImageDecoder !== 'undefined') return `ImageDecoder${where}`;
  if (typeof createImageBitmap === 'function') return `createImageBitmap${where}`;
  return '';
}

function announceSink(description: string): void {
  currentSink = description;
  if (announcedSinks.has(description)) return;
  announcedSinks.add(description);
  console.info(`[Selkies] video sink: ${description}`);
}

/**
 * Lazily creates the video worker and completes its capability handshake.
 * The worker self-probes VideoTrackGenerator on startup and reports `vtg`
 * (it transferred a track back for `<video>.srcObject`) or `canvas` (it is
 * handed an OffscreenCanvas to composite on). Its other messages: `ack` per
 * consumed frame, `error` when the generator writable failed, `presented`
 * once its canvas has real content, `needKeyframe` (`no_key` after a
 * reconfigure, `overload` when the decode backlog forced a resync; throttled
 * to one per 800 ms) and `decoderError`, after which chunks return to
 * main-thread decode while the sink stays up for transferred frames; for the
 * stats, `decodeFacts` whenever what its decoder turns out changes, and
 * `decodeStats` when the page asks for a sample.
 * @returns True once a sink is wired; until then, and for good where the
 *     page's policy refuses workers (`workersBlocked`), frames fall back to
 *     the main canvas.
 */
function ensureVideoWorker(): boolean {
  if (videoWorkerSinkInert || workersBlocked()) return false;
  if (videoWorkerReady) return true;
  if (videoWorker) return false;
  try {
    // The Worker keeps its own reference to the script, so the object URL is
    // revoked at once rather than living until the page unloads.
    const workerURL = URL.createObjectURL(new Blob([VIDEO_WORKER_SRC], { type: 'text/javascript' }));
    videoWorkerSpawnAttempts++;
    videoWorker = new Worker(workerURL);
    URL.revokeObjectURL(workerURL);
    if (streamStats.open) videoWorker.postMessage({ type: 'statsOpen', open: true });
    if (decodePace !== null) videoWorker.postMessage({ type: 'decodePaceSeed', fps: decodePace });
    if (resumedFrame.awaited()) videoWorker.postMessage({ type: 'tellNextFrame' });
    videoWorkerInFlight = 0;
    wireSocketToVideoWorker();
    videoWorker.onerror = (e: ErrorEvent): void => { console.warn('video worker error:', e && e.message); deactivateVideoWorker(); };
    videoWorker.onmessage = (e: MessageEvent<VideoWorkerMessage>): void => {
      const m = e.data;
      if (!m) return;
      if (m.ack) { if (videoWorkerInFlight > 0) videoWorkerInFlight--; return; }
      if (m.type === 'error') { deactivateVideoWorker(); return; }
      if (m.type === 'presented') {
        if (codecRefusalUnanswerable) endCodecRefusal();
        videoWorkerRendered = true;
        if (videoWorkerActive && canvas) canvas.style.display = 'none';
        return;
      }
      if (m.type === 'resumedFrame') {
        resumedFrame.handed(videoWorkerMode === 'vtg' ? videoElement : null);
        return;
      }
      if (m.type === 'needKeyframe') {
        console.info(`[VideoWorker] keyframe requested: ${m.reason}`);
        requestKeyframe();
        return;
      }
      if (m.type === 'lostFrame') {
        sendLostFrame(m.id);
        return;
      }
      if (m.type === 'decodePace') {
        followDecodePace(m.fps);
        return;
      }
      if (m.type === 'decoderError' && m.gap) {
        console.info('[VideoWorker] keyframe requested: the decoder failed past frames left out');
        workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
        requestKeyframe(true);
        return;
      }
      if (m.type === 'decoderError') {
        workerDecodeFailed = true;
        workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
        workerKeyframeCodec = null;
        updateVideoDivert();
        // The page path takes over from the next key frame: it needs one to
        // build (or refuse) its own decoder, and a still screen would not
        // send another on its own.
        requestKeyframe();
        return;
      }
      if (m.type === 'decodeStats') {
        takeStreamSample(m);
        return;
      }
      if (m.type === 'decodeFacts') {
        workerDecode.format = m.format;
        workerDecode.hardware = m.hardware;
        describeClient();
        return;
      }
      if (m.type === 'wireFirst') {
        if (!streamStarted && m.gen === videoWireGen) startStream();
        return;
      }
      if (m.type === 'wireStats') {
        window.videoChunksReceived += m.chunks;
        if (m.chunks > 0) lastVideoChunkAt = performance.now();
        // JPEG's fps means composites presented, exactly as on the page path;
        // full-frame rate stays a wire measure.
        if (currentEncoderMode === 'jpeg') frameCount += (m.presents || 0);
        else divertedWireFramesThisPeriod += m.frames;
        if ((m.presents || 0) > 0) {
          lastVideoOutputAt = performance.now();
          if (codecRefusalUnanswerable) endCodecRefusal();
        }
        if (m.lastId >= 0) { lastReceivedVideoFrameId = m.lastId; lastReceivedVideoFrameAt = performance.now(); }
        if (m.rows) window.videoStripeRows = m.rows;
        if (isSharedMode && m.chunks > 0) lastSharedVideoChunkTime = performance.now();
        // Only frames of this wiring's socket start the stream: a tick counting the
        // last socket's would end a reconnect's wait for its first frame early,
        // and the key frame requests that wait makes.
        if (!streamStarted && m.gen === videoWireGen && m.frames > 0) startStream();
        if (m.chunks > 0 && m.gen === videoWireGen && startVideoWatchdogTimer !== null) clearStartVideoWatchdog();
        if (videoDivertOn) {
          activateWorkerSinkDisplay();
          checkWorkerSinkAlive();
        }
        return;
      }
      if (m.type === 'wireDims') {
        observeDecodedStreamSize(m.w, m.h);
        // A shared viewer's geometry comes from the wire; diverted, the wire
        // is only visible here.
        if (isSharedMode && m.w > 0 && m.h > 0 &&
            (manual_width !== m.w || manual_height !== m.h)) {
          manual_width = m.w;
          manual_height = m.h;
          console.log(`Shared mode: stream is ${manual_width}x${manual_height} (physical).`);
          applyManualCanvasStyle(manual_width!, manual_height!, true);
        }
        return;
      }
      if (m.type === 'mode') {
        videoWorkerJpegDecode = !!m.jpegDecode;
        if (m.mode === 'vtg' && m.track) {
          if (!videoElement) { deactivateVideoWorker(); return; }
          videoWorkerMode = 'vtg';
          videoWorkerTrack = m.track;
          try {
            videoElement.srcObject = new MediaStream([m.track]);
            playSinkVideo();
          } catch (err) { console.warn('VTG srcObject failed:', err); deactivateVideoWorker(); return; }
          announceSink('VideoTrackGenerator in the video worker.');
          decodeInWorker = true;
          videoWorkerReady = true;
          videoWorkerSpawnAttempts = 0;
          syncWireGeom();
          updateVideoDivert();
        } else if (supportsWindowMSTG &&
            isVideoEncoder(currentEncoderMode)) {
          // No worker generator, but the page has one: it feeds a <video>
          // element, which beats compositing a canvas by hand.
          announceSink('MediaStreamTrackGenerator on the page — '
            + 'this browser exposes no VideoTrackGenerator to a worker.');
          deactivateVideoWorker();
          return;
        } else {
          videoWorkerMode = 'canvas';
          announceSink(supportsWindowMSTG
            ? 'OffscreenCanvas in the video worker for JPEG; '
              + 'full-frame video presents through the page MediaStreamTrackGenerator.'
            : 'OffscreenCanvas in the video worker — '
              + 'this browser exposes no VideoTrackGenerator to a worker and no '
              + 'MediaStreamTrackGenerator on the page, so frames are composited rather '
              + 'than handed to a <video> element.');
          if (!videoWorkerCanvas) { deactivateVideoWorker(); return; }
          try {
            const off = videoWorkerCanvas.transferControlToOffscreen();
            videoWorkerCanvasTransferred = true;
            videoWorker!.postMessage({ canvas: off }, [off]);
          } catch (err) { console.warn('OffscreenCanvas transfer failed:', err); deactivateVideoWorker(); return; }
          // With a page generator the worker serves only the JPEG divert;
          // full-frame decode stays on the page feeding that generator.
          decodeInWorker = !supportsWindowMSTG;
          videoWorkerReady = true;
          videoWorkerSpawnAttempts = 0;
          syncWireGeom();
          updateVideoDivert();
        }
      }
    };
    return false;
  } catch (e) {
    console.warn('video worker init failed, using main canvas:', e);
    deactivateVideoWorker();
    return false;
  }
}

/**
 * Terminates the video worker and returns presentation to the main canvas.
 * The worker decoder config is forgotten so a recreated worker is configured
 * afresh, and a transferred OffscreenCanvas, which can never be transferred
 * again, is replaced by a fresh `<canvas>` element. The sink is announced from
 * here as well: this is where a worker that failed to start or died hands
 * presentation back, and a session that ends up somewhere other than where it
 * asked to be is the one that most needs to say so.
 */
function deactivateVideoWorker(): void {
  const wasVtg = (videoWorkerMode === 'vtg');
  announceSink(supportsWindowMSTG
    ? 'MediaStreamTrackGenerator on the page.'
    : '2D canvas on the page — no video worker sink.');
  const wasTransferred = videoWorkerCanvasTransferred;
  videoWorkerActive = false; videoWorkerReady = false; videoWorkerMode = null;
  decodeInWorker = false;
  videoWorkerJpegDecode = false;
  workerSinkInertSince = 0;
  updateVideoDivert();
  videoWorkerInFlight = 0; videoWorkerCanvasTransferred = false;
  videoWorkerRendered = false; sinkRevealGen++;
  workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
  workerKeyframeCodec = null;
  if (videoWorker) { try { videoWorker.terminate(); } catch (_) {} videoWorker = null; }
  if (wasVtg) {
    if (videoWorkerTrack) { try { videoWorkerTrack.stop(); } catch (_) {} videoWorkerTrack = null; }
    if (videoElement) { try { videoElement.srcObject = null; } catch (_) {} videoElement.style.display = 'none'; }
  }
  if (wasTransferred && videoWorkerCanvas) {
    const parent = videoWorkerCanvas.parentNode;
    const fresh = document.createElement('canvas');
    fresh.id = videoWorkerCanvas.id;
    fresh.style.display = 'none';
    if (parent) parent.replaceChild(fresh, videoWorkerCanvas);
    videoWorkerCanvas = fresh;
  } else if (videoWorkerCanvas) {
    videoWorkerCanvas.style.display = 'none';
  }
  if (canvas) canvas.style.display = 'block';
}

/**
 * Shows the active worker sink (`<video>` for VTG, the worker canvas
 * otherwise), hides the main canvas once the sink has rendered
 * (requestVideoFrameCallback for VTG, the worker's one-time `presented`
 * message for canvas mode), and mirrors the canvas box onto the sink whenever
 * it changed.
 * @returns False while no sink target exists yet.
 */
function activateWorkerSinkDisplay(): boolean {
  const target = (videoWorkerMode === 'vtg') ? videoElement : videoWorkerCanvas;
  if (!target) return false;
  if (!videoWorkerActive) {
    videoWorkerActive = true; videoWorkerLastGeom = null;
    videoWorkerRendered = false;
    // The page generator's <video> is the other sink; shown, it would cover
    // this canvas with the last frame of the mode just left.
    if (target !== videoElement) {
      if (mstgActive) deactivateMstg();
      else if (videoElement) videoElement.style.display = 'none';
    }
    target.style.display = 'block'; target.style.objectFit = 'fill';
    if (videoWorkerMode === 'vtg') {
      // It was started while hidden, which a browser may refuse or pause.
      playSinkVideo();
      if ('requestVideoFrameCallback' in target && typeof target.requestVideoFrameCallback === 'function') {
        const gen = ++sinkRevealGen;
        target.requestVideoFrameCallback((): void => {
          if (gen !== sinkRevealGen || !videoWorkerActive) return;
          videoWorkerRendered = true;
          if (canvas) canvas.style.display = 'none';
        });
      } else {
        // Rendering cannot be observed here; assume the frame was presented.
        videoWorkerRendered = true;
      }
    }
  }
  if (canvas) {
    if (videoWorkerRendered && canvas.style.display !== 'none') canvas.style.display = 'none';
    if (canvasGeomDirty || videoWorkerLastGeom === null) {
      videoWorkerLastGeom = canvas.style.cssText;
      target.style.cssText = videoWorkerLastGeom;
      target.style.display = 'block';
      target.style.objectFit = 'fill';
      canvasGeomDirty = false;
    }
  }
  return true;
}

/**
 * Transfers a main-thread-decoded VideoFrame to the worker sink, the fallback
 * while the worker decoder warms up. A frame past the in-flight cap is dropped
 * rather than queued behind a stalled decoder, and a frame that postMessage
 * detached or closed is reported consumed so the caller never reuses it.
 * @param frame
 * @returns True when consumed (the caller must not close it).
 */
function presentFrameToWorker(frame: VideoFrame): boolean {
  if (!ensureVideoWorker()) return false;
  if (!activateWorkerSinkDisplay()) return false;
  checkWorkerSinkAlive();
  if (videoWorkerSinkInert) return false;
  if (videoWorkerInFlight >= VIDEO_WORKER_MAX_IN_FLIGHT) {
    try { frame.close(); } catch (_) {}
    if (streamStats.open) pageShown.refused();
    return true;
  }
  try {
    videoWorker!.postMessage({ frame, at: streamStats.open ? takeArrival(frame.timestamp) : Number.NaN }, [frame]);
    videoWorkerInFlight++;
  }
  catch (e) { try { frame.close(); } catch (_) {} deactivateVideoWorker(); return true; }
  return true;
}

let workerCfgLogLast = Number.NEGATIVE_INFINITY, workerCfgLogSuppressed = 0;
const WORKER_CFG_LOG_MIN_INTERVAL_MS = 5000;
/**
 * Rate-limited log of worker decoder reconfigures. A healthy stream
 * reconfigures about once per session (join, resolution change), so a storm
 * with flipping codec strings is the diagnostic; at most one line per
 * interval, with a suppressed count so repeats stay visible.
 * @param codec
 * @param w
 * @param h
 */
function logWorkerDecoderConfig(codec: string, w: number, h: number): void {
  const now = performance.now();
  if (now - workerCfgLogLast >= WORKER_CFG_LOG_MIN_INTERVAL_MS) {
    const suppressed = workerCfgLogSuppressed > 0 ? ` (+${workerCfgLogSuppressed} suppressed)` : '';
    console.info(`[VideoWorker] decoder (re)configure: codec=${codec} ${w}x${h}${workerDecoderCodec ? ` (was ${workerDecoderCodec} ${workerDecoderW}x${workerDecoderH})` : ''}${suppressed}`);
    workerCfgLogLast = now;
    workerCfgLogSuppressed = 0;
  } else {
    workerCfgLogSuppressed++;
  }
}

/**
 * Forwards an encoded full-frame H.264 chunk to the worker's own decoder,
 * reconfiguring it when the codec or coded dimensions change. A configured
 * decoder starts at a key frame: one that came with the change is decoded
 * as it is, and a delta frame that came with it costs a key frame request.
 * A delta in avcC framing is dropped before the configure, since the
 * decoder's description comes from a key frame's parameter sets. A frame
 * handed on starts the stream, as one the socket worker diverts to the worker
 * does, which ends the key frame requests the wait for a first frame makes.
 * @param isKey
 * @param dataBuf The Annex-B payload; transferred, not copied.
 * @param w Coded width.
 * @param h Coded height.
 * @param codec The `avc1.PPCCLL` codec string.
 * @param frameId
 * @param reference The id of the frame it predicts from.
 * @param arrival When it arrived, in epoch ms; NaN while the stats are shut.
 * @param picture Its count (`PictureCount`), where the pictures are counted.
 * @returns True when handled there, false to fall back to main-thread decode.
 */
function feedWorkerDecoder(isKey: boolean, dataBuf: ArrayBuffer, w: number, h: number, codec: string, frameId: number, reference: number, arrival: number, picture?: number): boolean {
  if (workerDecodeFailed) return false;
  if (!ensureVideoWorker()) return false;
  if (!activateWorkerSinkDisplay()) return false;
  const framed = h264Framing() === 'avcc' && codec.startsWith('avc1');
  if (codec !== workerDecoderCodec || w !== workerDecoderW || h !== workerDecoderH) {
    if (framed && !isKey) { requestKeyframe(); return true; }
    logWorkerDecoderConfig(codec, w, h);
    const description = framed ? avcDescription(new Uint8Array(dataBuf)) : null;
    try {
      videoWorker!.postMessage({ type: 'decoderConfig', codec: codec, codedWidth: w, codedHeight: h,
                                software: preferSoftwareDecode, description: description });
    } catch (e) { return false; }
    workerDecoderCodec = codec; workerDecoderW = w; workerDecoderH = h;
    if (!isKey) requestKeyframe();
  }
  const data = framed ? annexbToAvcc(new Uint8Array(dataBuf)).buffer : dataBuf;
  try { videoWorker!.postMessage({ type: 'chunk', key: isKey, data: data, timestamp: chunkStamp(), frameId: frameId, reference: reference, at: arrival, picture: picture }, [data]); }
  catch (e) { return false; }
  if (!streamStarted) startStream();
  return true;
}

/** Returns presentation from the main-thread track generator to the canvas; idempotent. */
function deactivateMstg(): void {
  if (!mstgActive) return;
  mstgActive = false;
  mstgConsecutiveDrops = 0;
  mstgRendered = false; sinkRevealGen++;
  if (videoElement) videoElement.style.display = 'none';
  if (canvas) canvas.style.display = '';
  teardownMstgWriter();
}

/**
 * The WebCodecs codec string of the stream a video frame belongs to: read from
 * the frame itself when it is a key frame (the parameter sets every codec here
 * repeats on its key frames), from the geometry otherwise. Every engine uses
 * this: Safari's VideoDecoder errors when the configured profile or level is
 * lower than the stream's real one, and the parsed value always matches the
 * bitstream.
 * @param typeByte The frame's wire type byte.
 * @param payload The frame's payload.
 * @param width
 * @param height
 * @returns
 */
const wireCodecString = (typeByte: number, payload: ArrayBuffer | null, width: number, height: number): string => {
  const keyframe = (payload && wireFrameIsKey(typeByte) && payload.byteLength)
    ? new Uint8Array(payload) : null;
  return codecStringFor(wireCodecName(typeByte), keyframe, width, height, framerate, video_fullcolor, isChromium);
};

/**
 * Picks the canvas `image-rendering`: pixelated for a 1:1 display or when
 * anti-aliasing is off, smoothed whenever the picture is scaled (manual
 * resolution, high-DPR CSS scaling, shared mode). Part of cssText, so the box
 * is re-mirrored to the active sink. A filter change must also be mirrored
 * immediately when no frames are arriving from a static desktop.
 */
const updateCanvasImageRendering = (): void => {
  if (!canvas) return;
  canvasGeomDirty = true;
  if (!antiAliasingEnabled) {
    if (canvas.style.imageRendering !== 'pixelated') {
      console.log("Anti-aliasing disabled by setting. Forcing 'pixelated' rendering.");
      canvas.style.imageRendering = 'pixelated';
      canvas.style.setProperty('image-rendering', 'crisp-edges', '');
    }
    return;
  }
  const dpr = window.devicePixelRatio || 1;
  const box = canvas.getBoundingClientRect();
  const cssWidth = box.width > 0 ? box.width : (Number.parseFloat(canvas.style.width) || 0);
  const cssHeight = box.height > 0 ? box.height : (Number.parseFloat(canvas.style.height) || 0);
  const isOneToOne = !isSharedMode && !window.manual_resolution
    && Math.abs(streamDensity() - dpr) <= 1e-6
    && canvas.width > 0 && canvas.height > 0
    && cssWidth > 0 && cssHeight > 0
    && streamFillsBox(canvas.width, canvas.height, cssWidth, cssHeight, dpr);
  if (!isOneToOne) {
    if (canvas.style.imageRendering !== 'auto') {
      console.log("Smoothing enabled for manual resolution, high-DPR scaling, alignment mismatch, or shared mode.");
      canvas.style.imageRendering = 'auto';
    }
  } else {
    if (canvas.style.imageRendering !== 'pixelated') {
      console.log("Setting canvas rendering to 'pixelated' for 1:1 display.");
      canvas.style.imageRendering = 'pixelated';
      canvas.style.setProperty('image-rendering', 'crisp-edges', '');
    }
  }
};

/**
 * Installs the page's base stylesheet: the video container, its sinks, the
 * overlay input, and the start button. Sink geometry is set by the resolution
 * handlers; an exact-size video can exceed the container and must be clipped
 * there, without clamping its box independently of its centering offsets.
 */
const injectCSS = (): void => {
  const style = document.createElement('style');
  style.textContent = `
body {
  font-family: sans-serif;
  margin: 0;
  padding: 0;
  overflow: hidden;
  background-color: #000;
  color: #fff;
}
#app {
  display: flex;
  flex-direction: column;
  height: calc(var(--vh, 1vh) * 100);
  width: 100%;
}
.video-container {
  flex-grow: 1;
  flex-shrink: 1;
  display: flex;
  flex-direction: column;
  justify-content: center;
  align-items: center;
  height: 100%;
  width: 100%;
  position: relative;
  /* Clipped, not hidden, where the browser knows it: focus and the caret scroll a hidden box too. */
  overflow: hidden;
  overflow: clip;
}
.video-container video,
.video-container canvas,
.video-container #overlayInput {
    position: absolute;
    top: 0;
    left: 0;
    width: 100%;
    height: 100%;
}
.video-container video {
  max-width: none;
  max-height: none;
  object-fit: contain;
  display: none;
}
.video-container #videoCanvas {
    z-index: 2;
    pointer-events: none;
    display: block;
}
.video-container #overlayInput {
    opacity: 0;
    z-index: 3;
    caret-color: transparent;
    background-color: transparent;
    color: transparent;
    pointer-events: auto;
    -webkit-user-select: none;
    border: none;
    outline: none;
    padding: 0;
    margin: 0;
}
.video-container #playButton {
  position: absolute;
  top: 50%;
  left: 50%;
  transform: translate(-50%, -50%);
  z-index: 10;
}
.hidden {
  display: none !important;
}
.video-container .status-bar {
  position: absolute;
  bottom: 0;
  left: 0;
  width: 100%;
  padding: 5px;
  background-color: rgba(0, 0, 0, 0.7);
  color: #fff;
  text-align: center;
  z-index: 5;
}
#playButton {
  padding: 15px 30px;
  font-size: 1.5em;
  cursor: pointer;
  background-color: rgba(0, 0, 0, 0.5);
  color: white;
  border: 1px solid rgba(255, 255, 255, 0.3);
  border-radius: 3px;
  backdrop-filter: blur(5px);
}
.video-container.shared-user-mode #overlayInput {
  cursor: default !important;
}
  `;
  document.head.appendChild(style);
};

/**
 * Settles whether full color is on the table for this engine, before the
 * first SETTINGS payload is built.
 *
 * An engine whose decoder has no 4:4:4 profile cannot show a full-color
 * stream at all -- every stripe is refused and nothing paints -- so the
 * setting is turned off rather than asked for. It is written to storage, not
 * merely dropped from one payload: every payload is built from storage, and
 * the dashboards read the same keys, so the toggle shows what the stream is.
 * The decoder is only asked where full color is on, since the session waits
 * here to start and the answer settles nothing for a stream not asking for it.
 */
async function settleFullColorSupport(): Promise<void> {
    // Every 4:4:4 profile is asked now, so a later ladder step can read the answers.
    for (const c of ['h264', 'h265', 'vp9']) void canDecodeFullColor(c);
    const codec = codecOfEncoder(currentEncoderMode);
    if (!codecCarriesFullColor(codec)) return;
    if (await canDecodeFullColor(codec)) return;
    if (!getBoolParam('video_fullcolor', false)) return;
    console.warn(`[Selkies] full color (4:4:4) is off: this browser decodes ${codec} 4:2:0 only.`);
    video_fullcolor = false;
    setBoolParam('video_fullcolor', false);
}

/** Whether the server holds full color: a locked `video_fullcolor`. */
let fullColorLocked = false;

/**
 * Turns a full color the server announced off again where this engine cannot
 * decode the codec's 4:4:4, so the stream comes back 4:2:0 on the same codec
 * rather than stepping to a codec it does decode. A locked setting cannot be
 * turned off and is left to the refusal ladder.
 * @param reason Logged with the settings update.
 * @returns Whether full color was turned off.
 */
async function declineUndecodableFullColor(reason: string): Promise<boolean> {
    if (!video_fullcolor || fullColorLocked || isSharedMode) return false;
    const codec = codecOfEncoder(currentEncoderMode);
    // A codec this server encodes 4:2:0 whatever is asked gives the setting nothing to decline.
    if (!codecCarriesFullColor(codec) || serverFullColor(codec) === false || await canDecodeFullColor(codec)) return false;
    if (!video_fullcolor) return false;
    console.warn(`[Selkies] full color (4:4:4) is off: this browser decodes ${codec} 4:2:0 only.`);
    video_fullcolor = false;
    setBoolParam('video_fullcolor', false);
    clearObservedDecodeFacts();
    syncDecodePaceForStream(currentDecodePaceStream());
    sendFullSettingsUpdateToServer(reason);
    return true;
}

/**
 * Settles whether 10-bit is on the table for this engine, before the first
 * SETTINGS payload is built, as `settleFullColorSupport` does for full color:
 * an engine that shows no 10-bit picture of the codec has the setting turned
 * off in storage rather than asked for. The decode is only waited on where
 * 10-bit is on.
 */
async function settleTenBitSupport(): Promise<void> {
    const codec = codecOfEncoder(currentEncoderMode);
    if (!codecCarriesTenBit(codec) || !getBoolParam('video_10bit', false)) return;
    // The server has said nothing yet, so both chroma formats the stream may take are asked.
    if (await canDecodeTenBit(codec, false)
        && (!video_fullcolor || !codecCarriesFullColor(codec) || await canDecodeTenBit(codec, true))) return;
    console.warn(`[Selkies] 10-bit is off: this browser shows no 10-bit ${codec} picture.`);
    video_10bit = false;
    setBoolParam('video_10bit', false);
}

/** Whether the server holds 10-bit: a locked `video_10bit`. */
let tenBitLocked = false;

/**
 * The 10-bit stream `encoder` would run on this server with the settings in
 * effect (`tenBitStream`), or `null` where it would stream 8 bits or the server
 * has not said.
 * @param [encoder] The encoder; the current one by default.
 * @returns
 */
function serverTenBit(encoder: string = currentEncoderMode): {fullcolor: boolean, software: boolean} | null {
    return tenBitStream(encoder, encoderBackends, use_cpu, video_fullcolor);
}

/**
 * Turns a 10-bit the server announced, or the stream carries, off again where
 * this engine shows no 10-bit picture of the codec, so the stream comes back at
 * 8 bits on the same codec. A locked setting cannot be turned off and is left
 * to the refusal ladder.
 * @param reason Logged with the settings update.
 * @returns Whether 10-bit was turned off.
 */
async function declineUndecodableTenBit(reason: string): Promise<boolean> {
    if (!video_10bit || tenBitLocked || isSharedMode) return false;
    const codec = codecOfEncoder(currentEncoderMode);
    const stream = serverTenBit();
    // A stream this server runs at 8 bits whatever is asked gives the setting nothing to decline.
    if (!codecCarriesTenBit(codec) || !stream || await canDecodeTenBit(codec, stream.fullcolor)) return false;
    if (!video_10bit) return false;
    console.warn(`[Selkies] 10-bit is off: this browser shows no 10-bit ${codec} picture.`);
    video_10bit = false;
    setBoolParam('video_10bit', false);
    tenBitDeclinedAt = performance.now();
    clearObservedDecodeFacts();
    syncDecodePaceForStream(currentDecodePaceStream());
    sendFullSettingsUpdateToServer(reason);
    return true;
}

/** When `declineUndecodableTenBit` turned 10-bit off. */
let tenBitDeclinedAt = Number.NEGATIVE_INFINITY;
/** Whether `answerTenBitDecodeError` answered an error while the worker decoder sat disqualified. */
let tenBitHeldWorker = false;

/** Whether a refused codec string names a 4:4:4 profile. */
const isFullColorProfile = (label: string): boolean => /^(avc1\.F4|hev1\.4\.|vp09\.01)/i.test(label);

/**
 * Whether a decoder's codec string names more than 8 bits: AV1 and VP9 by
 * their depth, H.265 Main 10 and H.264 High 10 by their profile. The 4:4:4
 * profiles carry either depth and read as 8 bits here.
 */
const isTenBitProfile = (label: string): boolean =>
    /^(av01\.\d\.\d\d[MH]\.1[02]|vp09\.\d\d\.\d\d\.1[02]|hev1\.2\.|avc1\.6E)/i.test(label);

/**
 * Answers a decode error of a 10-bit stream where this engine shows no 10-bit
 * picture of its codec by turning 10-bit off, as a refused configuration is
 * answered (`answerRefusedCodec`). No decoder cures that, so the software
 * retry is not taken: it would cure nothing and leave the tab decoding in
 * software once the stream is back at 8 bits. An error while the decode probe
 * has yet to answer waits on it, and the 10-bit stream still in flight once
 * 10-bit is off is let go for as long as a software switch's settle. A server
 * that holds 10-bit, or announced no backends to say the stream runs at 10
 * bits, leaves the error to the ladder.
 * @returns Whether the error is answered.
 */
function answerTenBitDecodeError(): boolean {
    if (tenBitLocked || isSharedMode) return false;
    const decoding = (decodeInWorker && !workerDecodeFailed ? workerKeyframeCodec : pageDecode.config && pageDecode.config.codec) || '';
    if (!isTenBitProfile(decoding)) return false;
    const codec = codecOfEncoder(currentEncoderMode);
    const stream = serverTenBit();
    if (tenBitDecoded(codec, !!(stream && stream.fullcolor)) === true) return false;
    if (video_10bit) {
        if (!stream) return false;
        void declineUndecodableTenBit(`no 10-bit picture of ${decoding}`);
    } else if (performance.now() - tenBitDeclinedAt >= SOFTWARE_DECODE_SETTLE_MS) {
        return false;
    }
    tenBitHeldWorker = tenBitHeldWorker || workerDecodeFailed;
    return true;
}

/**
 * Gives a worker decoder the refused 10-bit stream disqualified its turn back
 * once the server says it streams 8 bits, as the software retry's restart
 * would have: the server announces its settings after it restarts the
 * stream, so what follows is the 8-bit one.
 */
function returnTenBitWorker(): void {
    if (!tenBitHeldWorker || video_10bit) return;
    tenBitHeldWorker = false;
    if (workerDecodeFailed) restartDecodersForAcceleration();
}

/**
 * The codec-refusal ladder: rungs taken, the encoder asked for and not yet
 * confirmed, and whether a refusal has anywhere left to go.
 */
let codecRefusalPending: string | null = null;
let codecRefusalUnanswerable = false;
/** The encoder and full color an unanswerable refusal was reached under, and the codec refused; the notice stands while the server announces the same. */
let codecRefusalHeld: { encoder: string; fullcolor: boolean; codec: string; } | null = null;
/** Whether the server holds the encoder: a locked setting, or a step it answered with another value. */
let encoderLocked = false;
/** The encoders the server allows, in its order, when it restricts them. */
let encoderAllowed: string[] | null = null;
/** The backend of each codec on the server, `{codec: {hardware, software, fullcolor, ten_bit}}`, once it has probed. */
let encoderBackends: EncoderBackends | null = null;

/**
 * Whether a full-color session on `codec` streams 4:4:4 from this server: the `fullcolor` of
 * its backend on the side in effect, the engine's unless `use_cpu` or it has none, and the
 * software encoder's where a VA-API engine lacks the 4:4:4, which it refuses rather than
 * streaming 4:2:0; `null` while the server has not said.
 * @param codec The codec name.
 * @returns
 */
function serverFullColor(codec: string): boolean | null {
    const entry = encoderBackends && encoderBackends[codec];
    if (!entry || !entry.fullcolor) return null;
    const software = use_cpu || !entry.hardware
        || (entry.hardware === 'vaapi' && entry.fullcolor.hardware === false && entry.fullcolor.software === true);
    const answer = entry.fullcolor[software ? 'software' : 'hardware'];
    return typeof answer === 'boolean' ? answer : null;
}
/** The codecs this engine refused in this session. */
const refusedCodecs = new Set();

/**
 * The rungs a refusal walks when the server does not restrict the encoder: the full-frame
 * video codecs by the measured time per frame of their software encoders (x264, SVT-AV1,
 * libvpx VP8, x265, libvpx VP9), then JPEG, whose stripes need no `VideoDecoder`, last of
 * all. `nextRung` lifts the codecs the server encodes in hardware above the ones it encodes
 * in software, in `HARDWARE_ORDER`. The server walks the same orders, its `ENCODER_LADDER`
 * and `HARDWARE_LADDER`, for the menu's replacement pick and the WebRTC offer.
 */
const LADDER_ORDER = ['h264enc', 'av1enc', 'vp8enc', 'h265enc', 'vp9enc', 'jpeg'];
/** The full-frame codecs by compression efficiency: the order the server's hardware codecs are asked for in. */
const HARDWARE_ORDER = ['av1enc', 'h265enc', 'vp9enc', 'h264enc', 'vp8enc'];

/**
 * The next encoder a refusal steps to: the first of `LADDER_ORDER`, among
 * those the server allows, whose codec this engine has not refused and
 * decodes, and whose 4:4:4 it decodes where the server holds full color on
 * and the codec carries it; JPEG is the last rung, and the only one when
 * nothing else is left.
 * @param [refused] The codec just refused.
 * @param [leaving] The encoder stepped off: the current one, or a
 *     pick being answered, for which the stream already playing is a rung.
 * @returns The encoder, or `null` when nothing is left.
 */
function nextRung(refused?: string, leaving: string = currentEncoderMode): string | null {
    if (refused) refusedCodecs.add(refused);
    const allowed = Array.isArray(encoderAllowed) && encoderAllowed.length ? encoderAllowed : LADDER_ORDER;
    const rungs = LADDER_ORDER.filter((e: string): boolean => allowed.includes(e));
    // A codec the server has an engine for costs it no CPU, so it is asked for before the ones
    // it would encode in software, the most efficient first; JPEG keeps its place at the end.
    const accelerated = (enc: string): boolean => isVideoEncoder(enc)
        && !!(encoderBackends && (encoderBackends[codecOfEncoder(enc)] || {}).hardware);
    const hardware = HARDWARE_ORDER.filter((e: string): boolean => rungs.includes(e) && accelerated(e));
    for (const enc of [...hardware, ...rungs.filter((e: string): boolean => !accelerated(e))]) {
        if (enc === leaving) continue;
        if (enc === 'jpeg') return enc;
        const codec = codecOfEncoder(enc);
        if (refusedCodecs.has(codec) || !canDecodeEncoder(enc)) continue;
        if (fullColorLocked && video_fullcolor && codecCarriesFullColor(codec) && serverFullColor(codec) !== false
            && fullColorDecoded(codec) === false) continue;
        if (tenBitLocked && video_10bit && codecCarriesTenBit(codec)) {
            const stream = serverTenBit(enc);
            if (stream && tenBitDecoded(codec, stream.fullcolor) === false) continue;
        }
        return enc;
    }
    return null;
}

/** The encoder a pick this engine cannot decode falls back to: the ladder's first rung past it. */
const fallbackEncoder = (pick: string): string => nextRung(codecOfEncoder(pick), pick) || 'jpeg';

/**
 * Answers a stream this engine will not decode, and reports it.
 *
 * `label` is what was refused: the codec string read from a key frame, which
 * is what the server really sends rather than what the settings say (a
 * `video_fullcolor` the server holds locked arrives as 4:4:4 in the bitstream
 * and as nothing at all in the settings echo), or the encoder the server
 * announced when its codec fails the decoder probe.
 *
 * A client that owns the encoder steps down the ladder `nextRung` walks:
 * every video codec it decodes before JPEG. The step stays pending until the
 * server confirms it, by its settings echo or by the new stream's first
 * frame; refusals in the meantime are the old stream still in flight. A
 * server that holds the encoder, and a shared viewer, which owns none of the
 * stream's settings, are told once.
 * @param label The refused codec string or encoder.
 * @param codec The refused stream's codec name.
 */
function answerRefusedCodec(label: string, codec: string): void {
    if (codecRefusalUnanswerable || codecRefusalPending) return;
    // A refusal under 10-bit is answered by turning 10-bit off first, which keeps
    // the codec and its chroma, where this engine shows no 10-bit picture of it.
    if (video_10bit && !tenBitLocked && !isSharedMode && codecCarriesTenBit(codec)) {
        void declineUndecodableTenBit(`no decoder for ${label}`).then((declined: boolean): void => {
            if (!declined) answerRefusedFormat(label, codec);
        });
        return;
    }
    answerRefusedFormat(label, codec);
}

/**
 * `answerRefusedCodec` once 10-bit is not the answer.
 * @param label The refused codec string or encoder.
 * @param codec The refused stream's codec name.
 */
function answerRefusedFormat(label: string, codec: string): void {
    if (codecRefusalUnanswerable || codecRefusalPending) return;
    // A refused 4:4:4 profile is answered by turning full color off, which
    // keeps the codec, unless the server holds it: then the ladder answers.
    // Once it is off, a refusal is the 4:4:4 stream still in flight.
    if (isFullColorProfile(label) && !fullColorLocked && !isSharedMode) {
        if (!video_fullcolor) return;
        void declineUndecodableFullColor(`no decoder for ${label}`).then((declined: boolean): void => {
            if (!declined) stepRefusalLadder(label, codec);
        });
        return;
    }
    stepRefusalLadder(label, codec);
}

/**
 * The ladder step behind `answerRefusedCodec`, once full color is not the answer.
 * @param label The refused codec string or encoder.
 * @param codec The refused stream's codec name.
 */
function stepRefusalLadder(label: string, codec: string): void {
    if (codecRefusalUnanswerable || codecRefusalPending) return;
    const next = (!isSharedMode && !encoderLocked && currentEncoderMode !== 'jpeg') ? nextRung(codec) : null;
    if (next) {
        codecRefusalPending = next;
        console.warn(`This browser has no decoder for ${label}; switching to the ${next} encoder.`);
        currentEncoderMode = next;
        clearObservedDecodeFacts();
        syncDecodePaceForStream(currentDecodePaceStream());
        storeFallbackEncoder(next, `no decoder for ${label}`);
        // The worker takes the next stream from its first frame, whatever the
        // refused one did to it; the refused stream's stragglers it drops.
        workerDecodeFailed = false;
        workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
        workerKeyframeCodec = null;
        updateVideoDivert();
        sendFullSettingsUpdateToServer(`no decoder for ${label}`);
        return;
    }
    codecRefusalUnanswerable = true;
    codecRefusalHeld = { encoder: currentEncoderMode, fullcolor: video_fullcolor, codec };
    console.error(`This session streams ${label}, which this browser cannot decode.`);
    showCodecRefusal();
}

/** Shows the notice of an unanswerable refusal, once no machine's picture is away. */
function showCodecRefusal(): void {
    if (!statusDisplayElement || !codecRefusalHeld || machineTrouble) return;
    statusDisplayElement.textContent = `Error: This session streams ${displayLabel(codecRefusalHeld.codec)} video, which this browser cannot decode.`;
    statusDisplayElement.classList.remove('hidden');
}

/**
 * Takes the server's word on the encoder: what it streams, whether it holds
 * the setting, and whether the ladder's pending step landed. An encoder whose
 * codec fails the decoder probe goes to the ladder; an announcement that
 * changes what an unanswerable refusal was reached under clears the notice,
 * one that repeats it leaves the notice standing.
 * @param encoder The announced encoder.
 * @param [entry] Its settings entry.
 */
function settleServerEncoder(encoder: string, entry?: ServerSettingEntry | null): void {
    encoderLocked = !!(entry && (entry.locked || (Array.isArray(entry.allowed) && entry.allowed.length === 1)));
    encoderAllowed = entry && Array.isArray(entry.allowed) ? entry.allowed.slice() : null;
    if (codecRefusalPending) {
        // Answered with another value: the server keeps the encoder.
        if (encoder !== codecRefusalPending) encoderLocked = true;
        codecRefusalPending = null;
    }
    if (!canDecodeEncoder(encoder)) { answerRefusedCodec(encoder, codecOfEncoder(encoder)); return; }
    // An announcement ahead of the probe's answer passed on none: asked again once it is in.
    void decoderSupportReady.then((): void => {
        if (encoder === currentEncoderMode && !canDecodeEncoder(encoder)) answerRefusedCodec(encoder, codecOfEncoder(encoder));
    });
    if (codecRefusalUnanswerable
        && (encoder !== codecRefusalHeld!.encoder || video_fullcolor !== codecRefusalHeld!.fullcolor)) {
        endCodecRefusal();
    }
}

/**
 * Ends an unanswerable refusal and its notice: the server streams something
 * else now, or this page decoded a picture of the stream after all.
 */
function endCodecRefusal(): void {
    codecRefusalUnanswerable = false;
    if (statusDisplayElement && !machineTrouble) statusDisplayElement.classList.add('hidden');
}

/**
 * Sends the full `SETTINGS,{json}` payload; never from a shared viewer, and not
 * before this connection's initial payload (`initialSettingsSent`), which is
 * built from the same state when it goes: sent earlier, a change would be the
 * first settings the server sees and start the stream on settings the session
 * is still settling, such as full color while the decoder probe is out.
 * @param reason Logged with the send.
 * @param [picked] The settings its user just picked, which a page
 *     beside a display's owner changes the display by; what a page changes on
 *     its own leaves it to the owner.
 */
function sendFullSettingsUpdateToServer(reason: string, picked: string[] | null = null): void {
    if (isSharedMode || !initialSettingsSent) return;
    if (websocket && websocket.readyState === WebSocket.OPEN) {
        const settingsToSend = getCurrentSettingsPayload();
        if (picked && picked.length > 0) settingsToSend.picked = picked;
        const settingsJson = JSON.stringify(settingsToSend);
        const message = `SETTINGS,${settingsJson}`;
        websocket.send(message);
        console.log(`[websockets] Sent full settings update. Reason: ${reason}`);
    } else {
        console.warn(`[websockets] Cannot send full settings update. Reason: ${reason}. WebSocket not open.`);
    }
}

/**
 * Re-reads the per-display settings from storage after this page switches
 * displays on the same socket, so the new display starts with its own stored
 * picks (or fresh defaults) instead of keeping the old display's runtime values.
 * What another tab held in place of the picks there gives way to them, as it
 * does on a load.
 */
function reloadDisplayScopedSettings(): void {
  restoreHeldPicks(prefixedStorageKey, storageAppName);
  framerate = getFloatParam('framerate', 60);
  video_crf = getIntParam('video_crf', 25);
  video_fullcolor = getBoolParam('video_fullcolor', false);
  video_10bit = getBoolParam('video_10bit', false);
  video_streaming_mode = getBoolParam('video_streaming_mode', false);
  jpeg_quality = getIntParam('jpeg_quality', 60);
  paint_over_jpeg_quality = getIntParam('paint_over_jpeg_quality', 90);
  use_cpu = getBoolParam('use_cpu', false);
  cpu_encode_threading = getBoolParam('cpu_encode_threading', true);
  video_paintover_crf = getIntParam('video_paintover_crf', 18);
  video_paintover_burst_frames = getIntParam('video_paintover_burst_frames', 5);
  use_paint_over_quality = getBoolParam('use_paint_over_quality', true);
  currentEncoderMode = getStringParam('encoder', 'h264enc');
  scaleLocallyManual = getBoolParam('scaleLocallyManual', true);
  window.manual_resolution = getBoolParam('manual_resolution', false);
  useCssScaling = getBoolParam('useCssScaling', false);
  rateControlMode = getStringParam('rate_control_mode', 'cbr');
  videoBitrate = getIntParam('video_bitrate', 8000);
  use_browser_cursors = getBoolParam('use_browser_cursors', true);
  force_aligned_resolution = getBoolParam('force_aligned_resolution', false);
  manual_width = getIntParam('manual_width', null);
  manual_height = getIntParam('manual_height', null);
  scalingDPI = getStringParam('scaling_dpi', null) === null
    ? autoDeriveDpi()
    : getIntParam('scaling_dpi', 96);
}

/** The display the dashboards know the page to stream. */
let announcedDisplay = displayId;

/**
 * Tells the dashboards that the page streams another display, once.
 * @param switched The display the server names, which counts where it is the one the page asked for last.
 */
function announceDisplay(switched: string | undefined): void {
  if (isSharedMode || switched !== displayId || switched === announcedDisplay) return;
  announcedDisplay = displayId;
  window.postMessage({ type: 'displayChanged', displayId }, window.location.origin);
}

/**
 * Switches this page's stream to another display on the live session socket,
 * without navigating or adding a display keyword to the URL. The socket keeps
 * its connection; the server moves its display seat, rebuilds the desktop
 * layout, and streams the new display from its next keyframe. Only the
 * displays of a host's own monitors change hands so: elsewhere the server
 * gives a second display to a page of its own, and this one keeps what it has.
 * @param target The display to render.
 * @param position The second display's placement, where asked for.
 */
function switchDisplayInPlace(target: string, position?: string): void {
  if (isSharedMode || clientRole === 'viewer' || target === displayId || !isDisplayId(target)) return;
  if (lastServerSettings?.server_os?.value !== 'windows') return;
  if (target !== 'primary' && lastServerSettings.second_screen?.value === false) return;
  if (!initialSettingsSent || !websocket || websocket.readyState !== WebSocket.OPEN) {
    console.warn('[websockets] Cannot switch display: the session socket is not open yet.');
    return;
  }
  const previous = displayId;
  displayId = target;
  sameWindowSecondary = target !== 'primary';
  if (target !== 'primary') {
    displayPosition = position && ['left', 'right', 'up', 'down', 'duplicate'].includes(position)
      ? position : 'right';
  } else {
    displayPosition = 'right';
  }
  rememberSelectedDisplay(displayId);
  // A page opened with a display keyword or query clears it in place; a clean
  // URL never gains one, and a stored selection carries the switch across reloads.
  const fragment = urlFragmentKeyword();
  if (/^#display\d+/.test(fragment) || new URLSearchParams(window.location.search).has('display')) {
    const { token } = readUrlFragment();
    try {
      const url = new URL(window.location.href);
      url.searchParams.delete('display');
      if (/^#display\d+/.test(fragment)) url.hash = token ? `token=${encodeURIComponent(token)}` : '';
      window.history.replaceState(window.history.state, '', url.href);
    } catch (e) { /* history unavailable */ }
  }
  reloadDisplayScopedSettings();
  performServerInitiatedVideoReset(`display switch '${previous}' -> '${displayId}'`);
  const videoContainer = document.querySelector('.video-container');
  videoContainer?.classList.add('display-switching');
  setTimeout((): void => videoContainer?.classList.remove('display-switching'), 1500);
  if (window.webrtcInput) {
    window.webrtcInput.displayId = displayId;
    window.webrtcInput.setDisplayLayouts(latestDisplayLayouts, displayId);
  }
  if (displayId !== 'primary') {
    if (isAudioPipelineActive) {
      audioPausedForSecondary = true;
      isAudioPipelineActive = false;
      window.postMessage({ type: 'pipelineStatusUpdate', audio: false }, window.location.origin);
      if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: false } });
      if (websocket.setAudioActive) websocket.setAudioActive(false);
    }
  } else if (audioPausedForSecondary && audioEnabled && !workersBlocked()) {
    audioPausedForSecondary = false;
    isAudioPipelineActive = true;
    window.postMessage({ type: 'pipelineStatusUpdate', audio: true }, window.location.origin);
    if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: true } });
    if (websocket.setAudioActive) websocket.setAudioActive(true);
    resumeAudioForPrimaryDisplay?.();
  } else if (audioPausedForSecondary) {
    audioPausedForSecondary = false;
  }
  sendFullSettingsUpdateToServer(`display switched to '${displayId}'`);
  applyEffectiveCursorSetting();
  followStreamDensity();
  console.log(`[websockets] Display switched from '${previous}' to '${displayId}'.`);
}

// The desktop follows the page's color scheme as it changes (lib/color-scheme.ts).
onColorSchemeChange((scheme: string): void => {
    sendFullSettingsUpdateToServer(`color scheme ${scheme}`);
});

// The late keyboard layout hint; the session state it checks lives in this closure.
void keyboardLayoutProbe.then((layout: string | null): void => {
    if (layout) sendFullSettingsUpdateToServer('keyboard layout');
});

/**
 * This page's remote pixels per CSS pixel, reported so a neighboring display
 * can scale a cross-display drag's travel over this one and stream at this
 * page's density (lib/stream-density.ts).
 * @param dpr The density the resolution request was built with.
 * @returns
 */
function currentDisplayScale(dpr: number): number {
    const canvas = elementByTag('videoCanvas', 'canvas');
    let css = null;
    for (const id of ['videoCanvas', 'videoStream', 'videoWorkerCanvas']) {
        const el = document.getElementById(id);
        const r = el && el.getBoundingClientRect ? el.getBoundingClientRect() : null;
        if (r && r.width > 0) { css = [r.width, r.height]; break; }
    }
    const realized = (latestDisplayLayouts || {})[displayId];
    return publishedScale({
        stream: canvas && canvas.width > 0 ? [canvas.width, canvas.height] : null,
        css,
        realized: realized ? [realized.w, realized.h] : null,
        density: dpr,
    });
}

/**
 * The frame rate this page asks the server for: the stored choice, or the
 * display's own refresh where that is chosen or nothing is
 * (lib/display-refresh.ts); null asks for nothing.
 * @returns
 */
function requestedStreamFramerate(): number | null {
    return requestedFramerate(window.localStorage.getItem(prefixedStorageKey('framerate')),
        displayRefresh ? displayRefresh.rate() : null, framerateSpan);
}

/**
 * Asks the server for the rate `requestedStreamFramerate` names where it moved:
 * the display measured or remeasured, or the server's span arrived.
 * @param reason
 */
function followDisplayFramerate(reason: string): void {
    const rate = requestedStreamFramerate();
    if (rate === null || rate === framerateAsked) return;
    framerate = rate;
    sendFullSettingsUpdateToServer(reason);
}

/**
 * Builds the SETTINGS payload. Only keys with a stored (user-set) value are
 * included, so the fallbacks here never override server-configured defaults
 * for an untouched setting; `scaling_dpi` is the exception, being
 * client-authoritative (the derived default or the dashboard's pick, sent
 * live so it reaches the running server; the desktop DPI is independent of
 * the resolution). The payload also carries the keyboard layout, the color
 * scheme the desktop is asked to follow (lib/color-scheme.ts), the client
 * geometry or manual resolution, the display identity, the audio-RED
 * capability that makes the server enable Opus redundancy, and
 * `encoderFallback` beside an encoder a fallback chose.
 * @returns
 */
function getCurrentSettingsPayload(): Record<string, unknown> {
    const settingsToSend: Record<string, unknown> = {};
    const dpr = streamDensity();
    reportedStreamDensity = dpr;
    const hasStoredParam = (key: string): boolean => window.localStorage.getItem(prefixedStorageKey(key)) !== null
        && sendsStored(key);
    const storedEntries: [string, () => unknown][] = [
        ['video_crf', (): number | null => getIntParam('video_crf', 25)],
        ['encoder', (): string => getStringParam('encoder', 'h264enc')],
        ['manual_resolution', (): boolean => getBoolParam('manual_resolution', false)],
        ['audio_bitrate', (): number | null => getIntParam('audio_bitrate', 320000)],
        ['audio_codec', (): string => getStringParam('audio_codec', 'opus')],
        ['audio_frame_duration_ms', (): string => getStringParam('audio_frame_duration_ms', '10')],
        ['video_fullcolor', (): boolean => getBoolParam('video_fullcolor', false)],
        ['video_10bit', (): boolean => getBoolParam('video_10bit', false)],
        ['video_streaming_mode', (): boolean => getBoolParam('video_streaming_mode', false)],
        ['jpeg_quality', (): number | null => getIntParam('jpeg_quality', 60)],
        ['paint_over_jpeg_quality', (): number | null => getIntParam('paint_over_jpeg_quality', 90)],
        ['use_cpu', (): boolean => getBoolParam('use_cpu', false)],
        ['cpu_encode_threading', (): boolean => getBoolParam('cpu_encode_threading', true)],
        ['video_paintover_crf', (): number | null => getIntParam('video_paintover_crf', 18)],
        ['video_paintover_burst_frames', (): number | null => getIntParam('video_paintover_burst_frames', 5)],
        ['use_paint_over_quality', (): boolean => getBoolParam('use_paint_over_quality', true)],
        ['video_lossless_still', (): boolean => getBoolParam('video_lossless_still', false)],
        ['enable_binary_clipboard', (): boolean => getBoolParam('enable_binary_clipboard', false)],
        ['rate_control_mode', (): string => getStringParam('rate_control_mode', 'cbr')],
        ['video_bitrate', (): number | null => getIntParam('video_bitrate', 8000)],
        ['force_aligned_resolution', (): boolean => getBoolParam('force_aligned_resolution', false)],
    ];
    for (const [key, read] of storedEntries) {
        if (hasStoredParam(key)) settingsToSend[key] = read();
    }
    if (settingsToSend.encoder !== undefined && encoderIsFallback()) settingsToSend.encoderFallback = true;
    framerateAsked = requestedStreamFramerate();
    if (framerateAsked !== null) settingsToSend['framerate'] = framerateAsked;
    settingsToSend['scaling_dpi'] = effectiveScalingDpi();
    if (detectedKeyboardLayout) {
        settingsToSend['keyboardLayout'] = detectedKeyboardLayout;
    }
    settingsToSend['color_scheme'] = currentColorScheme();
    if (window.manual_resolution && manual_width != null && manual_height != null) {
        settingsToSend['manual_resolution'] = true;
        settingsToSend['manual_width'] = alignResolution(manual_width);
        settingsToSend['manual_height'] = alignResolution(manual_height);
    } else {
        const videoContainer = document.querySelector('.video-container');
        const rect = videoContainer ? videoContainer.getBoundingClientRect() : { width: window.innerWidth, height: window.innerHeight };
        settingsToSend['manual_resolution'] = false;
        
        const [initW, initH] = floorRequest(
          capStreamSize(Math.floor(rect.width * dpr + 1e-9), Math.floor(rect.height * dpr + 1e-9))
            .map(alignResolution),
        );

        settingsToSend['initialClientWidth'] = initW;
        settingsToSend['initialClientHeight'] = initH;
    }
    settingsToSend['useCssScaling'] = useCssScaling;
    settingsToSend['displayId'] = displayId;
    settingsToSend['tabId'] = pageTabId();
    const ccStart = recalledCcStart(displayId);
    if (ccStart !== null) settingsToSend['ccStartKbps'] = ccStart;
    settingsToSend['displayScale'] = currentDisplayScale(dpr);
    if (displayId !== 'primary') {
        settingsToSend['displayPosition'] = displayPosition;
    }
    settingsToSend['audioRedundancy'] = true;
    return settingsToSend;
}

/**
 * Sends `r,WxH,displayId` with the aligned, DPR-scaled stream resolution,
 * scaled down on both sides together where one exceeds the 4080 cap, or in
 * auto mode up to the operator's floor on the shorter side (`floorRequest`);
 * blocked in shared mode, where the viewer follows the controller.
 * @param width CSS pixels, or the exact size in manual mode.
 * @param height
 */
function sendResolutionToServer(width: number, height: number): void {
  if (isSharedMode) {
    console.log("Shared mode: Resolution sending to server is blocked.");
    return;
  }

  let realWidth, realHeight;
  let dprUsed = 1;
  let rawWidth, rawHeight;

  if (window.manual_resolution) {
    rawWidth = Math.floor(width + 1e-9);
    rawHeight = Math.floor(height + 1e-9);
  } else {
    dprUsed = streamDensity();
    appliedStreamDensity = dprUsed;
    if (window.webrtcInput && window.webrtcInput.setStreamDensity) {
      window.webrtcInput.setStreamDensity(dprUsed);
    }
    rawWidth = Math.floor(width * dprUsed + 1e-9);
    rawHeight = Math.floor(height * dprUsed + 1e-9);
    // A request at a density the last SETTINGS did not report: the layout
    // carries the reported scale to the other pages, so it is sent again.
    if (reportedStreamDensity > 0 && Math.abs(dprUsed - reportedStreamDensity) > 1e-6) {
      setTimeout((): void => sendFullSettingsUpdateToServer('stream density'), 0);
    }
  }

  // A capped request no longer equals the CSS size times the density, so the
  // realized size counts as a divergence for it.
  const capped = rawWidth > STREAM_SIDE_CAP || rawHeight > STREAM_SIDE_CAP;
  if (capped) {
    [realWidth, realHeight] = capStreamSize(rawWidth, rawHeight).map(alignResolution);
  } else {
    realWidth = alignResolution(rawWidth);
    realHeight = alignResolution(rawHeight);
    if (!window.manual_resolution) {
      [realWidth, realHeight] = floorRequest([realWidth, realHeight]);
    }
  }
  lastRequestedStreamRes = (window.manual_resolution || capped) ? null : [realWidth, realHeight, width, height];

  const resString = `${realWidth}x${realHeight}`;
  console.log(`Sending resolution to server: ${resString}, DisplayID: ${displayId}, Manual Mode: ${window.manual_resolution}, Pixel Ratio Used: ${dprUsed}, useCssScaling: ${useCssScaling}`);

  if (websocket && websocket.readyState === WebSocket.OPEN) {
    websocket.send(`r,${resString},${displayId}`);
    if (requestedStreamWidth !== realWidth || requestedStreamHeight !== realHeight) {
      expectStreamSize(realWidth, realHeight);
    }
  } else {
    console.warn("Cannot send resolution via WebSocket: Connection not open.");
  }
}

/**
 * Mirrors the canvas box onto the active video sink right after a canvas-style
 * writer rewrote it. The present paths do the same, but only when frames flow:
 * on a static remote a resize would otherwise leave the stale canvas covering
 * the live sink until the next decoded frame. A sink that has proven it
 * renders gets the geometry and hides the canvas immediately; during warm-up
 * nothing changes. Covers all three sinks (main-thread and worker generators
 * drive the `<video>`, the OffscreenCanvas worker drives `videoWorkerCanvas`).
 */
function syncSinkToCanvasStyle(): void {
  if (!canvas) return;
  let target = null, rendered = false, isMstg = false;
  if (mstgActive && videoElement) {
    target = videoElement;
    rendered = mstgRendered;
    isMstg = true;
  } else if (videoWorkerActive) {
    target = (videoWorkerMode === 'vtg') ? videoElement : videoWorkerCanvas;
    rendered = videoWorkerRendered;
  }
  if (!target) return;
  const geom = canvas.style.cssText;
  target.style.cssText = geom;
  target.style.display = 'block';
  target.style.objectFit = 'fill';
  if (isMstg) mstgLastGeom = geom; else videoWorkerLastGeom = geom;
  canvasGeomDirty = false;
  if (rendered) canvas.style.display = 'none';
}

/**
 * Sizes the canvas for a manual resolution: the backing buffer at the target
 * size (DPR-scaled unless CSS scaling, shared mode, or manual mode pin it to
 * 1), the CSS box either scaled to fit the container or exact and centered.
 * Exact is one stream pixel per device pixel, independent of the HiDPI flag,
 * which a manual resolution does not read. The overlay input follows the box
 * and the input handler is told to resize.
 * The per-row JPEG stripe ids, keyed by row offset, are reset because a
 * geometry change invalidates them.
 * @param targetWidth
 * @param targetHeight
 * @param scaleToFit
 */
function applyManualCanvasStyle(targetWidth: number, targetHeight: number, scaleToFit: boolean): void {
  if (!canvas || !canvas.parentElement) {
    console.error("Cannot apply manual canvas style: Canvas or parent container not found.");
    return;
  }
  if (targetWidth <=0 || targetHeight <=0) {
    console.warn(`Cannot apply manual canvas style: Invalid target dimensions ${targetWidth}x${targetHeight}`);
    return;
  }
  const dpr = (isSharedMode || window.manual_resolution) ? 1 : streamDensity();
  const internalBufferWidth = alignResolution(targetWidth * dpr);
  const internalBufferHeight = alignResolution(targetHeight * dpr);
  if (internalBufferWidth <= 0 || internalBufferHeight <= 0) {
    console.warn(`Cannot apply manual canvas style: Aligned dimensions ${internalBufferWidth}x${internalBufferHeight} are invalid for ${targetWidth}x${targetHeight}`);
    return;
  }
  canvasGeomDirty = true;
  lastDrawnJpegStripe = {};

  if (canvas.width !== internalBufferWidth || canvas.height !== internalBufferHeight) {
    canvas.width = internalBufferWidth;
    canvas.height = internalBufferHeight;
    console.log(`Canvas internal buffer set to: ${internalBufferWidth}x${internalBufferHeight}`);
    syncWireGeom();
  }
  const container = canvas.parentElement;
  const containerWidth = container.clientWidth;
  const containerHeight = container.clientHeight;

  let cssWidthStr, cssHeightStr, topStr, leftStr;

  if (scaleToFit) {
    const logicalAspectRatio = internalBufferWidth / internalBufferHeight;
    const containerAspectRatio = containerWidth / containerHeight;
    let cssWidth, cssHeight;
    if (logicalAspectRatio > containerAspectRatio) {
      cssWidth = containerWidth;
      cssHeight = containerWidth / logicalAspectRatio;
    } else {
      cssHeight = containerHeight;
      cssWidth = containerHeight * logicalAspectRatio;
    }
    const topOffset = (containerHeight - cssHeight) / 2;
    const leftOffset = (containerWidth - cssWidth) / 2;

    cssWidthStr = `${cssWidth}px`;
    cssHeightStr = `${cssHeight}px`;
    topStr = `${topOffset}px`;
    leftStr = `${leftOffset}px`;

    canvas.style.position = 'absolute';
    canvas.style.width = cssWidthStr;
    canvas.style.height = cssHeightStr;
    canvas.style.top = topStr;
    canvas.style.left = leftStr;
    canvas.style.objectFit = 'contain';
    console.log(`Applied manual style (Scaled): CSS ${cssWidth.toFixed(2)}x${cssHeight.toFixed(2)}, Buffer ${internalBufferWidth}x${internalBufferHeight}, Pos ${leftOffset.toFixed(2)},${topOffset.toFixed(2)}`);
  } else {
    const pixelsPerCss = window.devicePixelRatio || 1;
    const cssWidth = internalBufferWidth / pixelsPerCss;
    const cssHeight = internalBufferHeight / pixelsPerCss;
    cssWidthStr = `${cssWidth}px`;
    cssHeightStr = `${cssHeight}px`;
    const topOffset = centeredOffset(containerHeight, cssHeight, pixelsPerCss);
    const leftOffset = centeredOffset(containerWidth, cssWidth, pixelsPerCss);
    topStr = `${topOffset}px`;
    leftStr = `${leftOffset}px`;

    canvas.style.position = 'absolute';
    canvas.style.width = cssWidthStr;
    canvas.style.height = cssHeightStr;
    canvas.style.top = topStr;
    canvas.style.left = leftStr;
    canvas.style.objectFit = 'fill';
    console.log(`Applied manual style (Exact): CSS ${cssWidth.toFixed(2)}x${cssHeight.toFixed(2)}, Buffer ${internalBufferWidth}x${internalBufferHeight}, Pos ${leftOffset.toFixed(2)},${topOffset.toFixed(2)}`);
  }
  canvas.style.display = 'block';
  updateCanvasImageRendering();
  syncSinkToCanvasStyle();

  const overlayInputEl = document.getElementById('overlayInput');
  if (overlayInputEl) {
      overlayInputEl.style.position = 'absolute';
      overlayInputEl.style.width = cssWidthStr;
      overlayInputEl.style.height = cssHeightStr;
      overlayInputEl.style.top = topStr;
      overlayInputEl.style.left = leftStr;
  }
  if (window.webrtcInput && typeof window.webrtcInput.resize === 'function') {
      window.webrtcInput.resize();
  }
}

/**
 * Lays the canvas over `box` (`autoStreamBox`). At exact 1:1 (`box.exact`),
 * the input overlay is placed over the whole container so a mouse thrown to
 * the window's edge still reaches the session there, clamped to the stream;
 * otherwise the overlay follows `box`. Sets `streamResolutionDiverged` when
 * the container margin or the buffer-to-box fill exceeds `STREAM_FILL_TOLERANCE`.
 * @param box Where the canvas goes.
 * @param containerWidth In CSS pixels.
 * @param containerHeight In CSS pixels.
 * @param density Stream pixels per CSS pixel the request was built with.
 */
function placeAutoCanvas(box: AutoStreamBox, containerWidth: number, containerHeight: number, density: number): void {
  if (!canvas) return;
  const place = (style: CSSStyleDeclaration, left: number, top: number, width: number, height: number): void => {
    style.position = 'absolute';
    style.left = `${left}px`;
    style.top = `${top}px`;
    style.width = `${width}px`;
    style.height = `${height}px`;
  };
  place(canvas.style, box.left, box.top, box.width, box.height);
  canvas.style.objectFit = 'fill';
  canvas.style.display = 'block';
  const overlayInput = document.getElementById('overlayInput');
  if (overlayInput) {
    if (box.exact) place(overlayInput.style, 0, 0, containerWidth, containerHeight);
    else place(overlayInput.style, box.left, box.top, box.width, box.height);
  }
  const margin = Math.max(containerWidth - box.width, containerHeight - box.height) * (window.devicePixelRatio || 1);
  window.streamResolutionDiverged = margin > STREAM_FILL_TOLERANCE
    || !streamFillsBox(canvas.width, canvas.height, box.width, box.height, density);
}

/**
 * Sizes the canvas for the stream's own resolution: the backing buffer at the
 * DPR-scaled size, raised to the operator's floor as the request is
 * (`floorRequest`), and the CSS box centered in the container via
 * `placeAutoCanvas` (with the overlay covering the whole container at exact 1:1
 * or following the box otherwise). Where the container margin, buffer
 * alignment, or floor leaves the stream short of or past the box, input maps
 * through the box (`streamResolutionDiverged`). The per-row JPEG stripe ids
 * are reset as in applyManualCanvasStyle.
 * @param streamWidth
 * @param streamHeight
 */
function resetCanvasStyle(streamWidth: number, streamHeight: number): void {
  if (!canvas) return;
  if (streamWidth <= 0 || streamHeight <= 0) {
    console.warn(`Cannot reset canvas style: Invalid stream dimensions ${streamWidth}x${streamHeight}`);
    return;
  }
  lastDrawnJpegStripe = {};
  canvasGeomDirty = true;

  const dpr = streamDensity();
  const deviceDpr = window.devicePixelRatio || 1;
  const [internalBufferWidth, internalBufferHeight] =
    floorRequest([alignResolution(streamWidth * dpr), alignResolution(streamHeight * dpr)]);

  if (canvas.width !== internalBufferWidth || canvas.height !== internalBufferHeight) {
    canvas.width = internalBufferWidth;
    canvas.height = internalBufferHeight;
    console.log(`Canvas internal buffer reset to: ${internalBufferWidth}x${internalBufferHeight}`);
    syncWireGeom();
  }
  const container = canvas.parentElement;
  const containerRect = container?.getBoundingClientRect();
  const containerWidth = containerRect && containerRect.width > 0 ? containerRect.width : streamWidth;
  const containerHeight = containerRect && containerRect.height > 0 ? containerRect.height : streamHeight;
  const box = autoStreamBox({
    streamWidth: internalBufferWidth,
    streamHeight: internalBufferHeight,
    containerWidth,
    containerHeight,
    targetWidth: streamWidth,
    targetHeight: streamHeight,
    dpr: deviceDpr,
    allowExact: !isSharedMode && !window.manual_resolution && Math.abs(dpr - deviceDpr) <= 1e-6,
  });

  placeAutoCanvas(box, containerWidth, containerHeight, dpr);
  console.log(`Reset canvas CSS to ${box.width}px x ${box.height}px, Pos ${box.left},${box.top}, object-fit: fill. Buffer: ${internalBufferWidth}x${internalBufferHeight}`);
  updateCanvasImageRendering();
  syncSinkToCanvasStyle();

  if (window.webrtcInput && typeof window.webrtcInput.resize === 'function') {
      window.webrtcInput.resize();
  }
}

/** Resets the backing store and stripe tracking when the server changes the stream size. */
function setRealizedBuffer(width: number, height: number): void {
  if (!canvas) return;
  lastDrawnJpegStripe = {};
  canvasGeomDirty = true;
  canvas.width = width;
  canvas.height = height;
  syncWireGeom();
}

/** Fits the realized buffer and its input overlay without clearing a static picture. */
function fitPinnedCanvas(): void {
  if (!canvas?.parentElement?.parentElement || !canvas.width || !canvas.height) return;
  const container = canvas.parentElement;
  const density = streamDensity();
  const box = pinnedStreamBox(container, canvas.width, canvas.height,
    Math.abs(density - (window.devicePixelRatio || 1)) <= 1e-6);
  placeAutoCanvas(box, container.clientWidth, container.clientHeight, density);
  window.streamResolutionDiverged = true;
  updateCanvasImageRendering();
  syncSinkToCanvasStyle();
  window.webrtcInput?.resize();
}

/**
 * Restyles a pinned primary display (`enable_resize=false`) to uncapped window
 * dimensions on the initial `server_settings` payload. `initializeInput` runs on
 * `MODE` before `server_settings` sets `window.enable_resize`, so the initial
 * styling used the capped box; subsequent `server_settings` broadcasts must not
 * reset the canvas buffer after `stream_resolution` has reconciled it.
 */
function restylePinnedPrimaryOnInitialServerSettings(isInitialServerSettings: boolean): void {
  if (!isInitialServerSettings || isSharedMode || window.enable_resize !== false || displayId !== 'primary') {
    return;
  }
  const currentWindowRes = window.webrtcInput ? window.webrtcInput.getWindowResolution() : [window.innerWidth, window.innerHeight];
  if (currentWindowRes[0] > 0 && currentWindowRes[1] > 0) {
    resetCanvasStyle(currentWindowRes[0], currentWindowRes[1]);
  }
}

/** Switches the window resize listener to the automatic (stream follows the viewport) handler and applies it once. */
function enableAutoResize(): void {
  if (directManualLocalScalingHandler) {
    console.log("Switching to Auto Mode: Removing direct manual local scaling listener.");
    window.removeEventListener('resize', directManualLocalScalingHandler);
  }
  if (originalWindowResizeHandler) {
    console.log("Switching to Auto Mode: Adding original (auto) debounced resize listener.");
    window.removeEventListener('resize', originalWindowResizeHandler);
    window.addEventListener('resize', originalWindowResizeHandler);
    if (typeof handleResizeUI_globalRef === 'function') {
      console.log("Triggering immediate auto-resize calculation for auto mode.");
      handleResizeUI_globalRef();
    } else {
      console.warn("handleResizeUI function not directly callable from enableAutoResize. Auto-resize will occur on next event.");
    }
  } else {
    console.warn("Cannot enable auto-resize: originalWindowResizeHandler not found.");
  }
}

/** Resize listener for manual resolution: restyles the canvas box without touching the stream size. */
const directManualLocalScalingHandler = (): void => {
  if (window.manual_resolution && !isSharedMode && manual_width != null && manual_height != null && manual_width > 0 && manual_height > 0) {
    applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
  }
};

/** Switches the window resize listener to the manual-resolution handler and applies it once. */
function disableAutoResize(): void {
  if (originalWindowResizeHandler) {
    console.log("Switching to Manual Mode Local Scaling: Removing original (auto) resize listener.");
    window.removeEventListener('resize', originalWindowResizeHandler);
  }
  console.log("Switching to Manual Mode Local Scaling: Adding direct manual scaling listener.");
  window.removeEventListener('resize', directManualLocalScalingHandler);
  window.addEventListener('resize', directManualLocalScalingHandler);
  if (window.manual_resolution && !isSharedMode && manual_width != null && manual_height != null && manual_width > 0 && manual_height > 0) {
    console.log("Applying current manual canvas style after enabling direct manual resize handler.");
    applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
  }
}

/** Marks the container as a shared viewer (default cursor) and disables file upload. */
function updateUIForSharedMode(): void {
    if (!isSharedMode) return;

    const videoContainer = document.querySelector('.video-container');
    if (videoContainer) {
        videoContainer.classList.add('shared-user-mode');
        console.log("Shared mode: Added 'shared-user-mode' class to video container.");
    }

    const globalFileInput = elementByTag('globalFileInput', 'input');
    if (globalFileInput) {
        globalFileInput.disabled = true;
        console.log("Shared mode: Disabled globalFileInput.");
    }
}

/**
 * Builds the page: the video container with its status bar, overlay input,
 * canvas, the sink elements the engine can use, and the start button, plus
 * the hidden file input and keyboard-assist input on the body. Chooses the
 * video sink (see `supportsWindowMSTG`), logging it once since a canvas
 * fallback explains a session's CPU cost, and starts the worker handshake
 * early so its decoder is ready before the first frame, then sizes the canvas
 * for shared, manual, or automatic resolution.
 */
const initializeUI = (): void => {
  injectCSS();
  setRealViewportHeight();
  window.addEventListener('resize', setRealViewportHeight);
  window.addEventListener('requestFileUpload', handleRequestFileUpload);
  const appDiv = document.getElementById('app');
  if (!appDiv) {
    console.error("FATAL: Could not find #app element.");
    return;
  }
  const videoContainer = document.createElement('div');
  videoContainer.className = 'video-container';
  statusDisplayElement = document.createElement('div');
  statusDisplayElement.id = 'status-display';
  statusDisplayElement.className = 'status-bar';
  statusDisplayElement.setAttribute('role', 'status');
  statusDisplayElement.textContent = 'Connecting...';
  videoContainer.appendChild(statusDisplayElement);
  overlayInput = document.createElement('input');
  overlayInput.type = 'search';
  overlayInput.readOnly = false;
  overlayInput.autocomplete = 'off';
  // Without these every tap on the overlay opens a mobile engine's soft keyboard
  // over the session; #keyboard-input-assist is what deliberately opens it.
  overlayInput.inputMode = 'none';
  overlayInput.virtualKeyboardPolicy = 'manual';
  overlayInput.setAttribute('autocorrect', 'off');
  overlayInput.setAttribute('autocapitalize', 'off');
  overlayInput.setAttribute('spellcheck', 'false');
  overlayInput.id = 'overlayInput';
  nameStream(overlayInput);
  videoContainer.appendChild(overlayInput);

  canvas = elementByTag('videoCanvas', 'canvas');
  if (!canvas) {
    canvas = document.createElement('canvas');
    canvas.id = 'videoCanvas';
  }
  videoContainer.appendChild(canvas);

  const offscreenWorkerUrlParam = urlParams.get('offscreen_worker');
  const offscreenWorkerEnabled = (offscreenWorkerUrlParam !== null)
    ? (offscreenWorkerUrlParam.toLowerCase() === 'true')
    : getBoolParam('offscreen_worker', true);
  // The worker is asked first because it is the only place VideoTrackGenerator
  // exists; a page-side MediaStreamTrackGenerator takes over only once it has
  // reported it has none (see the worker's mode reply in ensureVideoWorker).
  USE_OFFSCREEN_WORKER = offscreenWorkerEnabled;
  stripeCompositeEnabled = offscreenWorkerEnabled;
  if (!USE_OFFSCREEN_WORKER && supportsWindowMSTG) {
    announceSink('MediaStreamTrackGenerator on the page.');
  } else if (!USE_OFFSCREEN_WORKER) {
    announceSink('2D canvas on the page — '
      + (offscreenWorkerEnabled
          ? 'no MediaStreamTrackGenerator in this browser and no video worker.'
          : 'the video worker is disabled (offscreen_worker=false).')
      + ' Every frame is drawn by hand, which costs more CPU than a <video> sink.');
  }

  if (supportsWindowMSTG || USE_OFFSCREEN_WORKER) {
    videoElement = elementByTag('videoStream', 'video');
    if (!videoElement) {
      videoElement = document.createElement('video');
      videoElement.id = 'videoStream';
      videoElement.autoplay = true;
      videoElement.muted = true;
      videoElement.playsInline = true;
      videoElement.disableRemotePlayback = true;
    }
    videoElement.style.display = 'none';
    videoContainer.appendChild(videoElement);
  }
  // A module function, so another call adds no second listener.
  for (const type of ['pointerdown', 'pointerup', 'touchend', 'keydown', 'click']) {
    window.addEventListener(type, playOnGesture, { capture: true, passive: true });
  }

  if (USE_OFFSCREEN_WORKER) {
    videoWorkerCanvas = elementByTag('videoWorkerCanvas', 'canvas');
    if (!videoWorkerCanvas) {
      videoWorkerCanvas = document.createElement('canvas');
      videoWorkerCanvas.id = 'videoWorkerCanvas';
    }
    videoWorkerCanvas.style.display = 'none';
    videoContainer.appendChild(videoWorkerCanvas);
  }

  if (USE_OFFSCREEN_WORKER) ensureVideoWorker();

  if (isSharedMode) {
      if (!manual_width || manual_width <= 0 || !manual_height || manual_height <= 0) {
          manual_width = 1280; manual_height = 720;
      }
      applyManualCanvasStyle(manual_width, manual_height, true);
      window.addEventListener('resize', (): void => {
          if (isSharedMode && manual_width && manual_height && manual_width > 0 && manual_height > 0) {
              applyManualCanvasStyle(manual_width, manual_height, true);
          }
      });
      console.log(`Initialized UI in Shared Mode: Canvas buffer target ${manual_width}x${manual_height} (logical), will scale to fit viewport.`);
  } else if (window.manual_resolution && manual_width != null && manual_height != null && manual_width > 0 && manual_height > 0) {
    applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
    disableAutoResize();
    console.log(`Initialized UI in Manual Resolution Mode: ${manual_width}x${manual_height} (logical), ScaleLocally: ${scaleLocallyManual}`);
  } else {
    const initialStreamWidth = 1024;
    const initialStreamHeight = 768;
    resetCanvasStyle(initialStreamWidth, initialStreamHeight);
    console.log("Initialized UI in Auto Resolution Mode (defaulting to 1024x768 logical for now)");
  }
  openStreamCanvas(canvas);

  playButtonElement = document.createElement('button');
  playButtonElement.id = 'playButton';
  playButtonElement.textContent = 'Play Stream';
  videoContainer.appendChild(playButtonElement);
  playButtonElement.classList.add('hidden');
  statusDisplayElement.classList.remove('hidden');
  const sidebarDiv = document.createElement('div');
  sidebarDiv.id = 'dev-sidebar';
  const hiddenFileInput = document.createElement('input');
  hiddenFileInput.type = 'file';
  hiddenFileInput.id = 'globalFileInput';
  hiddenFileInput.multiple = true;
  hiddenFileInput.style.display = 'none';
  document.body.appendChild(hiddenFileInput);
  hiddenFileInput.addEventListener('change', handleFileInputChange);

  keyboardAssist();
  appDiv.appendChild(videoContainer);
  updateStatusDisplay();
  playButtonElement.addEventListener('click', playStream);

  if (isSharedMode) {
      updateUIForSharedMode();
  }
};

/**
 * Takes the context of the page's own canvas for the stream, and sees to what
 * is on it where the browser takes that context back.
 * @param shown The canvas, in the page.
 */
function openStreamCanvas(shown: HTMLCanvasElement): void {
  canvas = shown;
  // No readback happens on this canvas, so the low-latency hint has no downside.
  canvasContext = shown.getContext('2d', { desynchronized: true });
  if (!canvasContext) {
    console.error('Failed to get 2D rendering context');
    return;
  }
  /** One that waits behind a `<video>` or the worker's canvas showed nothing. */
  const ask = (): void => { if (shown.style.display !== 'none') pictureCleared(true); };
  mendLostCanvas(shown, () => isLost2d(shown.getContext('2d')), ask, (): void => {
    const fresh = anewCanvas(shown);
    shown.replaceWith(fresh);
    openStreamCanvas(fresh);
    ask();
  });
}

/** Closes every stripe decoder and forgets their soft-error counts. */
function clearAllVncStripeDecoders(): void {
  console.log("Clearing all VNC stripe decoders.");
  for (const yPos in vncStripeDecoders) {
    if (Object.prototype.hasOwnProperty.call(vncStripeDecoders, yPos)) {
      const decoderInfo = vncStripeDecoders[yPos];
      if (decoderInfo.decoder && decoderInfo.decoder.state !== "closed") {
        try {
          decoderInfo.decoder.close();
          console.log(`Closed VNC stripe decoder for Y=${yPos}`);
        } catch (e) {
          console.error(`Error closing VNC stripe decoder for Y=${yPos}:`, e);
        }
      }
    }
  }
  vncStripeDecoders = {};
  stripeDecodeSoftErrors = {};
  console.log("All VNC stripe decoders and metadata cleared.");
}

/** Window within which repeated soft errors on one stripe count as a burst. */
const STRIPE_SOFT_ERROR_WINDOW_MS = 10000;
/**
 * Routes a stripe decoder error. Safari's main-thread VideoDecoder rejects
 * streams its worker decoder plays fine, so while the worker path is elected
 * for a full-frame encoder and still healthy the error is handoff noise: the
 * stripe decoder is rebuilt on the next keyframe instead of escalating into
 * the fallback ladder, which closes the socket and reloads. A burst that keeps
 * repeating within the window still reaches the ladder. A decoder that failed
 * past pictures left out, as the video worker's `decoderFailed` tells it, never
 * does.
 * @param e The decoder error.
 * @param vncStripeYStart The stripe's row offset, which keys its decoder.
 */
function handleStripeDecodeError(e: DOMException, vncStripeYStart: number): void {
    if (pageGate.hasGap() && isVideoEncoder(currentEncoderMode)) {
        console.info('[Selkies] keyframe requested: the decoder failed past frames left out');
        dropStripeDecoder(vncStripeYStart);
        requestKeyframe(true);
        return;
    }
    if (decodeInWorker && !workerDecodeFailed && isVideoEncoder(currentEncoderMode)) {
        const now = performance.now();
        const prev = stripeDecodeSoftErrors[vncStripeYStart];
        const soft = (prev && now - prev.last <= STRIPE_SOFT_ERROR_WINDOW_MS) ? prev.count + 1 : 1;
        stripeDecodeSoftErrors[vncStripeYStart] = { count: soft, last: now };
        if (soft <= 12) {
            console.warn(`stripe decoder error on Y=${vncStripeYStart} (worker path healthy; soft ${soft}/12):`, e && e.name);
            dropStripeDecoder(vncStripeYStart);
            requestKeyframe();
            return;
        }
    }
    initiateFallback(e, `stripe_decoder_Y=${vncStripeYStart}`);
}

/** Closes a stripe's decoder; the row's next key frame builds another. */
function dropStripeDecoder(vncStripeYStart: number): void {
    const info = vncStripeDecoders[vncStripeYStart];
    if (!info) return;
    try { info.decoder.close(); } catch (_) {}
    delete vncStripeDecoders[vncStripeYStart];
}

/**
 * Decodes the chunks a stripe queued while its decoder was still configuring.
 * @param stripe_y_start
 */
function processPendingChunksForStripe(stripe_y_start: number): void {
  const decoderInfo = vncStripeDecoders[stripe_y_start];
  if (!decoderInfo || decoderInfo.decoder.state !== "configured" || !decoderInfo.pendingChunks) {
    return;
  }
  console.log(`Processing ${decoderInfo.pendingChunks.length} pending chunks for stripe Y=${stripe_y_start}`);
  while (decoderInfo.pendingChunks.length > 0) {
    const pending = decoderInfo.pendingChunks.shift();
    const chunk = new EncodedVideoChunk({
      type: pending!.type,
      timestamp: pending!.timestamp,
      data: pending!.data
    });
    try {
      decoderInfo.decoder.decode(chunk);
    } catch (e) {
      console.error(`Error decoding pending chunk for stripe Y=${stripe_y_start}:`, e, chunk);
    }
  }
}

/** Asks the paint loop for a tick; `schedulePaintVideoFrame` once the connection code is up. */
let wakePaintLoop = (): void => {};
/**
 * Main-thread back-buffer of the JPEG stripes. Stripes accumulate here so
 * damage-gated undamaged rows persist, and the whole frame is blitted to the
 * visible canvas once its last row has landed or the stripe clock says it is
 * complete — or, while stripes still flow, at the frame-id boundary that
 * proves it — so the display never shows a seam between frame ids. Full-frame
 * video presents one decoded frame atomically through the video sinks instead.
 */
let stripeBackCanvas: HTMLCanvasElement | null = null;
let stripeBackCtx: CanvasRenderingContext2D | null = null;
let stripePendingFrameId: number | null = null;
let stripePendingDirty = false;
/** Newest frame id the JPEG composite has put on screen. */
let lastPresentedVideoFrameId: number | null = null;
/** When that id was presented, for the same reason as `lastReceivedVideoFrameAt`. */
let lastPresentedVideoFrameAt = 0;
/** When the JPEG composite holds a whole frame; see lib/stripe-clock.ts. */
const stripeClock = createStripeClock();
/** The timestamps of the chunks the page hands a decoder, its own or the video worker's (lib/chunk-stamp.ts). */
const chunkStamp = createChunkStamp();
/** Decoded pictures cut to the stream's size, where an encoder padded them (lib/fit-frame.ts). */
const fitFrameToStream = createFrameFit();
/**
 * Creates the back-buffer, resized to the canvas.
 * @returns
 */
function ensureStripeBackBuffer(): CanvasRenderingContext2D | null {
  if (!canvas) return null;
  if (!stripeBackCanvas) {
    const made = document.createElement('canvas');
    const ctx = made.getContext('2d', { desynchronized: true });
    stripeBackCanvas = made;
    stripeBackCtx = ctx;
    mendLostCanvas(made, () => isLost2d(ctx), () => requestKeyframe(), (): void => {
      stripeBackCanvas = null;
      requestKeyframe();
    });
  }
  if (stripeBackCanvas.width !== canvas.width || stripeBackCanvas.height !== canvas.height) {
    stripeBackCanvas.width = canvas.width;
    stripeBackCanvas.height = canvas.height;
    stripePendingFrameId = null;
    stripePendingDirty = false;
  }
  return stripeBackCtx;
}

/**
 * Source of the stripe compositor worker. It draws each decoded stripe onto an
 * OffscreenCanvas back-buffer and hands the finished frame back as one
 * ImageBitmap to blit, so the per-stripe compositing leaves the main thread
 * while the page keeps the decode and the reorder, damage, and boundary logic.
 * The main-thread back-buffer is the fallback when a worker, OffscreenCanvas,
 * or createImageBitmap is unavailable, or `offscreen_worker=false`.
 */
const STRIPE_WORKER_SRC = `
const mendLostCanvas = ${mendLostCanvas.toString()};
let back = null, bctx = null, unwatch = () => {};
function ensureBack(w, h) {
  if (!back || back.width !== w || back.height !== h) {
    back = new OffscreenCanvas(w, h);
    bctx = back.getContext('2d', { desynchronized: true, alpha: false });
    unwatch();
    const ask = () => { self.postMessage({ type: 'lost' }); };
    unwatch = mendLostCanvas(back, () => !!(bctx && bctx.isContextLost && bctx.isContextLost()), ask, () => { back = null; ensureBack(w, h); ask(); });
  }
}
self.onmessage = (e) => {
  const m = e.data;
  if (m.type === 'resize') { ensureBack(m.width, m.height); return; }
  if (m.type === 'stripe') {
    if (bctx) { try { bctx.drawImage(m.frame, 0, m.yPos); } catch (err) {} }
    try { m.frame.close(); } catch (err) {}
    return;
  }
  if (m.type === 'commit') {
    if (!back) return;
    createImageBitmap(back).then((bitmap) => { self.postMessage({ type: 'frame', bitmap: bitmap, at: m.at }, [bitmap]); }).catch(() => {});
    return;
  }
};
`;
let stripeWorker: Worker | null = null, stripeWorkerActive = false, stripeWorkerW = 0, stripeWorkerH = 0;

/** Terminates the stripe compositor worker. */
function deactivateStripeWorker(): void {
  if (stripeWorker) { try { stripeWorker.terminate(); } catch (e) { /* ignore */ } stripeWorker = null; }
  stripeWorkerActive = false; stripeWorkerW = 0; stripeWorkerH = 0;
}

/**
 * Creates the stripe compositor worker; idempotent.
 * @returns False when it cannot run, so the caller composites on
 *     the main-thread back-buffer instead.
 */
function ensureStripeWorker(): boolean {
  if (stripeWorker) return true;
  if (!stripeCompositeEnabled || typeof Worker === 'undefined' || typeof OffscreenCanvas === 'undefined'
      || typeof createImageBitmap !== 'function' || workersBlocked()) {
    return false;
  }
  try {
    const url = URL.createObjectURL(new Blob([STRIPE_WORKER_SRC], { type: 'text/javascript' }));
    stripeWorker = new Worker(url);
    URL.revokeObjectURL(url);
  } catch (e) {
    stripeWorker = null;
    return false;
  }
  console.info('[Selkies] JPEG stripes: compositing on an OffscreenCanvas in a worker.');
  stripeWorker.onerror = (): void => deactivateStripeWorker();
  stripeWorker.onmessage = (ev: MessageEvent<{ type: string; bitmap: ImageBitmap; at: number } | null>): void => {
    const m = ev.data;
    if (m?.type === 'lost') requestKeyframe();
    if (!m || m.type !== 'frame') return;
    if (canvasContext && canvas && canvas.width > 0 && canvas.height > 0) {
      try { canvasContext.drawImage(m.bitmap, 0, 0); } catch (err) { /* ignore */ }
      resumedFrame.handed();
      if (streamStats.open) pageShown.drawn(m.at);
    }
    try { m.bitmap.close(); } catch (err) { /* ignore */ }
  };
  stripeWorkerW = 0; stripeWorkerH = 0;
  return true;
}

/**
 * Starts a stripe compositing cycle on the worker (its back-buffer resized to
 * the canvas) or the main-thread back-buffer.
 * @returns False while the canvas has no size yet.
 */
function stripeCompositeBegin(): boolean {
  if (ensureStripeWorker()) {
    stripeWorkerActive = true;
    if (canvas!.width > 0 && canvas!.height > 0 && (stripeWorkerW !== canvas!.width || stripeWorkerH !== canvas!.height)) {
      stripeWorker!.postMessage({ type: 'resize', width: canvas!.width, height: canvas!.height });
      stripeWorkerW = canvas!.width; stripeWorkerH = canvas!.height;
      stripePendingFrameId = null; stripePendingDirty = false;
    }
  } else {
    stripeWorkerActive = false;
    ensureStripeBackBuffer();
  }
  return !!(canvas && canvas.width > 0 && canvas.height > 0);
}

/**
 * Composites one decoded stripe at its row offset; always consumes the stripe.
 * @param stripe
 * @param yPos
 */
function stripeCompositeDraw(stripe: StripeImage, yPos: number): void {
  if (stripeWorkerActive && stripeWorker) {
    try { stripeWorker.postMessage({ type: 'stripe', frame: stripe, yPos: yPos }, [stripe]); return; }
    catch (e) { /* transfer failed; close below */ }
  } else if (stripeBackCtx) {
    try { stripeBackCtx.drawImage(stripe, 0, yPos); } catch (e) { /* ignore */ }
  }
  try { stripe.close!(); } catch (e) { /* ignore */ }
}

/**
 * Presents the composited frame: the worker commits an ImageBitmap, the main
 * thread blits its back-buffer. Counted as JPEG's displayed frame, which is
 * what `window.fps` reports for it. While the stats are open the composite is
 * dated by the arrival of its newest stripe (`compositeArrival`).
 */
function stripeCompositePresent(): void {
  frameCount++;
  lastVideoOutputAt = performance.now();
  lastPresentedVideoFrameId = stripePendingFrameId;
  lastPresentedVideoFrameAt = performance.now();
  const at = compositeArrival > 0 ? compositeArrival : Number.NaN;
  compositeArrival = -Infinity;
  if (stripeWorkerActive && stripeWorker) {
    try { stripeWorker.postMessage({ type: 'commit', at }); } catch (e) { /* ignore */ }
  } else if (canvasContext && canvas!.width > 0 && canvas!.height > 0) {
    canvasContext.drawImage(stripeBackCanvas!, 0, 0);
    resumedFrame.handed();
    if (streamStats.open) pageShown.drawn(at);
  }
}
/** The arrival of the newest stripe in the composite being built, in epoch ms. */
let compositeArrival = -Infinity;
/** The newest JPEG stripe drawn per row offset, by `jpegStripesArrived`, so one that decoded after a later one is skipped. */
let lastDrawnJpegStripe: Record<string, number> = {};

/** Disarms the START_VIDEO watchdog. */
function clearStartVideoWatchdog(): void {
  if (startVideoWatchdogTimer !== null) {
    clearTimeout(startVideoWatchdogTimer);
    startVideoWatchdogTimer = null;
  }
  startVideoWatchdogAttempts = 0;
}

/** Marks the resume of a hidden tab's video, ahead of its START_VIDEO, on the page and in the video worker. */
function awaitResumedFrame(): void {
  resumedFrame.resumed();
  if (videoWorker) { try { videoWorker.postMessage({ type: 'tellNextFrame' }); } catch (_) {} }
}

/**
 * Asks for a viewer's video on a new socket of a tab that shows. It ends the
 * pause of a hidden tab too: one shown while no socket was open had nowhere to
 * send its resume.
 * @param socket
 */
function startSharedVideo(socket: SessionSocket): void {
  if (sharedVideoPaused) {
    sharedVideoPaused = false;
    awaitResumedFrame();
  }
  socket.send('START_VIDEO');
  console.log("Shared mode: Sent START_VIDEO after initial STOP_VIDEO.");
}

/**
 * Proves a stream the returning tab believes is running: a reconnect or
 * reload while hidden can leave the server holding this display stopped, and
 * a screen with no damage since sends nothing to repaint the cleared canvas
 * either way. A keyframe request answers the second case; if nothing arrives
 * within `VISIBLE_FRAME_PROBE_MS`, the stream really is stopped and is restarted.
 */
function armVisibleFrameProbe(): void {
  if (isSharedMode) return;
  const chunksBefore = window.videoChunksReceived;
  requestKeyframe();
  setTimeout((): void => {
    if (document.hidden || window.videoChunksReceived !== chunksBefore) return;
    if (!isVideoPipelineActive) return;
    if (!websocket || websocket.readyState !== WebSocket.OPEN) return;
    console.warn('No video since the tab came back; restarting the stream.');
    try { websocket.send('START_VIDEO'); } catch (_) { return; }
    armStartVideoWatchdog();
  }, VISIBLE_FRAME_PROBE_MS);
}

/**
 * Resends START_VIDEO while no video arrives, up to the attempt limit, then
 * forces a reconnect through the onclose path. Stands down when the tab is
 * hidden again (the visibilitychange path owns that state, and a shared
 * viewer's resume can be rate-limited by the server) or the socket is not open
 * (the reconnect logic owns recovery).
 */
function onStartVideoWatchdogTimeout(): void {
  startVideoWatchdogTimer = null;
  if (document.hidden) { startVideoWatchdogAttempts = 0; return; }
  if (!websocket || websocket.readyState !== WebSocket.OPEN) { startVideoWatchdogAttempts = 0; return; }
  startVideoWatchdogAttempts++;
  if (startVideoWatchdogAttempts <= START_VIDEO_WATCHDOG_MAX_ATTEMPTS) {
    console.warn(`No video after START_VIDEO; resend attempt ${startVideoWatchdogAttempts}/${START_VIDEO_WATCHDOG_MAX_ATTEMPTS}.`);
    try { websocket.send('START_VIDEO'); } catch (_) {}
    startVideoWatchdogTimer = setTimeout(onStartVideoWatchdogTimeout, START_VIDEO_WATCHDOG_MS);
  } else {
    console.warn('START_VIDEO watchdog exhausted; forcing websocket reconnect.');
    startVideoWatchdogAttempts = 0;
    try { websocket.close(); } catch (_) {}
    pagePings.closed();
  }
}

/** Arms the START_VIDEO watchdog with a fresh attempt count for this visibility cycle. */
function armStartVideoWatchdog(): void {
  if (startVideoWatchdogTimer !== null) clearTimeout(startVideoWatchdogTimer);
  startVideoWatchdogAttempts = 0;
  startVideoWatchdogTimer = setTimeout(onStartVideoWatchdogTimeout, START_VIDEO_WATCHDOG_MS);
}

/** Disarms the shared-mode stall watchdog. */
function clearSharedStallWatchdog(): void {
  if (sharedStallWatchdogId !== null) {
    clearInterval(sharedStallWatchdogId);
    sharedStallWatchdogId = null;
  }
  sharedStallRecoveryAttempts = 0;
  sharedStallNextRecoveryTime = 0;
}

/**
 * Arms the shared-mode stall watchdog (see `sharedStallWatchdogId`). While the
 * viewer is hidden, paused, or not yet ready it expects no chunks, so the clock
 * is kept fresh and the watchdog cannot fire the instant those states end.
 */
function armSharedStallWatchdog(): void {
  if (!isSharedMode || sharedStallWatchdogId !== null) return;
  lastSharedVideoChunkTime = performance.now();
  sharedStallRecoveryAttempts = 0;
  sharedStallNextRecoveryTime = 0;
  sharedStallWatchdogId = setInterval((): void => {
    if (document.hidden || sharedVideoPaused || sharedClientState !== 'ready') {
      lastSharedVideoChunkTime = performance.now();
      return;
    }
    if (!websocket || websocket.readyState !== WebSocket.OPEN) return;
    const now = performance.now();
    const silence = now - lastSharedVideoChunkTime;
    if (silence < SHARED_STALL_TIMEOUT_MS) return;
    if (now < sharedStallNextRecoveryTime) return;
    sharedStallRecoveryAttempts++;
    const backoff = Math.min(
      SHARED_STALL_TIMEOUT_MS * Math.pow(2, sharedStallRecoveryAttempts - 1),
      SHARED_STALL_MAX_BACKOFF_MS);
    sharedStallNextRecoveryTime = now + backoff;
    console.warn(`Shared mode: no video chunk for ${Math.round(silence)}ms; ` +
      `resending START_VIDEO (attempt ${sharedStallRecoveryAttempts}, next retry in ${backoff}ms).`);
    try { websocket.send('START_VIDEO'); } catch (_) { /* onclose path recovers */ }
  }, 1000);
}

/**
 * Output callback of the page's full-frame decoder. A frame is presented the
 * instant it decodes, for the lowest glass-to-glass latency: through the
 * main-thread track generator, else the worker sink, else the canvas.
 * @param yPos The stripe Y its frames carry, which keys the decoder.
 * @param frame
 */
function handleDecodedVncStripeFrame(yPos: number, frame: VideoFrame): void {
  if (codecRefusalUnanswerable) endCodecRefusal();
  pageDecode.format = frame.format;
  if (streamStats.open) notePageDecoded(frame);
  if (!isVideoEncoder(currentEncoderMode)) {
    try { frame.close(); } catch (e) {}
    return;
  }
  pagePace.decoded();
  if (document.hidden || (clientMode === 'websockets' && !isSharedMode && !isVideoPipelineActive)) {
    try { frame.close(); } catch (e) {}
    return;
  }
  const row = vncStripeDecoders[yPos];
  if (row) frame = fitFrameToStream(frame, row.width, row.height);
  if (supportsWindowMSTG && presentFrameToVideo(frame)) {
    // Handed to the main-thread track generator.
  } else if (USE_OFFSCREEN_WORKER && presentFrameToWorker(frame)) {
    // Handed to the worker sink, which answers for the resumed frame.
  } else {
    if (canvas && canvasContext && canvas.width > 0 && canvas.height > 0) {
      canvasContext.drawImage(frame, 0, 0);
      resumedFrame.handed();
      if (streamStats.open) pageShown.drawn(takeArrival(frame.timestamp));
    }
    try { frame.close(); } catch (e) {}
  }
  lastVideoOutputAt = performance.now();
  if (!streamStarted) startStream();
}

/** HTTP uploads and the drag-drop/file-picker plumbing (lib/file-upload.ts); shared viewers never upload. */
const fileUploader = createFileUploader({ canUpload: (): boolean => !isSharedMode });
const handleRequestFileUpload = fileUploader.handleRequestFileUpload;
const handleFileInputChange = fileUploader.handleFileInputChange;
const handleDragOver = fileUploader.handleDragOver;
const handleDrop = fileUploader.handleDrop;
/** The session's file dialogs answered from this page (lib/file-dialogs.ts). */
const fileDialogs = createFileDialogs({ uploader: fileUploader });

/** Whether the server ended this page's session for good (`endForGood`). */
let sessionOver = false;

/** Requests a screen wake lock so the device does not sleep mid-session. */
const requestWakeLock = async (): Promise<void> => {
  if (wakeLockSentinel !== null || sessionOver) return;
  if ('wakeLock' in navigator) {
    try {
      wakeLockSentinel = await navigator.wakeLock.request('screen');
      wakeLockSentinel.addEventListener('release', (): void => {
        console.log('Screen Wake Lock was released automatically.');
        wakeLockSentinel = null;
      });
      console.log('Screen Wake Lock is active.');
    } catch (err) {
      console.warn(`Could not acquire Wake Lock: ${String(errorName(err))}, ${String(messageOf(err))}`);
    }
  } else {
    console.warn('Wake Lock API is not supported by this browser.');
  }
};

/** A press over the stream takes the screen wake lock. */
const wakeOnPress = (): void => {
  void requestWakeLock();
};

/** The stream's overlay takes right clicks for the remote desktop, not a browser menu. */
const noContextMenu = (event: Event): void => {
  event.preventDefault();
};

/** Releases the screen wake lock if one is held. */
const releaseWakeLock = async (): Promise<void> => {
  if (wakeLockSentinel !== null) {
    await wakeLockSentinel.release();
    wakeLockSentinel = null;
  }
};

/** Whether a drop took the screen wake lock from a page that held it, which the next socket's MODE takes again. */
let wakeLockDropped = false;

/** Releases the screen wake lock for a socket that dropped. */
function dropWakeLock(): void {
  if (wakeLockSentinel !== null) wakeLockDropped = true;
  void releaseWakeLock();
}

/**
 * Ends what a page whose session is over for good would leave on until it is
 * closed: the reconnects, the microphone, the webcam, the MIDI devices, and the
 * screen's wake lock, which nothing takes again. The page stays, with why it
 * ended.
 */
function endForGood(): void {
  sessionOver = true;
  stopReconnecting();
  stopMicrophoneCapture();
  stopWebcamCapture();
  midi.close();
  void releaseWakeLock();
}

/**
 * Trailing-edge debounce.
 * @param func
 * @param delay Milliseconds of quiet before `func` runs.
 * @returns
 */
function debounce<A extends unknown[]>(func: (...args: A) => void, delay: number): (...args: A) => void {
  let timeoutId: number;
  return function(this: unknown, ...args: A): void {
    clearTimeout(timeoutId);
    timeoutId = setTimeout((): void => {
      func.apply(this, args);
    }, delay);
  };
}

/**
 * Hides the status bar and start button: a frame arrived, or the page is up with no stream to wait for.
 * @param keepNotice Whether the bar stays, for the notice it shows.
 */
function hideStreamOverlay(keepNotice = false): void {
  if (statusDisplayElement && !keepNotice) statusDisplayElement.classList.add('hidden');
  if (playButtonElement) playButtonElement.classList.add('hidden');
}

/**
 * Whether an input message ends a press that is among the input held: the
 * release of a key last held as pressed, a gamepad's button or axis back at
 * rest that was last held away from it, a pointer message with no button
 * where the last one held has some, or the fingers of a touchscreen (`tc`),
 * fewer than the last ones held.
 * @param message
 * @returns
 */
function endsHeldPress(message: string): boolean {
  const [kind, value, slot, number, amount] = message.split(',');
  const lastHeld = (same: (held: string[]) => boolean): string[] | undefined => heldInput.map((held) => held.message.split(',')).filter(same).pop();
  if (kind === 'ku') return lastHeld((held) => (held[0] === 'kd' || held[0] === 'ku') && held[1] === value)?.[0] === 'kd';
  if (kind === 'js') {
    if ((value !== 'b' && value !== 'a') || amount !== '0') return false;
    const control = lastHeld((held) => held[0] === 'js' && held[1] === value && held[2] === slot && held[3] === number);
    return control !== undefined && control[4] !== '0';
  }
  if (kind === 'tc') {
    const fingers = lastHeld((held) => held[0] === 'tc');
    return fingers !== undefined && message.split(',').length < fingers.length;
  }
  if ((kind !== 'm' && kind !== 'm2') || number !== '0') return false;
  const pointer = lastHeld((held) => held[0] === 'm' || held[0] === 'm2');
  return pointer !== undefined && pointer[3] !== '0';
}

/**
 * Holds an input message for the next socket while a reconnect in place is
 * under way, until `flushHeldInput` sends what was held. Motion collapses
 * while its button mask stays the same and carries no scroll pulse (bits 3
 * to 7): a position replaces the held one and a delta adds to it. A
 * heartbeat (`kh`, `js,h`) is not kept, the next socket's own coming soon
 * enough. INPUT_HOLD_MS after the drop only the end of a press held before is
 * still taken (`endsHeldPress`), which would go out and stay down without it.
 * @param message
 * @returns Whether it was held.
 */
function holdInput(message: string): boolean {
  if (!inputHeldSince || typeof message !== 'string') return false;
  const now = performance.now();
  if (now - inputHeldSince > INPUT_HOLD_MS && !endsHeldPress(message)) return false;
  if (message.startsWith('kh,') || message.startsWith('js,h')) return true;
  const last = heldInput[heldInput.length - 1];
  if (last && (message.startsWith('m,') || message.startsWith('m2,'))) {
    const a = last.message.split(','), b = message.split(',');
    if (a[0] === b[0] && a[3] === b[3] && a[4] === b[4] && (Number(b[3]) & 0xF8) === 0) {
      if (b[0] === 'm2') {
        b[1] = String(Number(a[1]) + Number(b[1]));
        b[2] = String(Number(a[2]) + Number(b[2]));
      }
      last.message = b.join(',');
      last.at = now;
      return true;
    }
  }
  heldInput.push({ message, at: now });
  return true;
}

/**
 * Sends the input held through a reconnect in place on the new socket, behind
 * its SETTINGS and once its MODE has come, and stops holding: a socket the
 * server turns away as it opens, as one that comes back too soon, would take
 * the input with it. Input held past INPUT_HOLD_MS is dropped, except a key's
 * release, which can only let go of what the server still holds.
 * @returns
 */
function flushHeldInput(): void {
  if (!greeted || !modeSinceOpen) return;
  const held = heldInput;
  heldInput = [];
  inputHeldSince = 0;
  const now = performance.now();
  for (const { message, at } of held) {
    if (now - at > INPUT_HOLD_MS && !message.startsWith('ku,')) continue;
    websocket!.send(message);
  }
}

/**
 * Ends a reconnect in place: the stream is back, or the notice timer gave up
 * on it being quick.
 * @returns
 */
function endReconnectInPlace(): void {
  reconnectingInPlace = false;
  if (reconnectNoticeTimer !== null) clearTimeout(reconnectNoticeTimer);
  reconnectNoticeTimer = null;
}

/**
 * The user's pipeline choices a reconnect in place carried over, restored on
 * the new socket once its start policy ran: the uplinks that were on start
 * again, and video is switched where the server began this socket otherwise,
 * by `video_on_start` for the primary display's page and with it on for any
 * other. A hidden tab's video starts once the tab is shown.
 * @param serverSettings The socket's first settings payload.
 */
function resumeCarriedPipelines(serverSettings: Record<string, ServerSettingEntry>): void {
  const carried = carriedPipelines;
  carriedPipelines = null;
  if (!carried || isSharedMode) return;
  const begun = displayId !== 'primary' || serverSettings.video_on_start?.value !== false;
  if (carried.toggled.has('video') && carried.video !== begun && !(carried.video && document.hidden)
      && websocket && websocket.readyState === WebSocket.OPEN) {
    websocket.send(carried.video ? 'START_VIDEO' : 'STOP_VIDEO');
  }
  if (carried.microphone) void startMicrophoneCapture();
  if (carried.webcam) startWebcamCapture();
}

/**
 * Marks the stream as started and hides the status bar and start button. A
 * stream this browser cannot decode starts too, by the frames it receives: its
 * notice stands until `endCodecRefusal`, as does that of a machine whose last
 * picture this is until `followMachineTrouble`. The page asks for the dashboard
 * on `selkiesStreamShown` (`lib/core-first.ts`).
 */
const startStream = (): void => {
  if (streamStarted || (reconnectingInPlace && !modeSinceOpen)) return;
  streamStarted = true;
  endReconnectInPlace();
  hideStreamOverlay(codecRefusalUnanswerable || machineTrouble !== null);
  window.dispatchEvent(new Event('selkiesStreamShown'));
  console.log("Stream started (UI elements hidden).");
};

/**
 * Creates the Input handler on the overlay input once the server has assigned
 * the client's role and slot, wires its dashboard chords to the dashboards
 * (`toggleDashboard`, `toggleTouchGamepad` window messages; fullscreen,
 * Ctrl+Shift+F, stays inside Input), publishes it as
 * `window.webrtcInput`, installs the automatic or manual resize handling, and
 * attaches file drop and mobile keyboard assistance. A viewer role keeps the
 * gamepad but has its pointer and keyboard context detached.
 */
const initializeInput = (): void => {
  if (inputInitialized) {
    console.log("Input already initialized. Skipping.");
    return;
  }
  const slotIndex = slotPlayerIndex(clientSlot);
  if (slotIndex !== undefined) {
    playerInputTargetIndex = slotIndex;
    console.log(`Input Initialization: Applying server-provided slot ${clientSlot}. Gamepad will target index ${playerInputTargetIndex}.`);
  }
  inputInitialized = true;
  console.log("Initializing Input system...");

  let inputInstance;
  const websocketSendInput = (message: string): void => {
    if (holdInput(message)) return;
    // Too late to be held, it is not to overtake what is, on a socket not taken yet.
    if (websocket && websocket.readyState === WebSocket.OPEN && (modeSinceOpen || !inputHeldSince)) {
      websocket.send(message);
    } else {
      console.warn("initializeInput: WebSocket not open, cannot send input message:", message);
    }
  };

  const sendInputFunction = websocketSendInput;

  if (!overlayInput) {
    console.error("initializeInput: overlayInput element not found. Cannot initialize input handling.");
    inputInitialized = false;
    return;
  }

  const initialSlot = clientSlot;
  inputInstance = new Input(overlayInput, sendInputFunction, isSharedMode, playerInputTargetIndex, useCssScaling, initialSlot);
  inputInstance.displayId = displayId;
  inputInstance.setFingerScroll(serverFingerScroll);
  inputInstance.setPen(serverPen);
  inputInstance.setTouch(serverTouch);
  inputInstance.setGamepadMotion(gamepadMotionWanted());
  inputInstance.motionBacklog = (): number => (websocket ? websocket.bufferedAmount : 0);
  inputInstance.setShortcutsEnabled(keyboardShortcuts);

  inputInstance.onmenuhotkey = (keyboard: boolean): void => {
    window.postMessage({ type: 'toggleDashboard', keyboard }, window.location.origin);
  };
  inputInstance.ongamepadhotkey = (): void => {
    window.postMessage({ type: 'toggleTouchGamepad' }, window.location.origin);
  };
  inputInstance.onkeysreleased = (): void => {
    window.postMessage({ type: 'keysReleased' }, window.location.origin);
  };
  inputInstance.gamingMode = gamingModeActive;
  inputInstance.ongamingmode = (active: boolean): void => {
    gamingModeActive = active;
    window.postMessage({ type: 'gamingModeUpdate', active }, window.location.origin);
  };
  inputInstance.onnotice = (code: string, message: string): void => {
    window.postMessage({
      type: 'fileUpload',
      payload: { status: 'warning', fileName: code, message, code },
    }, window.location.origin);
  };

  inputInstance.getWindowResolution = (): number[] => {
    const videoContainer = document.querySelector('.video-container');
    if (!videoContainer) {
      console.warn('initializeInput: .video-container not found, using window inner dimensions for resolution calculation.');
      return [window.innerWidth, window.innerHeight];
    }
    const videoContainerRect = videoContainer.getBoundingClientRect();
    return [videoContainerRect.width, videoContainerRect.height];
  };

  // Runs for a pad already present during attach(), before window.webrtcInput
  // is assigned, so the manager is read off the instance.
  inputInstance.ongamepadconnected = (gamepad_id: string): void => {
    gamepad.gamepadState = 'connected';
    gamepad.gamepadName = gamepad_id;
    console.log(`Client: Gamepad "${gamepad_id}" connected. isSharedMode: ${isSharedMode}, isGamepadEnabled (global toggle): ${isGamepadEnabled}`);
    const manager = inputInstance.gamepadManager;
    if (manager) {
        if (isSharedMode) {
            manager.enable();
            console.log("Shared mode: Gamepad connected, ensuring its GamepadManager is active for polling.");
        } else {
            if (!isGamepadEnabled) {
                manager.disable();
                console.log("Primary mode: Gamepad connected, but master gamepad toggle is OFF. Disabling its GamepadManager.");
            } else {
                manager.enable();
                console.log("Primary mode: Gamepad connected, master gamepad toggle is ON. Ensuring its GamepadManager is active.");
            }
        }
    } else {
        console.warn("Client: gamepadManager not found in ongamepadconnected. Cannot control its polling state.");
    }
  };

  inputInstance.ongamepaddisconnected = (): void => {
    gamepad.gamepadState = 'disconnected';
    gamepad.gamepadName = 'none';
    console.log("Gamepad disconnected.");
  };

  inputInstance.attach();
  if (clientRole === 'viewer') {
      const reason = clientSlot !== null ? `(gamepad-only slot ${clientSlot})` : "(no slot)";
      console.log(`Role is 'viewer' ${reason}. Detaching context to disable mouse/keyboard/touch.`);
      inputInstance.detach_context();
  }
  window.webrtcInput = inputInstance;
  inputInstance.setDisplayLayouts(latestDisplayLayouts, displayId);
  applyEffectiveCursorSetting();
  inputToggles.applyAll();
  applyTrackpadSpeed();
  inputInstance.setTouchScrollMode(touchScroll);
  applyGamepadRumble();

  if (overlayInput) {
    // Module functions, so another call adds no second listener.
    overlayInput.addEventListener('pointerdown', wakeOnPress);
    overlayInput.addEventListener('contextmenu', noContextMenu);
  }

  /**
   * Sends the aligned, capped viewport size and restyles the canvas in auto
   * mode. A pinned primary fits its existing buffer locally. Secondary
   * displays still request their layout. A new request closes the decoder
   * until a key frame arrives and resets the divergence flag for the next
   * `stream_resolution`.
   */
  const handleResizeUI = (): void => {
    if (!initializationComplete) {
        return;
    }
    if (isSharedMode) {
        console.log("Shared mode: handleResizeUI (auto-resize logic) skipped.");
        if (manual_width && manual_height && manual_width > 0 && manual_height > 0) {
            applyManualCanvasStyle(manual_width, manual_height, true);
        }
        return;
    }
    if (window.manual_resolution) {
      console.log("handleResizeUI: Auto-resize skipped, manual resolution mode is active.");
      return;
    }
    if (window.enable_resize === false && displayId === 'primary') {
      fitPinnedCanvas();
      return;
    }

    console.log("handleResizeUI: Auto-resize triggered (e.g., by window resize event).");
    const windowResolution = inputInstance.getWindowResolution();
    const dpr = streamDensity();
    appliedStreamDensity = dpr;
    if (inputInstance && inputInstance.setStreamDensity) inputInstance.setStreamDensity(dpr);
    const [autoWidth, autoHeight] = capCssForStream(windowResolution[0], windowResolution[1], dpr);

    if (alignResolution(autoWidth * dpr) <= 0 || alignResolution(autoHeight * dpr) <= 0) {
      console.warn(`handleResizeUI: Calculated invalid dimensions (${autoWidth}x${autoHeight}). Skipping resize send.`);
      return;
    }

    clearAllVncStripeDecoders();
    sendResolutionToServer(autoWidth, autoHeight);
    resetCanvasStyle(autoWidth, autoHeight);
  };

  handleResizeUI_globalRef = handleResizeUI;
  // Every path that may mean another screen asks the watch first, so the new
  // screen's scaling is in force before the stream is sized for it.
  screenWatch?.stop();
  screenWatch = watchScreen(followScreenScaling);
  originalWindowResizeHandler = debounce((): void => { screenWatch?.check(); maybeFollowDpr(); handleResizeUI(); }, 500);

  /**
   * Re-runs the automatic resize when devicePixelRatio changes. The stream
   * resolution is logical size times DPR, but a DPR change alone (a window
   * dragged to a monitor of another density, an OS scaling change) fires no
   * resize event. While `scaling_dpi` sits on its automatic default it is
   * re-derived too, so the remote UI density follows the display the window
   * is on. A manual resolution shown exactly is laid out again instead, its
   * size on the page being its pixels over the ratio. matchMedia resolution
   * queries are one-shot at a given dppx, so the query is re-armed after
   * each change.
   */
  const watchDevicePixelRatio = (): void => {
    let mql: MediaQueryList | null = null;
    // What the poll compares against: the screen watch moves lastFollowedDpr on its own.
    let seenDpr = window.devicePixelRatio || 1;
    const onDprChange = (): void => {
      seenDpr = window.devicePixelRatio || 1;
      screenWatch?.check();
      maybeFollowDpr();
      directManualLocalScalingHandler();
      if (typeof handleResizeUI_globalRef === 'function') handleResizeUI_globalRef();
      arm();
    };
    const arm = (): void => {
      if (mql) { try { mql.removeEventListener('change', onDprChange); } catch (_) {} }
      const dpr = window.devicePixelRatio || 1;
      mql = window.matchMedia(`(resolution: ${dpr}dppx)`);
      mql.addEventListener('change', onDprChange, { once: true });
    };
    arm();
    // An emulated density change fires neither the query nor a resize;
    // a slow poll of the live value catches those too.
    setInterval((): void => { if ((window.devicePixelRatio || 1) !== seenDpr) onDprChange(); }, 1000);
  };
  watchDevicePixelRatio();

  if (isSharedMode) {
    console.log("Shared mode: Auto-resize event listener (originalWindowResizeHandler) NOT attached.");
  } else if (!window.manual_resolution) {
    console.log("initializeInput: Auto-resolution mode. Attaching 'resize' event listener for subsequent changes.");
    window.addEventListener('resize', originalWindowResizeHandler);
    const dpr = streamDensity();
    const initialWindowRes = inputInstance.getWindowResolution();
    const canResize = window.enable_resize !== false || displayId !== 'primary';
    let [currentAutoWidth, currentAutoHeight] = canResize
      ? capCssForStream(initialWindowRes[0], initialWindowRes[1], dpr)
      : initialWindowRes;
    if (alignResolution(currentAutoWidth * dpr) <= 0 || alignResolution(currentAutoHeight * dpr) <= 0) {
      console.warn(`initializeInput: Current auto-calculated dimensions are invalid (${currentAutoWidth}x${currentAutoHeight}). Defaulting canvas style to 1024x768 (logical) for initial setup. The resolution sent by onopen should prevail on the server.`);
      currentAutoWidth = 1024;
      currentAutoHeight = 768;
    }
    resetCanvasStyle(currentAutoWidth, currentAutoHeight);
    console.log(`initializeInput: Canvas style reset to reflect current auto-dimensions: ${currentAutoWidth}x${currentAutoHeight} (logical). Initial resolution was already sent by onopen.`);
  } else {
    console.log("initializeInput: Manual resolution mode active. Initial resolution already sent by onopen.");
    if (manual_width != null && manual_height != null && manual_width > 0 && manual_height > 0) {
      disableAutoResize();
    } else {
      console.warn("initializeInput: Manual mode is set, but manual_width/Height are invalid. Canvas might not display correctly.");
    }
  }

  if (overlayInput && !isSharedMode) {
    overlayInput.addEventListener('dragover', handleDragOver);
    overlayInput.addEventListener('drop', handleDrop);
  } else if (overlayInput && isSharedMode) {
    console.log("Shared mode: Drag/drop file upload listeners NOT attached to overlayInput.");
  } else {
    console.warn("initializeInput: overlayInput not found, cannot attach drag/drop listeners.");
  }

  console.log("Input system initialized.");
};

/**
 * The route playback takes to a chosen output device where the AudioContext
 * cannot choose one itself (`applyOutputDevice`): the context it was built
 * for, the MediaStreamAudioDestinationNode the context plays into, and the
 * `<audio>` element that plays that stream on the device.
 * @type
 */
let outputRoute: { context: AudioContext; destination: MediaStreamAudioDestinationNode; element: HTMLAudioElement; } | null = null;

/** Stops the media element a chosen output device was reached through. */
function releaseOutputRoute(): void {
  if (!outputRoute) return;
  try { outputRoute.element.pause(); } catch (e) { /* already stopped */ }
  outputRoute.element.srcObject = null;
  outputRoute = null;
}

/** How long a worklet's processor gets to hear that it ends, in ms: some render quanta of a running context. */
const WORKLET_END_MS = 50;

/**
 * Closes an AudioContext its worklet node goes with. Closing alone does not
 * end the node's processor, and an engine keeps a node whose processor may
 * still run, its context with it, for the life of the page; so the processor
 * is told to end first and is given the time to do so, a second in a hidden
 * tab, whose timers wait that long. It plays nothing from then on, so the
 * context that takes its place is built meanwhile.
 * @param context
 * @param node The context's worklet node, where it got one.
 */
async function closeWorkletContext(context: AudioContext, node: AudioWorkletNode | null): Promise<void> {
  if (node && context.state === 'running') {
    node.port.postMessage({ type: 'end' });
    await new Promise((resolve: (value: unknown) => void): number => setTimeout(resolve, WORKLET_END_MS));
  }
  if (context.state !== 'closed') await context.close();
}

/** The most recent output routing attempt, including a return to a prior device. */
let outputDeviceAttempt = 0;

/**
 * Routes playback to the preferred output device. Audio plays out of the
 * AudioContext, so this takes `AudioContext.setSinkId` where the engine has
 * it (applied once the context runs). Where it has not (Firefox, Safari) but a
 * media element can choose its sink, a chosen device is reached through one:
 * the context plays into a MediaStreamAudioDestinationNode that an `<audio>`
 * element plays on the device (`outputRoute`). The default device keeps the
 * direct path, which that element's own output buffer would only lengthen.
 * A sink change can finish after a newer choice; its completion checks
 * the preference again so the last choice wins.
 */
async function applyOutputDevice(): Promise<void> {
  const attempt = ++outputDeviceAttempt;
  const chosen = preferredOutputDeviceId && preferredOutputDeviceId !== 'default';
  const supportsSinkId = typeof AudioContext !== 'undefined' && 'setSinkId' in AudioContext.prototype;
  if (!supportsSinkId) {
    if (outputRoute && outputRoute.context !== audioContext) releaseOutputRoute();
    if (!audioContext || !audioGainNode) return;
    if (!chosen) {
      if (outputRoute) {
        audioGainNode.disconnect();
        audioGainNode.connect(audioContext.destination);
        releaseOutputRoute();
      }
      return;
    }
    if (typeof HTMLMediaElement === 'undefined' || !('setSinkId' in HTMLMediaElement.prototype)) {
      console.warn("Browser does not support setSinkId, cannot apply output device preference.");
      return;
    }
    try {
      if (!outputRoute) {
        const destination = audioContext.createMediaStreamDestination();
        try { destination.channelCount = getAudioChannelCount(); } catch (e) { /* stays stereo */ }
        const element = new Audio();
        element.srcObject = destination.stream;
        outputRoute = { context: audioContext, destination, element };
      }
      const route = outputRoute;
      const device = preferredOutputDeviceId!;
      try {
        await route.element.setSinkId(device);
        if (outputRoute !== route) return;
        if (attempt !== outputDeviceAttempt) {
          if (preferredOutputDeviceId !== device) await applyOutputDevice();
          return;
        }
        audioGainNode.disconnect();
        audioGainNode.connect(route.destination);
        await route.element.play();
        if (outputRoute !== route || attempt !== outputDeviceAttempt) return;
        console.log(`Playback output set to device: ${device} (through a media element)`);
      } catch (err) {
        if (outputRoute !== route || attempt !== outputDeviceAttempt) return;
        throw err;
      }
    } catch (err) {
      console.error(`Error routing playback to output device (ID: ${preferredOutputDeviceId}): ${String(errorName(err))}`, err);
      if (audioContext && audioGainNode) {
        audioGainNode.disconnect();
        audioGainNode.connect(audioContext.destination);
      }
      releaseOutputRoute();
    }
    return;
  }
  const context = audioContext;
  if (!chosen) {
    if (!context?.sinkId) {
      console.log("No preferred output device set, using default.");
      return;
    }
    try {
      await context.setSinkId('');
      if (audioContext === context && preferredOutputDeviceId && preferredOutputDeviceId !== 'default') await applyOutputDevice();
      else if (audioContext === context && attempt === outputDeviceAttempt) console.log('Playback AudioContext output set back to the default device.');
    } catch (err) {
      if (audioContext === context && attempt === outputDeviceAttempt) console.error(`Error setting the default sink on Playback AudioContext: ${String(errorName(err))}`, err);
    }
    return;
  }
  if (context) {
    if (context.state === 'running') {
      const device = preferredOutputDeviceId!;
      try {
        await context.setSinkId(device);
        if (audioContext === context && preferredOutputDeviceId !== device) await applyOutputDevice();
        else if (audioContext === context && attempt === outputDeviceAttempt) console.log(`Playback AudioContext output set to device: ${device}`);
      } catch (err) {
        if (audioContext === context && attempt === outputDeviceAttempt) console.error(`Error setting sinkId on Playback AudioContext (ID: ${device}): ${String(errorName(err))}`, err);
      }
    } else {
      console.warn(`Playback AudioContext not running (state: ${context.state}), cannot set sinkId yet.`);
    }
  } else {
    console.log("Playback AudioContext doesn't exist yet, sinkId will be applied on initialization.");
  }
}

window.addEventListener('message', receiveMessage, false);

/** Whether the pads' motion goes to the session: where it takes it, while this page polls gamepads. */
function gamepadMotionWanted(): boolean {
  return serverGamepadMotion && (isSharedMode || isGamepadEnabled);
}

/** Applies the gamepad toggle to the manager's polling and to motion; a shared page always polls. */
function applyGamepadPolling(): void {
  if (window.webrtcInput) window.webrtcInput.setGamepadMotion(gamepadMotionWanted());
  const manager = window.webrtcInput && window.webrtcInput.gamepadManager;
  if (!manager) {
    console.warn("Client: window.webrtcInput.gamepadManager not found; cannot apply the gamepad toggle.");
    return;
  }
  if (isSharedMode || isGamepadEnabled) {
    manager.enable();
    console.log(isSharedMode ? "Shared mode: GamepadManager polling stays active." : "Gamepad toggle ON. Enabling GamepadManager polling.");
  } else {
    manager.disable();
    console.log("Gamepad toggle OFF. Disabling GamepadManager polling.");
  }
}

/**
 * Applies the session's start policy from a connection's first
 * server_settings payload: the `*_on_start` settings say which pipelines
 * this page starts with. Only a session owner's primary display page is
 * governed (a shared viewer cannot switch video or audio on, and a second
 * display page exists to show its display; where it goes on to the primary,
 * audio off at the start stays off there), and a pipeline the user already
 * toggled keeps that choice. Video and audio off are applied before anything
 * was requested, and the server starts neither for this page; audio starts
 * off as well where the page's policy refuses workers (`workersBlocked`),
 * since its decoder runs in one; the
 * microphone and webcam start their uplinks; the gamepad policy seeds a
 * toggle the browser has not persisted. A dashboard shows gamepads on until
 * told, so any page that has them off says so.
 * @param serverSettings
 */
function applyStartPolicy(serverSettings: Record<string, ServerSettingEntry>): void {
  if (isSharedMode) return;
  const setting = (key: string): ServerSettingEntry | null => (serverSettings && serverSettings[key]) || null;
  const startsOn = (key: string, fallback: boolean): boolean => {
    const s = setting(key);
    return (s && typeof s.value === 'boolean') ? s.value : fallback;
  };
  const lockedOff = (key: string): boolean => {
    const s = setting(key);
    return !!(s && s.value === false && s.locked);
  };
  const untouched = (pipeline: string): boolean => !pipelinesToggledByUser.has(pipeline);
  if (displayId !== 'primary') {
    if (untouched('audio') && !startsOn('audio_on_start', true)) audioPausedForSecondary = false;
    if (!isGamepadEnabled) postSidebarButtonUpdate();
    return;
  }
  let sidebarChanged = false;
  if (untouched('video') && !startsOn('video_on_start', true) && isVideoPipelineActive) {
    isVideoPipelineActive = false;
    hideStreamOverlay();
    window.postMessage({ type: 'pipelineStatusUpdate', video: false }, window.location.origin);
    sidebarChanged = true;
  }
  // audio_enabled=false wins: the held START_AUDIO still goes out so the
  // server's AUDIO_DISABLED reply tears the workers down.
  const audioDisabledByServer = startsOn('audio_enabled', true) === false;
  if (untouched('audio') && (!startsOn('audio_on_start', true) || workersBlocked()) && !audioDisabledByServer && isAudioPipelineActive) {
    isAudioPipelineActive = false;
    window.postMessage({ type: 'pipelineStatusUpdate', audio: false }, window.location.origin);
    if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: false } });
    if (websocket && websocket.setAudioActive) websocket.setAudioActive(false);
    sidebarChanged = true;
  }
  if (untouched('microphone') && !startsOn('microphone_on_demand', false) && startsOn('microphone_on_start', false)
      && microphoneEnabled && !lockedOff('microphone_enabled')) {
    void startMicrophoneCapture();
  }
  if (untouched('webcam') && !startsOn('webcam_on_demand', false) && startsOn('webcam_on_start', false)
      && webcamEnabled && !lockedOff('webcam_enabled')) {
    startWebcamCapture();
  }
  const gamepadStored = window.localStorage.getItem(`${storageAppName}_isGamepadEnabled`) !== null;
  if (untouched('gamepad') && !gamepadStored) {
    const wanted = startsOn('gamepad_on_start', true);
    if (isGamepadEnabled !== wanted) {
      isGamepadEnabled = wanted;
      applyGamepadPolling();
    }
  }
  if (sidebarChanged || !isGamepadEnabled) postSidebarButtonUpdate();
}

/** Posts `sidebarButtonStatusUpdate` with the state of every pipeline toggle to the dashboards. */
function postSidebarButtonUpdate(): void {
  const updatePayload = {
    type: 'sidebarButtonStatusUpdate',
    video: isVideoPipelineActive,
    audio: isAudioPipelineActive,
    microphone: isMicrophoneActive,
    webcam: isWebcamActive,
    gamepad: isGamepadEnabled,
    midi: midi.held()
  };
  console.log('Posting sidebarButtonStatusUpdate:', updatePayload);
  window.postMessage(updatePayload, window.location.origin);
}

/**
 * Handles the window messages the dashboards post to the core (same origin
 * only): volume and mute, local scaling, the virtual keyboard, CSS scaling,
 * anti-aliasing, cursor rendering, manual resolution and its reset, pipeline
 * and gamepad control, audio device selection, stream commands, clipboard
 * pushes, and the `getStats` and `settings` requests. See the module
 * docblock for the full vocabulary. A `setUseCssScaling` with `persist:
 * false` is server-authored and leaves the user's stored key untouched; the
 * resolution paths honor `enable_resize=false`, which pins the primary's
 * resolution server-side while a secondary stays resizable; and
 * `clipboardImageUpdate` reports every skip so a dead click never reads as a
 * bug.
 * @param event
 */
function receiveMessage(event: Pick<MessageEvent<DashboardMessage>, 'origin' | 'data'> & Partial<Pick<MessageEvent, 'source'>>): void {
  if (event.origin !== window.location.origin) {
    console.warn(`Received message from unexpected origin: ${event.origin}. Expected ${window.location.origin}. Ignoring.`);
    return;
  }
  const message = event.data;
  if (typeof message !== 'object' || message === null) {
    console.warn('Received non-object message via window.postMessage:', message);
    return;
  }
  if (!message.type) {
    console.warn('Received message without a type property:', message);
    return;
  }
  if (inputToggles.pick(message.type, message.value) || mediaKeys.pick(message.type, message.value)
    || mediaPlayer.pick(message.type, message.value) || mediaPlayer.control(message)
    || agents.control(message)
    || midi.pick(message.type, message.value)) return;
  switch (message.type) {
    case 'machineButton':
      if (websocket && websocket.readyState === WebSocket.OPEN) websocket.send(`vm,${String(message.value)}`);
      break;
    case 'switchDisplay':
      if (typeof message.displayId === 'string' && isDisplayId(message.displayId)) {
        switchDisplayInPlace(message.displayId, typeof message.position === 'string' ? message.position : undefined);
      }
      break;
    case 'setVolume':
      if (typeof message.value === 'number' && audioGainNode) {
        currentVolume = Math.max(0, Math.min(1, message.value));
        playbackMuted = false;
        audioGainNode.gain.setValueAtTime(currentVolume, audioContext!.currentTime);
      }
      break;
    case 'setMute':
      if (typeof message.value === 'boolean' && audioGainNode) {
        playbackMuted = message.value;
        audioGainNode.gain.setValueAtTime(playbackMuted ? 0 : currentVolume, audioContext!.currentTime);
      }
      break;
    case 'sidebarVisibilityChanged':
      // Accepted for frontends to signal; the core has nothing to throttle.
      break;
    case 'statsOpen':
      streamStats.setOpen(message.open!);
      break;
    case 'setScaleLocally':
      if (isSharedMode) {
        console.log("Shared mode: setScaleLocally message ignored (forced true behavior).");
        break;
      }
      if (typeof message.value === 'boolean') {
        scaleLocallyManual = message.value;
        setBoolParam('scaleLocallyManual', scaleLocallyManual);
        console.log(`Set scaleLocallyManual to ${scaleLocallyManual} and persisted.`);
        if (window.manual_resolution && manual_width !== null && manual_height !== null) {
          console.log("Applying new scaling style in manual mode.");
          applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
        }
      } else {
        console.warn("Invalid value received for setScaleLocally:", message.value);
      }
      break;
    case 'setSynth':
      if (window.webrtcInput && typeof window.webrtcInput.setSynth === 'function') {
        window.webrtcInput.setSynth(message.value === true);
      }
      break;
    case 'showVirtualKeyboard': {
      if (isSharedMode) {
        console.log("Shared mode: showVirtualKeyboard message ignored.");
        break;
      }
      if (!showVirtualKeyboard(document.getElementById('overlayInput'))) {
        console.error("Could not find #keyboard-input-assist element to focus.");
      }
      break;
    }
    case 'setUseCssScaling':
      if (typeof message.value === 'boolean') {
        const changed = useCssScaling !== message.value;
        useCssScaling = message.value;
        if (message.persist !== false) {
          setBoolParam('useCssScaling', useCssScaling);
        }
        console.log(`Set useCssScaling to ${useCssScaling}${message.persist === false ? '.' : ' and persisted.'}`);

        if (window.webrtcInput && typeof window.webrtcInput.updateCssScaling === 'function') {
          window.webrtcInput.updateCssScaling(useCssScaling);
        }
        followStreamDensity();
        if (changed) {
          updateCanvasImageRendering();
          if (window.manual_resolution && manual_width != null && manual_height != null) {
            sendResolutionToServer(manual_width, manual_height);
            applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
          } else if (!isSharedMode) {
            if (window.enable_resize !== false || displayId !== 'primary') {
              const currentWindowRes = window.webrtcInput ? window.webrtcInput.getWindowResolution() : [window.innerWidth, window.innerHeight];
              const [autoWidth, autoHeight] = capCssForStream(currentWindowRes[0], currentWindowRes[1], streamDensity());
              sendResolutionToServer(autoWidth, autoHeight);
              resetCanvasStyle(autoWidth, autoHeight);
            }
          } else {
             if (manual_width && manual_height) {
                applyManualCanvasStyle(manual_width, manual_height, true);
             }
          }
          sendFullSettingsUpdateToServer('useCssScaling changed');
        }
      } else {
        console.warn("Invalid value received for setUseCssScaling:", message.value);
      }
      break;
    case 'setAntiAliasing':
      if (typeof message.value === 'boolean') {
        const changed = antiAliasingEnabled !== message.value;
        antiAliasingEnabled = message.value;
        setBoolParam('antiAliasingEnabled', antiAliasingEnabled);
        console.log(`Set antiAliasingEnabled to ${antiAliasingEnabled} and persisted.`);
        if (changed) {
          updateCanvasImageRendering();
          syncSinkToCanvasStyle();
        }
      } else {
        console.warn("Invalid value received for setAntiAliasing:", message.value);
      }
      break;
    case 'setUseBrowserCursors':
      if (typeof message.value === 'boolean') {
        use_browser_cursors = message.value;
        setBoolParam('use_browser_cursors', use_browser_cursors);
        console.log(`Set use_browser_cursors to ${use_browser_cursors} and persisted.`);
        applyEffectiveCursorSetting();
      } else {
        console.warn("Invalid value received for setUseBrowserCursors:", message.value);
      }
      break;
    case 'setTrackpadSpeed':
      if (typeof message.value === 'number' && Number.isFinite(message.value)) {
        trackpadSpeed = message.value;
        setStringParam('trackpad_speed', String(trackpadSpeed));
        applyTrackpadSpeed();
      } else {
        console.warn("Invalid value received for setTrackpadSpeed:", message.value);
      }
      break;
    case 'setTouchScroll':
      if (typeof message.value === 'boolean') {
        touchScroll = message.value;
        setBoolParam(TOUCH_SCROLL_KEY, touchScroll);
        window.webrtcInput?.setTouchScrollMode(touchScroll);
      }
      break;
    case 'setGamepadRumble':
      if (typeof message.value === 'boolean') {
        gamepadRumble = message.value;
        setBoolParam('gamepad_rumble', gamepadRumble);
        applyGamepadRumble();
      } else {
        console.warn("Invalid value received for setGamepadRumble:", message.value);
      }
      break;
    case 'setManualResolution': {
      if (isSharedMode) {
        console.log("Shared mode: setManualResolution message ignored.");
        break;
      }
      if (window.enable_resize === false && displayId === 'primary') {
        console.log("setManualResolution ignored: the server keeps this display's size (enable_resize=false).");
        break;
      }
      const width = Number.parseInt(String(message.width), 10);
      const height = Number.parseInt(String(message.height), 10);
      if (Number.isNaN(width) || width <= 0 || Number.isNaN(height) || height <= 0) {
        console.error('Received invalid width/height for setManualResolution:', message);
        break;
      }
      console.log(`Setting manual resolution: ${width}x${height} (logical)`);
      window.manual_resolution = true;
      manual_width = alignResolution(width);
      manual_height = alignResolution(height);
      console.log(`Rounded logical resolution to even numbers: ${manual_width}x${manual_height}`);
      releaseHeldSettings(prefixedStorageKey, ['manual_resolution', 'manual_width', 'manual_height']);
      setIntParam('manual_width', manual_width);
      setIntParam('manual_height', manual_height);
      setBoolParam('manual_resolution', true);
      disableAutoResize();
      followDerivedDpi('manual resolution set');
      sendResolutionToServer(manual_width, manual_height);
      // The DPI the desktop is asked for turns on whether the resolution is
      // manual and, on its automatic default, on the resolution itself, so the
      // flip carries the new answer.
      sendFullSettingsUpdateToServer('manual resolution set');
      applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
      if (isVideoEncoder(currentEncoderMode)) {
        console.log("Clearing VNC stripe decoders due to manual resolution change.");
        clearAllVncStripeDecoders();
        if (canvasContext) canvasContext.setTransform(1, 0, 0, 1, 0, 0);
        canvasContext!.clearRect(0, 0, canvas!.width, canvas!.height);
      }
      break;
    }
    case 'resetResolutionToWindow':
      if (isSharedMode) {
        console.log("Shared mode: resetResolutionToWindow message ignored.");
        break;
      }
      console.log("Resetting resolution to window size.");
      window.manual_resolution = false;
      manual_width = null;
      manual_height = null;
      releaseHeldSettings(prefixedStorageKey, ['manual_resolution', 'manual_width', 'manual_height']);
      setIntParam('manual_width', null);
      setIntParam('manual_height', null);
      setBoolParam('manual_resolution', false);
      if (window.enable_resize !== false || displayId !== 'primary') {
        const currentWindowRes = window.webrtcInput ? window.webrtcInput.getWindowResolution() : [window.innerWidth, window.innerHeight];
        const [autoWidth, autoHeight] = capCssForStream(currentWindowRes[0], currentWindowRes[1], streamDensity());
        resetCanvasStyle(autoWidth, autoHeight);
        if (isVideoEncoder(currentEncoderMode)) {
          console.log("Clearing VNC stripe decoders due to resolution reset to window.");
          clearAllVncStripeDecoders();
          if (canvasContext) canvasContext.setTransform(1, 0, 0, 1, 0, 0);
          canvasContext!.clearRect(0, 0, canvas!.width, canvas!.height);
        }
      }
      // Before the auto path resumes: it builds its request from the pick, so
      // a re-derivation behind it would leave the stream at the old one.
      followDerivedDpi('manual resolution cleared');
      enableAutoResize();
      sendFullSettingsUpdateToServer('manual resolution cleared');
      break;
    case 'settings':
      console.log('Received settings message:', message.settings);
      handleSettingsMessage(withoutHeldDerived(prefixedStorageKey, message.settings!, message.derived ?? []), false, true, message.derived);
      break;
    case 'getStats':
      console.log('Received getStats message.');
      sendStatsMessage();
      break;
    case 'pagePing':
      pagePings.ask(message.id, event.source, sendPagePing);
      break;
    case 'clipboardUpdateFromUI':
      console.log('Received clipboardUpdateFromUI message.');
      if (isSharedMode) {
        console.log("Shared mode: Clipboard write to server blocked.");
        break;
      }
      void sendExplicitClipboard(message.text!);
      break;
    case 'printRequest':
      printDocument(message.url!);
      break;
    case 'clipboardCopySecret':
      void incomingClipboard.copySecret();
      break;
    case 'clipboardImageUpdate': {
      if (isSharedMode) {
        console.log("Shared mode: Clipboard image write to server blocked.");
        notifyClipboardImageSkip('viewers cannot set the clipboard', 'clipboardSkipReadonly');
        break;
      }
      if (!message.imageBlob) {
        notifyClipboardImageSkip('no image selected', 'clipboardSkipNoImage');
        break;
      }
      if (!enable_binary_clipboard) {
        notifyClipboardImageSkip('image clipboard is disabled on the server (enable_binary_clipboard)', 'clipboardSkipBinaryDisabled');
        break;
      }
      // Recorded here, not after the blob is read: the file picker's own
      // refocus fires a clipboard read that must already see this push.
      sendExplicitClipboard(
        message.imageBlob, message.imageBlob.type || 'image/png', notifyClipboardImageSkip
      ).catch((e: Error): void => {
        console.warn('Failed to send uploaded clipboard image:', e);
        notifyClipboardImageSkip('send failed: ' + e.message, 'clipboardSkipSendFailed');
      });
      break;
    }
    case 'pipelineStatusUpdate': {
      console.log('Received pipelineStatusUpdate message:', message);
      let stateChangedFromStatus = false;
      if (message.video !== undefined && isVideoPipelineActive !== message.video) {
        isVideoPipelineActive = message.video;
        stateChangedFromStatus = true;
      }
      if (message.audio !== undefined && isAudioPipelineActive !== message.audio) {
        isAudioPipelineActive = message.audio;
        stateChangedFromStatus = true;
      }
      if (message.microphone !== undefined && isMicrophoneActive !== message.microphone) {
        isMicrophoneActive = message.microphone;
        stateChangedFromStatus = true;
      }
      if (message.gamepad !== undefined && isGamepadEnabled !== message.gamepad) {
        isGamepadEnabled = message.gamepad;
        stateChangedFromStatus = true;
      }
      if (stateChangedFromStatus) {
        postSidebarButtonUpdate();
      }
      break;
    }
    case 'pipelineControl': {
      console.log(`Received pipeline control message: pipeline=${message.pipeline}, enabled=${message.enabled}`);
      const pipeline = message.pipeline;
      const desiredState = message.enabled!;
      let wsMessage = '';

      if (pipeline === 'video') {
        if (isSharedMode) {
          console.log("Shared mode: Video pipelineControl blocked.");
          break;
        }
        pipelinesToggledByUser.add('video');
        if (isVideoPipelineActive !== desiredState) {
          isVideoPipelineActive = desiredState;
          wsMessage = desiredState ? 'START_VIDEO' : 'STOP_VIDEO';

          if (!desiredState) {
            console.log("Client: STOP_VIDEO requested via pipelineControl. Clearing canvas visually. Server will send PIPELINE_RESETTING for full state reset.");
            if (canvasContext && canvas) {
              try {
                canvasContext.setTransform(1, 0, 0, 1, 0, 0);
                canvasContext.clearRect(0, 0, canvas.width, canvas.height);
              } catch (e) { console.error("Error clearing canvas on STOP_VIDEO request:", e); }
            }
          } else {
            console.log("Client: START_VIDEO requested via pipelineControl. Clearing canvas visually. Server will send PIPELINE_RESETTING for full state reset.");
             if (canvasContext && canvas) {
                try {
                    canvasContext.setTransform(1, 0, 0, 1, 0, 0);
                    canvasContext.clearRect(0, 0, canvas.width, canvas.height);
                } catch (e) { console.error("Error clearing canvas on START_VIDEO request:", e); }
            }
          }
        }
      } else if (pipeline === 'audio') {
        if (isSharedMode) {
            console.log("Shared mode: Audio pipeline control blocked.");
            break;
        }
        if (displayId !== 'primary') {
            console.log("Secondary display: Audio control blocked.");
            break;
        }
        if (!audioEnabled) {
          console.log("Audio is disabled. Audio pipeline control blocked.");
          break;
        }
        if (desiredState && workersBlocked()) {
          console.warn("[Main] The page's Content-Security-Policy refuses workers; audio, decoded in one, stays off.");
          break;
        }
        pipelinesToggledByUser.add('audio');
        if (isAudioPipelineActive !== desiredState) {
          isAudioPipelineActive = desiredState;
          wsMessage = desiredState ? 'START_AUDIO' : 'STOP_AUDIO';
          if (audioDecoderWorker) {
            audioDecoderWorker.postMessage({
              type: 'updatePipelineStatus',
              data: {
                isActive: isAudioPipelineActive
              }
            });
          }
          if (websocket && websocket.setAudioActive) websocket.setAudioActive(isAudioPipelineActive);
        }
      } else if (pipeline === 'microphone') {
        if (isSharedMode) {
          console.log("Shared mode: Microphone control blocked.");
          break;
        }
        if (!microphoneEnabled) {
          console.log("Microphone is disabled. Microphone pipeline control blocked.");
          break;
        }
        pipelinesToggledByUser.add('microphone');
        micDemandRefused = false;
        lastInputDeviceId = undefined;
        if (desiredState) {
          void startMicrophoneCapture();
        } else {
          stopMicrophoneCapture();
        }
      } else if (pipeline === 'webcam') {
        if (isSharedMode) {
          console.log("Shared mode: Webcam control blocked.");
          break;
        }
        if (!webcamEnabled) {
          console.log("Webcam is disabled. Webcam pipeline control blocked.");
          break;
        }
        pipelinesToggledByUser.add('webcam');
        webcamDemandRefused = false;
        if (desiredState) {
          startWebcamCapture();
        } else {
          stopWebcamCapture();
        }
      } else {
        console.warn(`Received pipelineControl message for unknown pipeline: ${pipeline}`);
      }

      if (wsMessage && websocket && websocket.readyState === WebSocket.OPEN) {
        try {
          websocket.send(wsMessage);
          console.log(`Sent command to server via WebSocket: ${wsMessage}`);
        } catch (e) {
          console.error(`Error sending ${wsMessage} to WebSocket:`, e);
        }
      }
      break;
    }
    case 'audioDeviceSelected': {
      console.log('Received audioDeviceSelected message:', message);
      if (isSharedMode && message.context === 'input') {
          console.log("Shared mode: Audio input device selection ignored.");
          break;
      }
      if (!audioEnabled) {
          console.log("Audio control flag is disabled. Audio device selection blocked.");
          break;
      }
      const {
        context, deviceId
      } = message;
      if (!deviceId) {
        console.warn("Received audioDeviceSelected message without a deviceId.");
        break;
      }
      if (context === 'input') {
        preferredInputDeviceId = deviceId;
        if (isMicrophoneActive) {
          stopMicrophoneCapture();
          microphoneSwitchTimer = setTimeout((): void => {
            microphoneSwitchTimer = null;
            void startMicrophoneCapture();
          }, 150);
        }
      } else if (context === 'output') {
        preferredOutputDeviceId = deviceId;
        void applyOutputDevice();
      } else {
        console.warn(`Unknown context in audioDeviceSelected message: ${context}`);
      }
      break;
    }
    case 'gamepadControl': {
      console.log(`Received gamepad control message: enabled=${message.enabled}`);
      const newGamepadState = message.enabled!;
      pipelinesToggledByUser.add('gamepad');
      if (isGamepadEnabled !== newGamepadState) {
        isGamepadEnabled = newGamepadState;
        setBoolParam('isGamepadEnabled', isGamepadEnabled);
        postSidebarButtonUpdate();
        applyGamepadPolling();
      }
      break;
    }
    case 'requestFullscreen':
      enterFullscreen(false);
      break;
    case 'requestGamingMode':
      enterFullscreen(true);
      break;
    case 'command':
      if (isSharedMode) {
        console.log("Shared mode: Arbitrary command sending to server blocked.");
        break;
      }
      if (!serverCommandEnabled) {
        console.log("Command sending suppressed: server has command_enabled=false; not sending 'cmd,'.");
        break;
      }
      if (typeof message.value === 'string') {
        const commandString = message.value;
        console.log(`Received 'command' message with value: "${commandString}". Forwarding to WebSocket.`);
        if (websocket && websocket.readyState === WebSocket.OPEN) {
          try {
            websocket.send(`cmd,${commandString}`);
            console.log(`Sent command to server via WebSocket: cmd,${commandString}`);
          } catch (e) {
            console.error('Failed to send command via WebSocket:', e);
          }
        } else {
          console.warn('Cannot send command: WebSocket is not open or not available.');
        }
      } else {
        console.warn("Received 'command' message without a string value:", message);
      }
      break;
    case 'apps':
      // The apps panel's request (`lib/app-commands.ts`), held to the same permission as a command.
      if (isSharedMode || !serverCommandEnabled) break;
      if (message.value && typeof message.value === 'object' && websocket && websocket.readyState === WebSocket.OPEN) {
        websocket.send(`apps,${JSON.stringify(message.value)}`);
      }
      break;
    case 'requestKeyframe':
      if (!isSharedMode && !isVideoPipelineActive) break;
      requestKeyframe(false, true);
      break;
    case 'touchinput:trackpad':
      if (window.webrtcInput && typeof window.webrtcInput.setTrackpadMode === 'function') {
        trackpadMode = true;
        setBoolParam('trackpadMode', true);
        window.webrtcInput.setTrackpadMode(true);
      }
      break;
    case 'touchinput:touch':
      if (window.webrtcInput && typeof window.webrtcInput.setTrackpadMode === 'function') {
        trackpadMode = false;
        setBoolParam('trackpadMode', false);
        window.webrtcInput.setTrackpadMode(false);
      }
      break;
    default:
      break;
  }
}

/**
 * Tells the dashboard why a clipboard-image upload was skipped, in the
 * `fileUpload` warning channel transfer warnings already use.
 * @param reason Human-readable reason.
 * @param code Translation key the dashboards map to a localized message.
 */
function notifyClipboardImageSkip(reason: string, code: string): void {
  console.warn('Clipboard image upload skipped: ' + reason);
  window.postMessage({
    type: 'fileUpload',
    payload: { status: 'warning', fileName: 'clipboard-image', message: reason, code },
  }, window.location.origin);
}

/**
 * Tells the dashboard that a server image never reached the local clipboard.
 *
 * The panel shows nothing of an inbound image but this notice, so a write the
 * browser refuses would otherwise read as the feature not working at all.
 * @param error What the write threw.
 */
function notifyClipboardImageWriteFailed(error: Error): void {
  const reason = localClipboardBlocker() || (error && error.message) || String(error);
  console.error('Failed to write the session image to the local clipboard:', error);
  window.postMessage({
    type: 'fileUpload',
    payload: {
      status: 'warning', fileName: 'clipboard-image', message: reason,
      code: 'clipboardImageWriteFailed',
    },
  }, window.location.origin);
}

/**
 * Sends local clipboard content to the server as a chunked transfer
 * (lib/clipboard-worker-bridge.ts, the same wire protocol and worker offload
 * as the WebRTC core), gated on the clipboard-in setting and the change-only
 * sync. A bufferedAmount backpressure gate keeps a burst from starving the
 * microphone and input on the same socket; only a completed transfer marks
 * the content synced, so an aborted one stays re-sendable. The session takes a
 * transfer from the connection that announced it alone, so one begun ends as
 * the page goes over to another. A newer send ends one still under way
 * (`startSend`).
 * @param data Text, or image bytes.
 * @param [mimeType] Forced to `text/plain` for text.
 * @param [onSkip] Called with reason and code when nothing was sent.
 */
async function sendClipboardData(data: string | ArrayBuffer | Uint8Array, mimeType: string = 'text/plain', onSkip: ClipboardSkip | null = null): Promise<void> {
    const skip = (reason: string, code: string): void => { if (onSkip) onSkip(reason, code); };
    if (window.clipboard_enabled === undefined) {
        skip('the session has not reported its clipboard policy yet', 'clipboardSkipNotConnected');
        return;
    }
    if (!window.clipboard_enabled) {
        skip('the server has the clipboard turned off', 'clipboardSkipDisabled');
        return;
    }
    if (!clipboard_in_enabled) {
        skip('the client-to-session clipboard is turned off', 'clipboardSkipInDisabled');
        return;
    }
    if (!websocket || websocket.readyState !== WebSocket.OPEN) {
        console.warn('Cannot send clipboard data: WebSocket is not open.');
        skip('not connected', 'clipboardSkipNotConnected');
        return;
    }
    const isBinary = data instanceof ArrayBuffer || data instanceof Uint8Array;
    let dataBytes;
    if (isBinary) {
        dataBytes = new Uint8Array(data);
    } else {
        dataBytes = new TextEncoder().encode(data);
        mimeType = 'text/plain';
    }
    // Taken before the digest, so an older copy still being digested cannot overtake a newer one.
    const isNewest = clipboardSync.startSend();
    // Binary content is compared by the digest the worker takes, so the page
    // does not walk a payload of any size to decide whether to send it.
    let subject: string | ArrayBuffer | Uint8Array<ArrayBufferLike> | ClipboardDigest = data;
    if (isBinary) {
        try {
            const { byteLength, hash } = await clipboardWorker.hashBytes(dataBytes.slice().buffer);
            subject = digestedPayload(byteLength, hash);
        } catch (_) { /* the worker is gone; the page's own hash still decides */ }
    }
    if (!clipboardSync.shouldSend(subject, mimeType)) {
        skip('already the current clipboard', 'clipboardSkipUnchanged');
        return;
    }
    let socket: SessionSocket | null = null;
    /** Whether the page is still on the open connection the first message went out on, or on any where none has. */
    const connected = (): boolean => websocket !== null && websocket.readyState === WebSocket.OPEN && (socket ?? websocket) === websocket;
    if (!connected()) {
        skip('not connected', 'clipboardSkipNotConnected');
        return;
    }
    clipboardSends++;
    await sendClipboardChunked(dataBytes, mimeType, {
        worker: clipboardWorker,
        send: (m: string): void => {
            if (!connected()) return;
            socket = websocket;
            socket!.send(m);
        },
        waitDrain: async (): Promise<boolean> => {
            while (connected()) {
                if (websocket!.bufferedAmount <= CLIPBOARD_BACKLOG_BYTES) return isNewest();
                await new Promise((resolve: (value: unknown) => void): number => setTimeout(resolve, CLIPBOARD_BACKLOG_POLL_MS));
            }
            return false;
        },
        chunkRawBytes: CLIPBOARD_CHUNK_SIZE,
        nextTid: (): number => ++clipboardTransferCounter,
    }).finally((): void => { clipboardSends--; });
    if (!isNewest()) {
        skip('replaced by a newer copy', 'clipboardSkipSendFailed');
    } else if (connected()) {
        clipboardSync.markSynced(subject, mimeType);
    } else {
        skip('connection lost during send', 'clipboardSkipSendFailed');
    }
}

/**
 * Applies a settings payload to the runtime and pushes the result to the
 * server. A dashboard-authored payload is persisted; a server-authored one
 * (the locked and overridden values replayed on every connect) is applied but
 * never written to the user's own keys, where it would outlive the lock and
 * masquerade as their pick. An encoder switch tears the decoders down and
 * asks for a keyframe once the server's restart settles, in case its restart
 * IDR beat the reset over the wire.
 * @param settings Keys named as the server knows them.
 * @param [fromServer]
 * @param [send] Whether the server is told.
 * @param [derived] The names no user picked, which leave a display shared with its owner as it is.
 */
function handleSettingsMessage(settings: Record<string, unknown>, fromServer?: boolean, send: boolean = true, derived: readonly string[] = []): void {
  if (!fromServer && settings.audio_target_buffer_ms !== undefined) {
    // The packets the size runs with are the display's: a pick of theirs like any other.
    const packet = audioPacketFor(lastServerSettings, Number(settings.audio_target_buffer_ms));
    if (packet !== null) settings = { ...settings, audio_frame_duration_ms: packet };
  }
  const storeInt = fromServer ? (): void => {} : setIntParam;
  const storeBool = fromServer ? (): void => {} : setBoolParam;
  const storeString = fromServer ? (): void => {} : setStringParam;
  if (!fromServer) releaseHeldSettings(prefixedStorageKey, Object.keys(settings));
  console.log('Applying settings:', settings);
  let settingsChanged = false;
  if (settings.framerate !== undefined) {
    const followsDisplay = settings.framerate === FRAMERATE_DISPLAY;
    if (!fromServer) {
      // A rate the user chose is tried as chosen; the decoder asks again if it cannot keep up.
      pagePace.reset();
      if (videoWorker) videoWorker.postMessage({ type: 'decodePaceReset' });
      if (decodePaceStream) forgetDecodePace(decodePaceStream);
      if (decodePace !== null) followDecodePace(null);
    }
    storeString('framerate', followsDisplay ? FRAMERATE_DISPLAY : String(Number.parseFloat(String(settings.framerate))));
    const rate = followsDisplay ? requestedStreamFramerate() : Number.parseFloat(String(settings.framerate));
    if (typeof rate === 'number' && Number.isFinite(rate)) {
      framerate = rate;
      framerateAsked = rate;
    }
    settingsChanged = true;
  }
  if (settings.webcam_encoder !== undefined) {
    const preference = String(settings.webcam_encoder);
    if (WEBCAM_ENCODER_PREFERENCES.includes(preference) && preference !== webcamEncoderPreference) {
      webcamEncoderPreference = preference;
      storeString('webcam_encoder', preference);
      if (webcamCapture) {
        stopWebcamCapture();
        startWebcamCapture();
      }
    }
  }
  if (settings.encoder !== undefined) {
    let newEncoderSetting = String(settings.encoder);
    // A server-authored value is applied as announced and the settings echo
    // runs the refusal ladder for it; a dashboard's is the user's pick, and
    // one this engine cannot decode takes the ladder's fallback at once.
    if (!fromServer) storeEncoderPick(newEncoderSetting);
    if (!fromServer && !canDecodeEncoder(newEncoderSetting)) {
      const fallback = fallbackEncoder(newEncoderSetting);
      console.warn(`This browser has no decoder for ${newEncoderSetting}; using the ${fallback} encoder.`);
      newEncoderSetting = fallback;
      storeFallbackEncoder(fallback, `no decoder for ${settings.encoder}`);
    }
    if (currentEncoderMode !== newEncoderSetting) {
        currentEncoderMode = newEncoderSetting;
        clearObservedDecodeFacts();
        syncDecodePaceForStream(currentDecodePaceStream(), send);
        updateVideoDivert();
        storeString('encoder', currentEncoderMode);
        settingsChanged = true;
        clearAllVncStripeDecoders();
        cleanupJpegStripeQueue();
        setTimeout((): void => {
            if (websocket && websocket.readyState === WebSocket.OPEN) {
                try {
                    websocket.send('REQUEST_KEYFRAME');
                    requests.keyframes++;
                } catch (e) { /* reconnect path covers it */ }
            }
        }, 1500);
    }
  }
  if (settings.video_crf !== undefined) {
    video_crf = Number.parseInt(String(settings.video_crf), 10);
    storeInt('video_crf', video_crf);
    settingsChanged = true;
  }
  if (settings.video_fullcolor !== undefined) {
    const nextFullcolor = !!settings.video_fullcolor;
    const fullcolorChanged = nextFullcolor !== video_fullcolor;
    video_fullcolor = nextFullcolor;
    storeBool('video_fullcolor', video_fullcolor);
    settingsChanged = true;
    clearAllVncStripeDecoders();
    if (fullcolorChanged) {
      clearObservedDecodeFacts();
      syncDecodePaceForStream(currentDecodePaceStream(), send);
    }
  }
  if (settings.video_10bit !== undefined) {
    const nextTenBit = !!settings.video_10bit;
    const tenBitChanged = nextTenBit !== video_10bit;
    video_10bit = nextTenBit;
    storeBool('video_10bit', video_10bit);
    settingsChanged = true;
    if (tenBitChanged) {
      clearObservedDecodeFacts();
      syncDecodePaceForStream(currentDecodePaceStream(), send);
    }
  }
  if (settings.video_streaming_mode !== undefined) {
    video_streaming_mode = !!settings.video_streaming_mode;
    storeBool('video_streaming_mode', video_streaming_mode);
    settingsChanged = true;
  }
  if (settings.jpeg_quality !== undefined) {
    jpeg_quality = Number.parseInt(String(settings.jpeg_quality), 10);
    storeInt('jpeg_quality', jpeg_quality);
    settingsChanged = true;
  }
  if (settings.paint_over_jpeg_quality !== undefined) {
    paint_over_jpeg_quality = Number.parseInt(String(settings.paint_over_jpeg_quality), 10);
    storeInt('paint_over_jpeg_quality', paint_over_jpeg_quality);
    settingsChanged = true;
  }
  if (settings.use_cpu !== undefined) {
    use_cpu = !!settings.use_cpu;
    storeBool('use_cpu', use_cpu);
    settingsChanged = true;
    clearAllVncStripeDecoders();
  }
  if (settings.cpu_encode_threading !== undefined) {
    cpu_encode_threading = !!settings.cpu_encode_threading;
    storeBool('cpu_encode_threading', cpu_encode_threading);
    if (!fromServer) postedExplicitOnly.add('cpu_encode_threading');
    settingsChanged = true;
  }
  if (settings.video_paintover_crf !== undefined) {
    video_paintover_crf = Number.parseInt(String(settings.video_paintover_crf), 10);
    storeInt('video_paintover_crf', video_paintover_crf);
    settingsChanged = true;
  }
  if (settings.video_paintover_burst_frames !== undefined) {
    video_paintover_burst_frames = Number.parseInt(String(settings.video_paintover_burst_frames), 10);
    storeInt('video_paintover_burst_frames', video_paintover_burst_frames);
    settingsChanged = true;
  }
  if (settings.use_paint_over_quality !== undefined) {
    use_paint_over_quality = !!settings.use_paint_over_quality;
    storeBool('use_paint_over_quality', use_paint_over_quality);
    if (!fromServer) postedExplicitOnly.add('use_paint_over_quality');
    settingsChanged = true;
  }
  if (settings.video_lossless_still !== undefined) {
    storeBool('video_lossless_still', !!settings.video_lossless_still);
    settingsChanged = true;
  }
  if (settings.scaling_dpi !== undefined) {
    scalingDPI = Number.parseInt(String(settings.scaling_dpi), 10);
    // Not stored: the localStorage pin is the dashboard's explicit slider pick;
    // the payload builder rides the live value either way.
    settingsChanged = true;
    if (useCssScaling && !window.manual_resolution && !isSharedMode
        && typeof handleResizeUI_globalRef === 'function') {
      handleResizeUI_globalRef();
    }
  }
  if (settings.enable_binary_clipboard !== undefined) {
    enable_binary_clipboard = !!settings.enable_binary_clipboard;
    storeBool('enable_binary_clipboard', enable_binary_clipboard);
    settingsChanged = true;
  }
  if (settings.keyboard_shortcuts !== undefined) {
    keyboardShortcuts = !!settings.keyboard_shortcuts;
    storeBool('keyboard_shortcuts', keyboardShortcuts);
    applyKeyboardShortcuts();
  }
  if (settings.clipboard_seamless !== undefined) {
    clipboard_seamless = !!settings.clipboard_seamless;
    storeBool('clipboard_seamless', clipboard_seamless);
  }
  if (settings.print_auto !== undefined) {
    printJobs.setAutomatic(settings.print_auto === true);
    storeBool('print_auto', !!settings.print_auto);
  }
  if (settings.clipboard_in_enabled !== undefined) {
    storeBool('clipboard_in_enabled', !!settings.clipboard_in_enabled);
    clipboard_in_enabled = clipboardDirectionOpen(lastServerSettings, 'in', String(!!settings.clipboard_in_enabled));
    settingsChanged = true;
  }
  if (settings.clipboard_out_enabled !== undefined) {
    storeBool('clipboard_out_enabled', !!settings.clipboard_out_enabled);
    clipboard_out_enabled = clipboardDirectionOpen(lastServerSettings, 'out', String(!!settings.clipboard_out_enabled));
    settingsChanged = true;
  }
  if (settings.use_css_scaling !== undefined) {
    const messageData = { type: 'setUseCssScaling', value: !!settings.use_css_scaling, persist: !fromServer };
    receiveMessage({ origin: window.location.origin, data: messageData });
  }
  if (settings.use_browser_cursors !== undefined) {
    // Only the setUseBrowserCursors message persists this value.
    use_browser_cursors = !!settings.use_browser_cursors;
    applyEffectiveCursorSetting();
  }
  // Only a dashboard pick persists a toggle.
  inputToggles.push(settings);
  mediaKeys.push(settings);
  mediaPlayer.push(settings);
  midi.push(settings);
  if (settings.debug !== undefined) {
    debug = settings.debug === true;
    // Persisted even when server-authored: the reload settles on the stored flag.
    setBoolParam('debug', debug);
    console.log(`Applied debug setting: ${debug}. Reloading...`);
    setTimeout((): void => { window.location.reload(); }, 700);
    return;
  }
  if (settings.rate_control_mode !== undefined) {
    rateControlMode = String(settings.rate_control_mode);
    storeString('rate_control_mode', rateControlMode);
    fetchLatestRCvalue(rateControlMode);
    settingsChanged = true;
  }
  if (settings.video_bitrate !== undefined) {
    videoBitrate = Number.parseInt(String(settings.video_bitrate), 10);
    storeInt('video_bitrate', videoBitrate);
    if (!fromServer) forgetCcStart(displayId);
    settingsChanged = true;
  }
  if (settings.audio_bitrate !== undefined) {
    audio_bitrate = Number.parseInt(String(settings.audio_bitrate), 10);
    storeInt('audio_bitrate', audio_bitrate);
    settingsChanged = true;
  }
  // The page's own, both: the server is not told, and other viewers of the display keep theirs.
  if (settings.audio_target_buffer_ms !== undefined) {
    window['audio_target_buffer_ms'] = Number(settings.audio_target_buffer_ms);
    storeString('audio_target_buffer_ms', String(settings.audio_target_buffer_ms));
    if (audioWorkletProcessorPort) audioWorkletProcessorPort.postMessage({ reserveMs: audioReserveMs() });
  }
  if (settings.audio_low_latency_hint !== undefined) {
    window['audio_low_latency_hint'] = !!settings.audio_low_latency_hint;
    storeBool('audio_low_latency_hint', !!settings.audio_low_latency_hint);
    refitAudio();
  }
  // The server codes and packs the audio; the player takes either from the packets themselves.
  for (const key of ['audio_codec', 'audio_frame_duration_ms']) {
    if (settings[key] === undefined) continue;
    storeString(key, String(settings[key]));
    settingsChanged = true;
  }
  // A quiet session sends nothing in the new coding until its next sound.
  if (settings.audio_codec !== undefined) noteAudioCoding(null);
  if (settings.force_aligned_resolution !== undefined) {
    force_aligned_resolution = !!settings.force_aligned_resolution;
    storeBool('force_aligned_resolution', force_aligned_resolution);
    settingsChanged = true;
  }
  if (settingsChanged && send) {
    sendFullSettingsUpdateToServer('handleSettingsMessage', fromServer ? null : Object.keys(settings).filter((name) => !derived.includes(name)));
  }
  if (settings.force_aligned_resolution !== undefined && !isSharedMode) {
    if (window.manual_resolution && manual_width != null && manual_height != null) {
      applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
    } else if (window.enable_resize !== false || displayId !== 'primary') {
      const currentWindowRes = window.webrtcInput ? window.webrtcInput.getWindowResolution() : [window.innerWidth, window.innerHeight];
      const [autoWidth, autoHeight] = capCssForStream(currentWindowRes[0], currentWindowRes[1], streamDensity());
      if (send && initialSettingsSent) {
        sendResolutionToServer(autoWidth, autoHeight);
      }
      resetCanvasStyle(autoWidth, autoHeight);
    }
  }
}

/**
 * Takes what this page's display streams with (`display_settings`), which the
 * server sends a page joining a display beside its owner, and the pages of a
 * display another one's pick changed: held for the tab, applied as the
 * server's word, and shown in the dashboards.
 * @param values
 */
function followDisplaySettings(values: Record<string, unknown>): void {
  if (isSharedMode) return;
  const changed = holdDisplaySettings(prefixedStorageKey, storageAppName, values,
    fallbackStamp('the settings of a display it shares'));
  if (Object.keys(changed).length === 0) return;
  console.log('[display] Streaming with what the display does:', changed);
  for (const [name, value] of Object.entries(changed)) window[name] = value;
  handleSettingsMessage(changed, true, false);
  if (changed.encoder !== undefined) settleServerEncoder(String(changed.encoder), lastServerSettings && lastServerSettings.encoder);
  if (lastServerSettings) window.postMessage({ type: 'serverSettings', payload: { ...lastServerSettings } }, window.location.origin);
}

/**
 * Re-reads the stored value the new rate-control mode governs (bitrate for
 * `cbr`, CRF for `crf`).
 * @param newMode
 */
function fetchLatestRCvalue(newMode: string): void {
  if (newMode === "cbr") {
    videoBitrate = getIntParam('video_bitrate', videoBitrate);
  } else if (newMode === "crf") {
    video_crf = getIntParam('video_crf', video_crf);
  }
};

/**
 * Posts a `stats` snapshot to the parent window: the stream's description on
 * both sides, the last second's figures where the stats are open, client fps,
 * buffers, and pipeline state.
 */
function sendStatsMessage(): void {
  const stats: Record<string, unknown> = {
    info: window.stream_info,
    client: window.stream_client,
    latest: window.stream_stats!.latest,
    clientFps: window.fps,
    audioBuffer: window.currentAudioBufferSize,
    audioUnderrunSamples: window.currentAudioUnderrunSamples,
    audioDropped: window.currentAudioDropped + window.currentAudioWorkletDropped,
    isVideoPipelineActive: isVideoPipelineActive,
    isAudioPipelineActive: isAudioPipelineActive,
    isMicrophoneActive: isMicrophoneActive,
    isWebcamActive: isWebcamActive,
  };
  stats.encoderName = currentEncoderMode;
  stats.video_fullcolor = video_fullcolor;
  stats.video_10bit = video_10bit;
  stats.video_streaming_mode = video_streaming_mode;
  window.parent.postMessage({
    type: 'stats',
    data: stats
  }, window.location.origin);
  console.log('Sent stats message via window.postMessage:', stats);
}

/**
 * Runs the connection: pre-flight checks and the page build, the clipboard
 * gesture wiring, the tab visibility handling, the paint loop, audio setup,
 * and the socket with its message dispatch, reconnect, and fallback paths.
 * Called once the document has loaded.
 */
function initWebsockets(): void {
  if (!runPreflightChecks()) {
    return;
  }
  if (!isSharedMode) {
    window.displayRefreshRate = null;
    displayRefresh = watchDisplayRefresh((rate: number): void => {
      window.displayRefreshRate = rate;
      window.postMessage({ type: 'displayRefresh', rate }, window.location.origin);
      followDisplayFramerate('display refresh');
    });
  }

  const pathname = getRoutePrefix() + '/';

  /** Focus and gesture local-to-server clipboard sync (lib/clipboard-sync.ts), sending only what changed locally. */
  localClipboardSender = createLocalClipboardSender({
    isChromium,
    getDeferredWriteInFlight: (): Promise<boolean> | null => deferredClipboardWriter.getInFlight(),
    isSharedMode: (): boolean => isSharedMode,
    canSync: (): boolean => !!window.clipboard_enabled && clipboard_seamless,
    canRead: (): boolean => !!clipboard_in_enabled,
    binaryEnabled: (): boolean => !!enable_binary_clipboard,
    sendClipboardData: (data: string | ArrayBuffer, mime: string | undefined, onSkip: ClipboardSkip | null | undefined): Promise<void> => sendClipboardData(data, mime, onSkip),
    clipboardSync,
  });
  const readLocalClipboardAndSend = (): Promise<void> => localClipboardSender!.readAndSend();
  const maybeSendInitialClipboard = (): Promise<void> => localClipboardSender!.maybeInitial();

  // Firefox and WebKit raise a paste prompt on every focus read, so only
  // Chromium reads on focus; every engine also reads on the paste gestures.
  if (isChromium) {
    window.addEventListener('focus', (): void => { void readLocalClipboardAndSend(); });
  }

  /** Paste-ordering hold and the copy/paste gestures (lib/clipboard-sync.ts); only the gates and the send are per-core. */
  const clipboardGestures = createClipboardGestures({
    isChromium,
    clipboardSync,
    sendClipboardData: (data: string | ArrayBuffer, mime: string | undefined, onSkip: ClipboardSkip | null | undefined): Promise<void> => sendClipboardData(data, mime, onSkip),
    canSync: (): boolean => !isSharedMode && !!window.clipboard_enabled && clipboard_seamless,
    canRead: (): boolean => !!clipboard_in_enabled,
    canWrite: (): boolean => !!clipboard_out_enabled,
    binaryEnabled: (): boolean => !!enable_binary_clipboard,
    getSendInFlight: (): Promise<void> | null => localClipboardSender!.getSendInFlight(),
    getDeferredWriteLanding: (): Promise<boolean> | null => deferredClipboardWriter.getLanding(),
    hasPendingServerWrite: (): boolean => deferredClipboardWriter.hasPending(),
    writer: deferredClipboardWriter,
    readLocalClipboard: readLocalClipboardAndSend,
  });
  clipboardGestures.wire();

  /** Clears the canvas so a paused stream does not show a stale frame. */
  const clearVideoCanvasVisually = (): void => {
    if (canvasContext && canvas) {
      try {
        canvasContext.setTransform(1, 0, 0, 1, 0, 0);
        canvasContext.clearRect(0, 0, canvas.width, canvas.height);
      } catch (e) { console.error("Error clearing canvas on visibility change:", e); }
    }
  };
  let hiddenVideoStopTimer: number | null = null;
  /** Whether the server asked this socket's page for its tab's visibility (`PAGE_VISIBILITY`). */
  let pageVisibilityWanted = false;
  /**
   * Tells the server whether this page's tab shows, once it asked: when the
   * primary's owner stays hidden, a visible page beside it owns the display.
   * The hide goes at once too; the server waits out a reloading page's.
   */
  const reportPageVisibility = (): void => {
    if (!pageVisibilityWanted || !websocket || websocket.readyState !== WebSocket.OPEN) return;
    try { websocket.send(document.hidden ? 'PAGE_HIDDEN' : 'PAGE_SHOWN'); } catch (_) {}
  };
  /** Whether the tab-hide handler paused the video; only its own pause is resumed, a dashboard stop stays stopped. */
  let videoPausedForHiddenTab = false;
  /**
   * Pauses a hidden tab's video with STOP_VIDEO; the tab-show resumes it. Also
   * run for a socket that opens while the tab is hidden (a reload or a
   * reconnect in a background tab), which no visibilitychange reaches: its
   * stream would flow to a page that drops every frame.
   */
  const pauseVideoForHiddenTab = (): void => {
    if (!websocket || websocket.readyState !== WebSocket.OPEN || !isVideoPipelineActive) return;
    websocket.send('STOP_VIDEO');
    isVideoPipelineActive = false;
    videoPausedForHiddenTab = true;
    resumedFrame.paused();
    window.postMessage({ type: 'pipelineStatusUpdate', video: false }, window.location.origin);
    console.log("Tab hidden: Sent STOP_VIDEO. Clearing canvas visually. Server will send PIPELINE_RESETTING for full state reset.");
    if (canvasContext && canvas) {
      try {
        canvasContext.setTransform(1, 0, 0, 1, 0, 0);
        canvasContext.clearRect(0, 0, canvas.width, canvas.height);
      } catch (e) { console.error("Error clearing canvas on tab hidden:", e); }
    }
  };
  /**
   * Pauses video while the tab is hidden and resumes it on show. A shared
   * viewer pauses only its own feed (the server drops this socket from the
   * broadcast and resumes it with a reset and IDR; control, cursor, and audio
   * stay live). A controller's pause is deferred, because a navigating
   * document reports hidden just before it unloads and a STOP_VIDEO sent then
   * races the successor connection; timers never fire in an unloading
   * document. The resume is keyed on the pause this handler performed, never
   * on the pipeline flag, which a status sync could flip while hidden. The
   * wake lock, dropped by the browser on hide, is re-taken after the resume
   * send, never in front of it. A decoder the browser reclaimed in the
   * background is re-created lazily by the frame sink.
   */
  document.addEventListener('visibilitychange', async (): Promise<void> => {
    if (isSharedMode) {
      if (!websocket || websocket.readyState !== WebSocket.OPEN) return;
      if (document.hidden) {
        if (!sharedVideoPaused) {
          sharedVideoPaused = true;
          resumedFrame.paused();
          try { websocket.send('STOP_VIDEO'); } catch (_) {}
          clearVideoCanvasVisually();
          window.postMessage({ type: 'pipelineStatusUpdate', video: false }, window.location.origin);
          console.log("Shared mode: tab hidden, sent STOP_VIDEO to pause this viewer's feed.");
        }
      } else {
        if (sharedVideoPaused) {
          sharedVideoPaused = false;
          awaitResumedFrame();
          try { websocket.send('START_VIDEO'); } catch (_) {}
          armStartVideoWatchdog();
          window.postMessage({ type: 'pipelineStatusUpdate', video: true }, window.location.origin);
          console.log("Shared mode: tab visible, sent START_VIDEO to resume this viewer's feed.");
        }
        if (wakeLockSentinel === null) {
          console.log('Tab is visible again, re-acquiring Wake Lock.');
          await requestWakeLock();
        }
      }
      return;
    }
    reportPageVisibility();
    if (document.hidden) {
      if (hiddenVideoStopTimer === null) {
        hiddenVideoStopTimer = setTimeout((): void => {
          hiddenVideoStopTimer = null;
          if (!document.hidden) return;
          console.log('Tab is hidden, stopping video pipeline if active.');
          pauseVideoForHiddenTab();
        }, 250);
      }
    } else {
      if (hiddenVideoStopTimer !== null) { clearTimeout(hiddenVideoStopTimer); hiddenVideoStopTimer = null; }
      if (!videoPausedForHiddenTab && isVideoPipelineActive) armVisibleFrameProbe();
      if (videoPausedForHiddenTab) {
        videoPausedForHiddenTab = false;
        awaitResumedFrame();
        console.log('Tab is visible, resuming the video pipeline paused on hide.');
        if (websocket && websocket.readyState === WebSocket.OPEN) {
          websocket.send('START_VIDEO');
          isVideoPipelineActive = true;
          armStartVideoWatchdog();
          window.postMessage({ type: 'pipelineStatusUpdate', video: true }, window.location.origin);
          console.log("Tab visible: Sent START_VIDEO. Clearing canvas visually. Server will send PIPELINE_RESETTING for full state reset.");
          if (canvasContext && canvas) {
            try {
                canvasContext.setTransform(1, 0, 0, 1, 0, 0);
                canvasContext.clearRect(0, 0, canvas.width, canvas.height);
            } catch (e) { console.error("Error clearing canvas on tab visible/start:", e); }
          }
        }
      }
      if (wakeLockSentinel === null) {
        console.log('Tab is visible again, re-acquiring Wake Lock.');
        await requestWakeLock();
      }
    }
  });

  /**
   * The ways this engine can turn a JPEG stripe into something drawable. Both yield an image
   * the render and cleanup paths handle alike.
   *
   * The `<img>` route takes a blob URL. A `data:` URL is deliberately not used. It measures far the fastest
   * on a repeated stripe -- 171 fps against 99 on Chromium, 75 against 10 on WebKit -- because
   * a data URL is a URL and the decoded image is cached against it. Fed the unique bytes a
   * live stream delivers it collapses to 32 and 8.5, behind both of these, so the cache was
   * the whole of the win.
   */
  const JPEG_ROUTES: Record<string, (data: ArrayBuffer | Uint8Array<ArrayBuffer>) => Promise<StripeImage>> = {
    imagedecoder: async (data: ArrayBuffer | Uint8Array<ArrayBuffer>): Promise<VideoFrame> => {
      const d = new ImageDecoder({ data: data, type: 'image/jpeg' });
      try { return (await d.decode()).image; } finally { try { d.close(); } catch (e) { /* ignore */ } }
    },
    bitmap: (data: ArrayBuffer | Uint8Array<ArrayBuffer>): Promise<ImageBitmap> => createImageBitmap(new Blob([data], { type: 'image/jpeg' })),
    img: (data: ArrayBuffer | Uint8Array<ArrayBuffer>): Promise<HTMLImageElement> => {
      const url = URL.createObjectURL(new Blob([data], { type: 'image/jpeg' }));
      const img = new Image();
      img.src = url;
      // `decode()` rather than `onload`, so the pixels are ready here instead of being
      // decoded inside the paint loop's `drawImage` on the frame that draws them.
      return img.decode().then((): HTMLImageElement => img, (e: unknown): never => { URL.revokeObjectURL(url); throw e; })
        .then((i: HTMLImageElement): HTMLImageElement => { URL.revokeObjectURL(url); return i; });
    },
  };

  /**
   * A byte-unique copy of `jpeg`: a JPEG comment segment carrying `tag` is spliced in after
   * SOI. The decode work is identical and the bytes have never been seen, so nothing the race
   * measures can be answered from a cache -- which is not hypothetical, since sharing one
   * sample across the routes makes a later one measure two to four times faster than it
   * sustains, and picked the wrong route for Firefox one run in three.
   */
  function uniqueJpeg(jpeg: ArrayBuffer, tag: number): Uint8Array<ArrayBuffer> {
    const pay = new TextEncoder().encode('sel' + tag.toString(36).padStart(9, '0'));
    const src = new Uint8Array(jpeg);
    const out = new Uint8Array(src.length + 4 + pay.length);
    out[0] = 0xFF; out[1] = 0xD8;
    out[2] = 0xFF; out[3] = 0xFE;
    const len = pay.length + 2;
    out[4] = (len >> 8) & 0xFF; out[5] = len & 0xFF;
    out.set(pay, 6);
    out.set(src.subarray(2), 6 + pay.length);
    return out;
  }

  /** The route in use, and the race that settles it; the ladder serves until it does. */
  let jpegRoute: string | null = null;
  let jpegRouteRace: Promise<string | null> | null = null;

  /**
   * Race the routes this engine has and keep the fastest, on a stripe the size the session
   * sends and at the concurrency it decodes at.
   *
   * Which wins is an engine's own business and moves with its releases, so it is measured
   * rather than named: at 1080p in eight stripes, Firefox decodes 160 fps through
   * `ImageDecoder` against 48 through `createImageBitmap`, while Chromium runs 99 through
   * `createImageBitmap` against 62 through `ImageDecoder` -- opposite answers, and a fixed
   * order hands one of them the slower route. WebKit carries no `ImageDecoder` at all, and an
   * `<img>` is raced beside them because Safari is reported to decode faster through one than
   * through `createImageBitmap` -- an engine no proxy here stands in for, and the reason the
   * choice is raced rather than named.
   *
   * The race draws each decode, because `ImageDecoder` resolves before the pixels are
   * drawable on some engines and only defers that cost into the paint loop: timing the
   * decode alone picks `ImageDecoder` on Chromium, which the sustained rate contradicts.
   * A small serial sample misleads the same way, measuring per-call latency rather than the
   * throughput the paint loop spends. Falls back to the first working route if it cannot run.
   */
  async function settleJpegRoute(): Promise<string | null> {
    const names = Object.keys(JPEG_ROUTES).filter((n: string): boolean =>
      (n !== 'imagedecoder' || typeof ImageDecoder !== 'undefined')
      && (n !== 'bitmap' || typeof createImageBitmap === 'function')
      // An element cannot go to the worker that composites the stripes.
      && (n !== 'img' || (typeof Image !== 'undefined' && !ensureStripeWorker())));
    if (names.length <= 1) return names[0] || null;
    const LANES = 8, ROUNDS = 2, SW = 1920, SH = 136;
    let samples, sink;
    try {
      samples = [];
      for (let i = 0; i < LANES; i++) {
        const c = document.createElement('canvas');
        c.width = SW; c.height = SH;
        const g = c.getContext('2d')!;
        g.fillStyle = '#204080'; g.fillRect(0, 0, SW, SH);
        g.lineWidth = 3; g.strokeStyle = '#c8c828';
        for (let x = 0; x < SW; x += 40) { g.beginPath(); g.moveTo(x + i, 0); g.lineTo(x + i, SH); g.stroke(); }
        const blob = await new Promise<Blob | null>((res: BlobCallback): void => c.toBlob(res, 'image/jpeg', 0.75));
        samples.push(await blob!.arrayBuffer());
      }
      sink = document.createElement('canvas');
      sink.width = SW; sink.height = SH * LANES;
    } catch (e) {
      return names[0];
    }
    const sctx = sink.getContext('2d')!;
    let tag = 0;
    // Warm each route before timing any: the first raced otherwise pays one-time costs
    // (decoder construction, thread pool spin-up) that belong to none of them.
    for (const name of names) {
      try {
        const img = await JPEG_ROUTES[name](uniqueJpeg(samples[0], tag++));
        sctx.drawImage(img, 0, 0);
        try { img.close!(); } catch (e) { /* ignore */ }
      } catch (e) { /* the timed pass reports it */ }
    }
    let best = null;
    for (const name of names) {
      try {
        const t0 = performance.now();
        for (let r = 0; r < ROUNDS; r++) {
          await Promise.all(samples.map(async (data: ArrayBuffer, i: number): Promise<void> => {
            const img = await JPEG_ROUTES[name](uniqueJpeg(data, tag++));
            sctx.drawImage(img, 0, i * SH);
            try { img.close!(); } catch (e) { /* ignore */ }
          }));
        }
        const ms = performance.now() - t0;
        if (!best || ms < best.ms) best = { name, ms };
      } catch (e) { /* a route that throws is not a candidate */ }
    }
    return best ? best.name : names[0];
  }

  /**
   * Decodes a JPEG stripe and queues it for the paint loop, through whichever route this
   * engine decodes fastest (see `settleJpegRoute`).
   * @param startY
   * @param jpegData
   * @param frameId
   * @param arrival When it arrived, in epoch ms; NaN while the stats are shut.
   */
  async function decodeAndQueueJpegStripe(startY: number, jpegData: ArrayBuffer, frameId: number, arrival: number): Promise<void> {
    jpegStripeDecodesPending++;
    const order = ++jpegStripesArrived;
    try {
      let route = jpegRoute;
      if (!route) {
        if (!jpegRouteRace) {
          jpegRouteRace = settleJpegRoute().then((name: string | null): string | null => {
            jpegRoute = name;
            if (name) console.log(`[jpeg] decoding stripes through ${name}`);
            return name;
          }).catch((): null => null);
        }
        // The first stripes take whatever is there rather than waiting on the race.
        route = typeof ImageDecoder !== 'undefined' ? 'imagedecoder'
          : (typeof createImageBitmap === 'function' ? 'bitmap' : null);
        if (!route) {
          console.warn('No JPEG decoder available (ImageDecoder and createImageBitmap both missing).');
          return;
        }
      }
      jpegStripeRenderQueue.push({ image: await JPEG_ROUTES[route](jpegData), startY, frameId, order, at: arrival });
      schedulePaintVideoFrame();
    } catch (error) {
      console.error('Error decoding JPEG stripe:', error, 'startY:', startY, 'dataLength:', jpegData.byteLength);
    } finally {
      jpegStripeDecodesPending--;
    }
  }

  let paintScheduled = false;
  /**
   * Schedules the next paint tick, at most one at a time. The chain runs only
   * while the page's own path holds a JPEG stripe to composite or a composite
   * to present: a full frame never waits on it, and a chain kept alive with
   * nothing to do would still wake the page at every display refresh.
   */
  function schedulePaintVideoFrame(): void {
    if (paintScheduled) return;
    paintScheduled = true;
    requestAnimationFrame((): void => {
      paintScheduled = false;
      paintVideoFrame();
    });
  }
  wakePaintLoop = schedulePaintVideoFrame;

  /**
   * The paint tick, which serves JPEG alone: a full frame is presented as it
   * decodes. JPEG composites its stripes and presents the whole frame as soon
   * as its last row lands (the server emits a frame's stripes in ascending
   * order, so the last row proves it complete) or the socket and the decoders
   * go quiet (the stripe clock), falling back to presenting at frame-id
   * boundaries while stripes still flow, and skips stripes that decoded out of
   * order. Leaving a full-frame mode tears both video sinks down
   * symmetrically, or a worker canvas would stay shown over the stripes.
   */
  function paintVideoFrame(): void {
    if (!canvas || !canvasContext) {
      schedulePaintVideoFrame();
      return;
    }

    if (mstgActive || videoWorkerActive) {
      const fullFrameMode = isVideoEncoder(currentEncoderMode);
      if (mstgActive && !fullFrameMode) deactivateMstg();
      // Diverted JPEG presents through the worker sink; only undiverted JPEG
      // reclaims the page canvas from it.
      if (videoWorkerActive && !fullFrameMode && !videoDivertOn) deactivateVideoWorker();
    }

    const dpr = (isSharedMode) ? 1 : (window.devicePixelRatio || 1);

    if (isSharedMode) {
      if (manual_width && manual_height && manual_width > 0 && manual_height > 0) {
          const expectedPhysicalCanvasWidth = alignResolution(manual_width * dpr);
          const expectedPhysicalCanvasHeight = alignResolution(manual_height * dpr);
          if (canvas.width !== expectedPhysicalCanvasWidth || canvas.height !== expectedPhysicalCanvasHeight) {
            console.log(`Shared mode (paintVideoFrame): Canvas buffer ${canvas.width}x${canvas.height} out of sync with expected physical ${expectedPhysicalCanvasWidth}x${expectedPhysicalCanvasHeight} (logical: ${manual_width}x${manual_height}). Re-applying style.`);
            applyManualCanvasStyle(manual_width, manual_height, true);
          }
      }
    }

    let jpegPaintedThisFrame = false;

    if (currentEncoderMode === 'jpeg') {
      if (USE_OFFSCREEN_WORKER && !videoWorker && !workerDecodeFailed && videoWorkerSpawnAttempts < 3) {
        ensureVideoWorker();
      }
      const drained = jpegStripeDecodesPending === 0;
      const settled = drained && stripeClock.settled();
      let bottomDrawn = false;
      if (canvasContext && jpegStripeRenderQueue.length > 0) {
        if ((canvas.width === 0 || canvas.height === 0) || (canvas.width === 300 && canvas.height === 150)) {
          const firstStripe = jpegStripeRenderQueue[0];
          const firstHeight = firstStripe && firstStripe.image
            && (firstStripe.image.displayHeight ?? firstStripe.image.height);
          const firstWidth = firstStripe && firstStripe.image
            && (firstStripe.image.displayWidth ?? firstStripe.image.width);
          if (firstStripe && firstStripe.image
              && (firstStripe.startY + firstHeight > canvas.height || firstWidth > canvas.width)) {
            console.warn(`[paintVideoFrame] Canvas dimensions (${canvas.width}x${canvas.height}) may be too small for JPEG stripes.`);
          }
        }
        const ready = stripeCompositeBegin();
        while (jpegStripeRenderQueue.length > 0) {
          const segment = jpegStripeRenderQueue.shift();
          if (segment && segment.image) {
            const segFrameId = segment.frameId;
            if (lastDrawnJpegStripe[segment.startY] > segment.order) {
              try { segment.image.close!(); } catch (closeError) { /* ignore */ }
              continue;
            }
            try {
              if (ready) {
                if (!settled && segFrameId !== undefined && stripePendingFrameId !== null &&
                    segFrameId !== stripePendingFrameId && stripePendingDirty) {
                  stripeCompositePresent();
                  stripePendingDirty = false;
                }
                if (segFrameId !== undefined) stripePendingFrameId = segFrameId;
                const stripeHeight = segment.image.displayHeight ?? segment.image.height;
                if (segment.startY + stripeHeight >= canvas.height) bottomDrawn = true;
                stripeCompositeDraw(segment.image, segment.startY);
                if (segment.at > compositeArrival) compositeArrival = segment.at;
                stripePendingDirty = true;
              } else {
                try { segment.image.close!(); } catch (closeError) { /* ignore */ }
              }
              lastDrawnJpegStripe[segment.startY] = segment.order;
              jpegPaintedThisFrame = true;
            } catch (e) {
              console.error("[paintVideoFrame] Error drawing JPEG segment:", e, segment);
              if (segment.image && typeof segment.image.close === 'function') {
                try { segment.image.close(); } catch (closeError) { /* ignore */ }
              }
            }
          }
        }
        if (jpegPaintedThisFrame) {
          if (!streamStarted) {
            startStream();
            if (!inputInitialized && !isSharedMode) initializeInput();
          }
        }
      }
      if (drained && (settled || bottomDrawn) && stripePendingDirty && canvasContext
          && canvas.width > 0 && canvas.height > 0) {
        stripeCompositePresent();
        stripePendingDirty = false;
      }
    }
    // What this tick drew goes out with this frame, not the next.
    if (streamStats.open) pageShown.land();
    if (jpegStripeRenderQueue.length > 0 || stripePendingDirty) {
      schedulePaintVideoFrame();
    }
  }

  /**
   * Builds the playback pipeline on the primary display: a 48 kHz
   * AudioContext, the AudioWorklet that queues decoded PCM (drop-oldest at
   * its cap, zero-fill on underrun, reporting depth and concealment counters
   * on request), a gain node for volume, and the Opus decode worker, widened
   * to the surround layout when the server streams one (best effort: the
   * browser still downmixes to the device's layout).
   */
  /**
   * Connects the decoder worker straight to the playback worklet.
   *
   * Decoded packets otherwise pass through the page to reach the worklet, so
   * anything occupying its thread -- a dashboard re-render, a `getUserMedia`
   * prompt -- stops playback being fed and the queue drains into concealment.
   * Called whenever either end appears; the page's own relay stays as the
   * fallback for a build where the channel never gets made.
   */
  function wireDecoderToWorklet(): void {
    if (!audioDecoderWorker || !audioWorkletProcessorPort) return;
    const channel = new MessageChannel();
    try {
      audioWorkletProcessorPort.postMessage({ type: 'pcmPort', port: channel.port1 }, [channel.port1]);
      audioDecoderWorker.postMessage({ type: 'pcmPort', port: channel.port2 }, [channel.port2]);
    } catch (e) {
      console.warn('Could not connect the audio decoder to the worklet directly:', e);
    }
  }

  /**
   * Connects the socket worker to the decoder, completing a path that reaches
   * playback without the page's thread on it at any point.
   */
  function wireSocketToDecoder(): void {
    if (!audioDecoderWorker || !websocket || typeof websocket.connectAudio !== 'function') return;
    const channel = new MessageChannel();
    try {
      audioDecoderWorker.postMessage({ type: 'audioIn', port: channel.port1 }, [channel.port1]);
      websocket.connectAudio(channel.port2);
    } catch (e) {
      console.warn('Could not connect the socket worker to the audio decoder:', e);
    }
  }

/**
 * Worker that owns the session socket.
 *
 * The page's thread is otherwise between the socket and the audio decoder, so
 * anything occupying it -- a dashboard re-render, a `getUserMedia` prompt --
 * stops audio being delivered for as long as it lasts. Here the socket is read
 * off that thread: `0x01` goes straight down a port to the decoder, the quiet
 * mark with the audio it follows, since a mark that took another way could
 * overtake that audio, and everything else is handed to the page unchanged.
 * Sends arrive from the page and keep their order, since one port delivers in
 * sequence. Gecko still routes a worker's WebSocket delivery through the
 * page's main thread, so there a stall costs what the playback worklet's
 * jitter depth cannot cover, and WebKit's Linux ports hold what the worker
 * sends with that thread too; Chromium delivers to the worker directly.
 */
const SOCKET_WORKER_SRC = `
${webTransportRepairSource.replace(/^export /gm, '')}
${webTransportSocketSource.replace(/^import .*$/gm, '').replace(/^export /gm, '')}
let ws = null, audioPort = null, audioOn = true, primary = true;
let lastTick = 0;
// When the last pieces came that the server marked as starving the audio
// (0x04) and as narrowing its path (0x08): each packet down the decoder's port
// says which still holds (AUDIO_PATH_HOLD_MS).
let starvedAt = -Infinity, narrowedAt = -Infinity;
function audioPath() {
  const now = performance.now();
  if (now - starvedAt < ${AUDIO_PATH_HOLD_MS}) return 'starved';
  return now - narrowedAt < ${AUDIO_PATH_HOLD_MS} ? 'narrowed' : 'wide';
}

// Encoded webcam frames sent while the socket was down would corrupt the
// server's decoder as deltas; held back until a keyframe restores the chain.
let webcamChainBroken = false;
// Video divert: 0x03/0x04 go straight to the video worker while the page
// keeps this on, and the newest frame id is acked from here on the same
// cadence the page would use, so pacing and RTT stay honest through a stall.
// Full frames ack on receipt; JPEG acks the id the video worker reports
// presented, so a client that cannot render sheds load. An unchanged id is
// repeated on the heartbeat cadence, as the page path does.
let videoPort = null, videoDivert = false, videoAck = false, videoAckSource = 'receive';
let videoLastId = -1, videoLastIdAt = 0, videoAckedId = -1, videoAckSentAt = 0, videoAckTimer = null;
// While the page has its stats open, each message is dated with its arrival
// (epoch ms), which the thread that shows a frame measures its delay from.
let statsOn = false;

// Firefox takes each pong's payload off bufferedAmount, though a pong was
// never counted, and then refuses to take off a message larger than what is
// left: that message stays counted after it went out, and every gate reading
// the count would hold for good. So a count that stays up is checked with a
// '_sent,<n>' probe the server echoes: by the echo everything sent before the
// probe has gone out, and what the count holds beyond the bytes sent since is
// 'gone', taken off every report until the count falls below it.
// A page's ping rides the same echo: one counter numbers both, and 'pings'
// holds the page's number for each ping, so neither is taken for the other.
let sentBytes = 0, gone = 0;
let busySince = -1;
// The bytes of the binary messages the socket has handed over. Every ack says
// the count as it leaves, off which the server reads what its path still holds
// of the stream, with nothing more sent either way.
let receivedBytes = 0;
// The pieces (0x09) of the message being joined.
let pieces = [];
// Whether the socket is a WebTransport session, whose frames are counted and
// acked as they arrive (onarrival) rather than in their turn; and whether the
// page closed the socket while one was still being opened.
let apart = false, closed = false;
// A trial beside the page's socket, which waits for the page to take it.
let trial = null;
let sentSeq = 0, probeSeq = 0, probeMark = -1, probeAt = 0;
const pings = new Map();
function send(data) {
  // An ack leaves with the count, whoever wrote it: the socket is read here.
  // It leaves stamped by this clock too: the page's starts at an origin of
  // its own, and acks stamped by both would read the distance between the
  // two as a way back held.
  if (typeof data === 'string' && data.startsWith('CLIENT_FRAME_ACK ')) {
    const parts = data.split(' ');
    parts[3] = (performance.timeOrigin + performance.now()).toFixed(1);
    data = parts.join(' ') + ' ' + receivedBytes;
  }
  // What pongs took off since the last read comes off 'gone' first, or the
  // new bytes would fill the gap and go unreported.
  if (ws.bufferedAmount < gone) gone = ws.bufferedAmount;
  ws.send(data);
  // Three bytes per UTF-16 unit bounds a string's UTF-8 length: counting
  // high only makes 'gone' smaller.
  sentBytes += typeof data === 'string' ? data.length * 3
    : (data.byteLength !== undefined ? data.byteLength : (data.size || 0));
}
function buffered() {
  if (!ws) return 0;
  // A session's own count is right, and its probe would speak for the control
  // stream alone, not for the webcam's.
  if (apart) return ws.bufferedAmount;
  const raw = ws.bufferedAmount;
  if (raw < gone) gone = raw;
  const now = performance.now();
  if (raw === gone) busySince = -1;
  else if (busySince < 0) busySince = now;
  else if (ws.readyState === 1 && now - busySince >= ${SENT_PROBE_BUSY_MS}
      && (probeMark < 0 || now - probeAt >= ${SENT_PROBE_RETRY_MS})) {
    probeSeq = ++sentSeq;
    probeAt = now;
    try { send('_sent,' + probeSeq); probeMark = sentBytes; } catch (err) {}
  }
  return raw - gone;
}
function probeAnswered(text) {
  if (probeMark < 0 || Number(text.slice(6)) !== probeSeq) return;
  gone = Math.max(0, ws.bufferedAmount - (sentBytes - probeMark));
  probeMark = -1;
  busySince = performance.now();
  reportBuffered();
}

// The page gates its own sends on what this reports, so a socket left holding
// bytes has to be reported as it drains: reporting only on send would freeze
// the page's view at the moment of a message too big for its gate, and nothing
// would ever send again to correct it.
let bufferedTimer = null;
function reportBuffered() {
  const amount = buffered();
  self.postMessage({ type: 'buffered', amount });
  if (amount === 0) {
    if (bufferedTimer) { clearInterval(bufferedTimer); bufferedTimer = null; }
    return;
  }
  if (bufferedTimer) return;
  bufferedTimer = setInterval(() => {
    const left = buffered();
    self.postMessage({ type: 'buffered', amount: left });
    if (left === 0) { clearInterval(bufferedTimer); bufferedTimer = null; }
  }, ${BUFFERED_DRAIN_MS});
}

// The newest frame's id and when it came, for the acks said on receipt.
function noteVideo(d) {
  if (videoAckSource !== 'receive' || d.byteLength <= 6) return;
  const head = new Uint8Array(d, 0, 4);
  if (head[0] !== 0x03 && (head[0] !== 0x04 || d.byteLength <= 10)) return;
  videoLastId = (head[2] << 8) | head[3];
  videoLastIdAt = performance.now();
}

function syncVideoAckTimer() {
  const want = videoDivert && videoAck;
  if (want && !videoAckTimer) {
    videoAckTimer = setInterval(() => {
      if (videoLastId < 0) return;
      if (!ws || ws.readyState !== 1) return;
      const now = performance.now();
      if (videoLastId === videoAckedId && now - videoAckSentAt < ${ACK_HEARTBEAT_MS} && now - videoLastIdAt >= ${ACK_HEARTBEAT_MS}) return;
      // The hold: how long the id waited on this tick, which a backgrounded
      // tab clamps to a second. The server subtracts it, so the round trip it
      // reports stays the path's rather than this timer's. The stamp is this
      // clock as the ack leaves, and 'send' puts the count behind it.
      const held = Math.max(0, Math.round(now - videoLastIdAt));
      try { send('CLIENT_FRAME_ACK ' + videoLastId + ' ' + held + ' ' + (performance.timeOrigin + now).toFixed(1)); videoAckedId = videoLastId; videoAckSentAt = now; } catch (err) {}
    }, ${BACKPRESSURE_INTERVAL_MS});
  } else if (!want && videoAckTimer) {
    clearInterval(videoAckTimer);
    videoAckTimer = null;
  }
}

self.onmessage = (e) => {
  const m = e.data;
  if (m.type === 'audioPort') { audioPort = m.port; return; }
  if (m.type === 'audioState') { audioOn = !!m.active; return; }
  if (m.type === 'videoPort') {
    videoPort = m.port;
    videoPort.onmessage = (ev) => {
      const pm = ev.data;
      if (pm && pm.presentedId !== undefined) { videoLastId = pm.presentedId; videoLastIdAt = performance.now(); }
    };
    return;
  }
  if (m.type === 'videoState') {
    videoDivert = !!m.divert;
    videoAck = !!m.ack;
    videoAckSource = m.ackSource || 'receive';
    syncVideoAckTimer();
    return;
  }
  if (m.type === 'stats') { statsOn = !!m.on; return; }
  if (m.type === 'videoAckReset') {
    // The server's ids restart; the heartbeat must not repeat the old one.
    videoLastId = -1; videoAckedId = -1; videoAckSentAt = 0;
    return;
  }
  if (m.type === 'sendPort') {
    // Fully framed messages from another worker (the microphone encoder).
    m.port.onmessage = (ev) => {
      if (!ws || ws.readyState !== 1) return;
      try { send(ev.data); } catch (err) { /* onclose reports */ }
    };
    return;
  }
  if (m.type === 'webcamPort') {
    m.port.onmessage = (ev) => {
      const f = ev.data;
      if (!ws || ws.readyState !== 1) { webcamChainBroken = true; return; }
      if (webcamChainBroken && !f.keyframe) {
        try { ev.target.postMessage({ needKeyframe: true }); } catch (err) {}
        return;
      }
      const msg = new Uint8Array(3 + f.buffer.byteLength);
      msg[0] = 0x06;
      msg[1] = f.codecId;
      msg[2] = (f.keyframe ? 0x01 : 0x00) | ((((f.rotation || 0) / 90) & 0x03) << 1) | (f.flip ? 0x08 : 0x00);
      msg.set(new Uint8Array(f.buffer), 3);
      try {
        send(msg.buffer);
        if (f.keyframe) webcamChainBroken = false;
      } catch (err) { webcamChainBroken = true; }
    };
    return;
  }
  if (m.type === 'open') {
    primary = m.primary !== false;
    const connect = () => {
      try {
        ws = new WebSocket(m.url, m.protocols || []);
      } catch (err) {
        // Uncaught here, the page would wait on a socket that never opens.
        self.postMessage({ type: 'close', code: 1006, reason: '', wasClean: false });
        return;
      }
      attach();
    };
    if (!m.webtransport) { connect(); return; }
    // The WebSocket is opened once the session is given up, never beside it:
    // each would claim the display.
    const { offer, headers, patience, again } = m.webtransport;
    const lost = () => { self.postMessage({ type: 'close', code: 1006, reason: '', wasClean: false }); };
    const early = self.early;
    self.early = undefined;
    openWebTransport(offer, headers, patience, !!m.webtransport.trial, early).then(({ session, outcome }) => {
      if (closed) { if (session) session.close(); return; }
      if (session && m.webtransport.trial) {
        trial = session;
        session.onclose = lost;
      }
      self.postMessage({ type: 'webtransport', outcome });
      if (trial) return;
      if ((outcome === 'unreached' && again) || m.webtransport.trial) { lost(); return; }
      if (!session) { connect(); return; }
      start(session);
    });
    return;
  }
  if (m.type === 'take') {
    if (!trial) return;
    const session = trial;
    session.begin().then(() => { trial = null; start(session); }).catch(() => { if (session.onclose) session.onclose(); });
    return;
  }
  if (!ws) {
    if (m.type === 'close' && !closed) {
      closed = true;
      if (trial) { trial.onclose = null; trial.close(); }
      self.postMessage({ type: 'close', code: 1006, reason: '', wasClean: false });
    }
    return;
  }
  if (m.type === 'send') {
    try { send(m.data); } catch (err) { /* a closing socket reports through onclose */ }
    reportBuffered();
    return;
  }
  if (m.type === 'pagePing') {
    pings.set(++sentSeq, m.key);
    try { send('_sent,' + sentSeq); } catch (err) { /* a closing socket reports through onclose */ }
    reportBuffered();
    return;
  }
  if (m.type === 'close') { try { ws.close(m.code, m.reason); } catch (err) {} return; }
};
function start(session) {
  ws = session;
  apart = true;
  attach();
  ws.onopen();
  session.listen();
}
function attach() {
    ws.binaryType = 'arraybuffer';
    sentBytes = 0; gone = 0; busySince = -1; probeMark = -1; receivedBytes = 0; pieces = [];
    pings.clear();
    ws.onopen = () => self.postMessage({ type: 'open' });
    ws.onerror = () => self.postMessage({ type: 'error' });
    ws.onclose = (ev) => {
      self.postMessage({ type: 'close', code: ev.code, reason: ev.reason, wasClean: ev.wasClean });
      ws = null;
    };
    if (apart) {
      ws.onarrival = (d, newest) => {
        receivedBytes += d.byteLength;
        if (newest) noteVideo(d);
      };
      ws.onsilence = (silent) => { self.postMessage({ type: 'silence', silent }); };
    }
    ws.onmessage = (ev) => {
      let d = ev.data;
      if (d instanceof ArrayBuffer) {
        if (!apart) receivedBytes += d.byteLength;
        // A 0x09 piece: joined back into the message it cut (joinPiece).
        if (d.byteLength >= 2 && new Uint8Array(d, 0, 1)[0] === 0x09) {
          const flags = new Uint8Array(d, 1, 1)[0];
          if (flags & 0x04) starvedAt = performance.now();
          if (flags & 0x08) narrowedAt = performance.now();
          if (flags & 0x02) pieces = [];
          pieces.push(new Uint8Array(d, 2));
          if (!(flags & 0x01)) return;
          let len = 0;
          for (const p of pieces) len += p.byteLength;
          const whole = new Uint8Array(len);
          let off = 0;
          for (const p of pieces) { whole.set(p, off); off += p.byteLength; }
          pieces = [];
          d = whole.buffer;
        }
      }
      // Answered here, at once: the server reads this path by it.
      else if (d.startsWith('_ping,')) { try { send('_pong,' + d.slice(6)); } catch (err) {} return; }
      const at = statsOn ? performance.timeOrigin + performance.now() : 0;
      if (audioPort && audioOn && primary && d instanceof ArrayBuffer &&
          d.byteLength >= 2 && new Uint8Array(d, 0, 1)[0] === 0x01) {
        // The page still owns the AudioContext, which only it can resume, so it
        // is told audio is arriving -- rarely, since this runs per packet.
        const now = Date.now();
        if (now - lastTick > 1000) { lastTick = now; self.postMessage({ type: 'audioTick' }); }
        audioPort.postMessage({ buffer: d, path: audioPath() }, [d]);
        return;
      }
      if (videoPort && videoDivert && d instanceof ArrayBuffer && d.byteLength > 6) {
        const t = new Uint8Array(d, 0, 1)[0];
        if (t === 0x03 || (t === 0x04 && d.byteLength > 10)) {
          if (!apart) noteVideo(d);
          if (at) videoPort.postMessage({ buffer: d, at }, [d]);
          else videoPort.postMessage(d, [d]);
          return;
        }
      }
      if (typeof d === 'string' && d.startsWith('_sent,')) {
        const n = Number(d.slice(6));
        if (!pings.has(n)) { probeAnswered(d); return; }
        self.postMessage({ type: 'pagePong', key: pings.get(n) });
        pings.delete(n);
        return;
      }
      if (d instanceof ArrayBuffer) {
        // Padding (0x07) is dropped here rather than handed to the page.
        if (d.byteLength >= 1 && new Uint8Array(d, 0, 1)[0] === 0x07) return;
        self.postMessage({ type: 'message', data: d, at }, [d]);
      } else self.postMessage({ type: 'message', data: d });
    };
}
`;

/**
 * A `WebSocket`-shaped handle onto the socket the worker owns.
 *
 * Every call site keeps the API it had; only the thread the bytes are read on
 * changes. `bufferedAmount` is the worker's last report plus what has been
 * handed over since, so the backpressure gates that read it never see less
 * than the socket really holds. Its end is always told, once: a worker that
 * never started, or that ends before its socket has closed, tells of none.
 */
class WorkerWebSocket {
  /** `WebSocket.CONNECTING`, `OPEN` or `CLOSED`, as the worker last reported. */
  readyState: number;
  binaryType: string;
  onopen: (() => void) | null;
  onmessage: ((ev: SocketMessage) => void) | null;
  onerror: ((ev: object) => void) | null;
  onclose: ((ev: SocketClose) => void) | null;
  onsilence: ((silent: boolean) => void) | null = null;
  /** What became of asking for a WebTransport session, and who is told of it in the page's place, as of a socket beside the one in use. */
  outcome: WebTransportOutcome | null = null;
  onoutcome: ((outcome: WebTransportOutcome) => void) | null = null;
  /** Settles `drained`. */
  _drained: (() => void) | null = null;
  /** Listeners by event type. */
  _listeners: Record<string, ((ev: object) => void)[]>;
  _buffered: number;
  _worker: Worker;
  _workerURL: string;
  _retiring?: boolean;
  /** Whether the socket's end was told, or is nobody's to hear. */
  _ended = false;

  /**
   * @param url Session socket URL, query string included.
   * @param primary Whether this page owns the primary display; only
   *     that one takes the audio short-circuit.
   * @param [protocols] Subprotocols the handshake offers
   *     (`sessionTokenProtocols`).
   * @param [onBlocked] Called, in place of any event of this socket, when
   *     the page's policy refused the worker before it ever reported
   *     (`workersBlocked`); the owner then reads the socket on the page.
   * @param [webtransport] What to ask for a WebTransport session with before
   *     the WebSocket is opened, where the server offers one.
   */
  constructor(url: string, primary: boolean, protocols: string[] = [], onBlocked?: () => void, webtransport?: WebTransportAsk) {
    this.readyState = WebSocket.CONNECTING;
    this.binaryType = 'arraybuffer';
    this.onopen = this.onmessage = this.onerror = this.onclose = null;
    this._listeners = {};
    this._buffered = 0;
    const blob = new Blob([SOCKET_WORKER_SRC], { type: 'text/javascript' });
    // Kept until the worker reports: one still to be fetched would find the address gone.
    this._workerURL = URL.createObjectURL(blob);
    const early = takeEarlySession(webtransport);
    this._worker = early ?? new Worker(this._workerURL);
    if (early) early.postMessage({ src: this._workerURL });
    let reported = false;
    this._worker.onmessage = (e: MessageEvent<SocketWorkerMessage>): void => {
      if (!reported) URL.revokeObjectURL(this._workerURL);
      reported = true;
      const m = e.data;
      if (m.type === 'message') {
        const ev = { data: m.data, at: m.at };
        if (this.onmessage) this.onmessage(ev);
        this._emit('message', ev);
        return;
      }
      if (m.type === 'buffered') { this._buffered = m.amount; return; }
      if (m.type === 'pagePong') {
        if (m.key === DRAIN_PING) this._drained?.();
        else pagePings.answered(m.key);
        return;
      }
      if (m.type === 'webtransport') {
        this.outcome = m.outcome;
        if (this.onoutcome) { this.onoutcome(m.outcome); return; }
        noteOutcome(m.outcome);
        webTransportOn = m.outcome === 'opened';
        return;
      }
      if (m.type === 'silence') { this.onsilence?.(m.silent); return; }
      if (m.type === 'audioTick') {
        if (audioContext && audioContext.state !== 'running' && !playbackPaused()) {
          audioContext.resume().catch((): void => {});
        }
        return;
      }
      if (m.type === 'open') {
        this.readyState = WebSocket.OPEN;
        if (this.onopen) this.onopen();
        this._emit('open', {});
        return;
      }
      if (m.type === 'error') { if (this.onerror) this.onerror(m); this._emit('error', m); return; }
      if (m.type === 'close') {
        this._end(m);
        this._retire();
        return;
      }
    };
    this._worker.onerror = (e: Event): void => {
      if (reported) return;
      // A script that threw comes with its message; one that did not load, without.
      const unloaded = !(e instanceof ErrorEvent);
      setTimeout((): void => {
        if (reported) return;
        if (onBlocked && workersBlocked()) {
          this._ended = true;
          this._retire();
          onBlocked();
        } else if (unloaded) {
          this._end();
          this._retire();
        }
      }, 0);
    };
    this._worker.postMessage({ type: 'open', url, primary, protocols, webtransport });
  }

  /**
   * Bytes the socket still holds: the worker's last report plus everything
   * handed over since, so a backpressure gate never reads low.
   * @returns
   */
  get bufferedAmount(): number { return this._buffered; }

  /**
   * @param type One of `open`, `message`, `error`, `close`.
   * @param fn
   * @returns
   */
  addEventListener(type: string, fn: (ev: object) => void): void {
    (this._listeners[type] || (this._listeners[type] = [])).push(fn);
  }

  /**
   * @param type
   * @param fn
   * @returns
   */
  removeEventListener(type: string, fn: (ev: object) => void): void {
    const list = this._listeners[type];
    if (!list) return;
    const at = list.indexOf(fn);
    if (at >= 0) list.splice(at, 1);
  }

  /**
   * Calls every listener for `type`; a throwing listener does not stop the rest.
   * @param type
   * @param ev
   * @returns
   */
  _emit(type: string, ev: object): void {
    const list = this._listeners[type];
    if (!list) return;
    for (const fn of list.slice()) {
      try { fn(ev); } catch (e) { /* a listener's error is its own */ }
    }
  }

  /**
   * Hands the decoder its line in, so audio never reaches the page thread.
   * @param port Transferred to the worker.
   * @returns
   */
  connectAudio(port: MessagePort): void {
    try { this._worker.postMessage({ type: 'audioPort', port }, [port]); } catch (e) { /* no decoder yet */ }
  }

  /**
   * Mirrors the page's audio-pipeline flag, which gates the short-circuit.
   * @param active
   * @returns
   */
  setAudioActive(active: boolean): void {
    try { this._worker.postMessage({ type: 'audioState', active }); } catch (e) { /* closing */ }
  }

  /**
   * Hands the worker a line that carries fully framed wire messages from
   * another worker (the microphone encoder), so sends skip the page thread.
   * @param port Transferred to the worker.
   * @returns
   */
  connectSend(port: MessagePort): void {
    try { this._worker.postMessage({ type: 'sendPort', port }, [port]); } catch (e) { /* closing */ }
  }

  /**
   * Hands the worker the webcam encoder's line; the worker frames each
   * encoded chunk itself and answers `{needKeyframe: true}` when a send gap
   * broke the delta chain.
   * @param port Transferred to the worker.
   * @returns
   */
  connectWebcam(port: MessagePort): void {
    try { this._worker.postMessage({ type: 'webcamPort', port }, [port]); } catch (e) { /* closing */ }
  }

  /**
   * Hands the worker the video worker's line in, for the full-frame divert.
   * @param port Transferred to the worker.
   * @returns
   */
  connectVideo(port: MessagePort): void {
    try { this._worker.postMessage({ type: 'videoPort', port }, [port]); } catch (e) { /* closing */ }
  }

  /**
   * Turns the video divert on or off; while on, the worker also acks the
   * newest frame id itself unless this page is a shared viewer, whose acks
   * the server ignores. Full frames ack on receipt; JPEG acks what the video
   * worker reports presented, and either repeats an unchanged id every
   * ACK_HEARTBEAT_MS.
   * @param divert
   * @param [ackSource] `receive` (default) or `present`.
   * @returns
   */
  setVideoDivert(divert: boolean, ackSource?: string): void {
    const ack = !!divert && !isSharedMode;
    try { this._worker.postMessage({ type: 'videoState', divert: !!divert, ack, ackSource: ackSource || 'receive' }); } catch (e) { /* closing */ }
  }

  /**
   * Dates every message with its arrival while `on`, for the stats' measure
   * of how long a frame takes from the socket to the screen.
   * @param on
   * @returns
   */
  setStats(on: boolean): void {
    try { this._worker.postMessage({ type: 'stats', on: !!on }); } catch (e) { /* closing */ }
  }

  /**
   * Forgets the frame id the worker acks, for a pipeline reset: the server's
   * ids restart at zero, so the heartbeat must not keep repeating an id from
   * the stream that ended.
   * @returns
   */
  resetVideoAck(): void {
    try { this._worker.postMessage({ type: 'videoAckReset' }); } catch (e) { /* closing */ }
  }

  /**
   * Sends a page's ping; its echo comes back as `pagePong`.
   * @param key The ping's number on the page.
   */
  ping(key: number): void { this._worker.postMessage({ type: 'pagePing', key }); }

  /**
   * Waits until the server has taken everything sent before, at most
   * `GO_OVER_DRAIN_MS`: its echo of a ping comes behind it.
   */
  async drained(): Promise<void> {
    this.ping(DRAIN_PING);
    await new Promise<void>((resolve) => { this._drained = resolve; setTimeout(resolve, GO_OVER_DRAIN_MS); });
  }

  /** Takes a trial whose path held: it opens as a page's connection now. */
  take(): void { this._worker.postMessage({ type: 'take' }); }

  /**
   * Queues one message on the socket. An ArrayBuffer is transferred rather
   * than copied, so a caller must not keep it; a view is copied.
   * @param data
   * @returns
   */
  send(data: string | ArrayBuffer | ArrayBufferView): void {
    if (this.readyState !== WebSocket.OPEN) return;
    if (typeof data === 'string') {
      this._buffered += data.length;
      this._worker.postMessage({ type: 'send', data });
      return;
    }
    const buf = data instanceof ArrayBuffer ? data
      : ArrayBuffer.isView(data)
        ? data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength)
        : data;
    this._buffered += buf.byteLength || 0;
    this._worker.postMessage({ type: 'send', data: buf }, [buf]);
  }

  /**
   * @param [code] Close code.
   * @param [reason] Close reason.
   * @returns
   */
  close(code?: number, reason?: string): void {
    this.readyState = WebSocket.CLOSING;
    try { this._worker.postMessage({ type: 'close', code, reason }); } catch (e) { /* already gone */ }
    this._retire();
  }

  /**
   * Tells the socket's end once.
   * @param close The worker's report, or none where the worker gave none.
   * @returns
   */
  _end(close: SocketClose = { code: 1006, reason: '', wasClean: false }): void {
    if (this._ended) return;
    this._ended = true;
    this.readyState = WebSocket.CLOSED;
    if (this.onclose) this.onclose(close);
    this._emit('close', close);
  }

  /**
   * Ends the worker once, whichever side closed the socket, and tells the
   * socket's end for a worker that has not by then.
   * @returns
   */
  _retire(): void {
    if (this._retiring) return;
    this._retiring = true;
    setTimeout((): void => {
      try { this._worker.terminate(); } catch (e) { /* already gone */ }
      URL.revokeObjectURL(this._workerURL);
      this._end();
    }, 2000);
  }
}

  /**
   * Starts the worker that decodes the audio and connects it to the socket and
   * to the worklet, which stands already.
   *
   * An error nothing in the worker caught ends it, and the worklet, which keeps
   * its context, is given another one: the socket worker would go on feeding
   * the line to the one that ended. One that fails again before it has run for
   * `AUDIO_DECODER_PROVEN_MS` fails on what it is fed, and is not replaced.
   */
  function startAudioDecoder(): void {
    const audioDecoderWorkerBlob = new Blob([audioDecoderWorkerCode], {
      type: 'application/javascript'
    });
    const audioDecoderWorkerURL = URL.createObjectURL(audioDecoderWorkerBlob);
    const worker = audioDecoderWorker = new Worker(audioDecoderWorkerURL);
    audioDecoderStartedAt = performance.now();
    URL.revokeObjectURL(audioDecoderWorkerURL);
    wireDecoderToWorklet();
    wireSocketToDecoder();
    worker.onmessage = (event: MessageEvent<{ type: string; reason?: string; message?: string; wasm?: boolean; pcmBuffer?: ArrayBuffer; pcm?: boolean; quiet?: boolean; path?: AudioPath }>): void => {
      const {
        type,
        reason,
        message
      } = event.data;
      if (type === 'decoderInitFailed') {
        console.error(`[Main] Audio Decoder Worker failed to initialize: ${reason}`);
      } else if (type === 'decoderError') {
        console.error(`[Main] Audio Decoder Worker reported error: ${message}`);
      } else if (type === 'decoderInitialized') {
        console.log(event.data.wasm
          ? '[Main] Audio Decoder Worker decodes on libopus in WASM, the engine having no AudioDecoder.'
          : '[Main] Audio Decoder Worker confirmed its decoder is initialized.');
      } else if (type === 'decodedAudioData') {
        const pcmBufferFromWorker = event.data.pcmBuffer;
        if (pcmBufferFromWorker && audioWorkletProcessorPort && audioContext && audioContext.state === 'running') {
          if (window.currentAudioBufferDuration < audioRelayCeiling()) {
            audioWorkletProcessorPort.postMessage(event.data.quiet
              ? { audioData: pcmBufferFromWorker, quiet: true }
              : { audioData: pcmBufferFromWorker }, [pcmBufferFromWorker]);
          }
        }
      } else if (type === 'audioPath') {
        decoderSaysPath = event.data.path ?? 'wide';
        if (audioWorkletProcessorPort) audioWorkletProcessorPort.postMessage({ path: decoderSaysPath });
      } else if (type === 'coding') {
        if (worker === audioDecoderWorker && event.data.pcm !== undefined) noteAudioCoding(event.data.pcm);
      } else if (type === 'audioQuiet') {
        if (audioWorkletProcessorPort) audioWorkletProcessorPort.postMessage({ quiet: true });
      }
    };
    worker.onerror = (error: ErrorEvent): void => {
      console.error('[Main] Uncaught error in Audio Decoder Worker:', error.message, error);
      worker.terminate();
      if (worker !== audioDecoderWorker) return;
      audioDecoderWorker = null;
      audioDecoderFailures = performance.now() - audioDecoderStartedAt < AUDIO_DECODER_PROVEN_MS ? audioDecoderFailures + 1 : 1;
      if (workersBlocked()) return;
      if (!audioDecodable()) {
        console.error('[Main] The Audio Decoder Worker failed again after its restart; audio stays off until the page reconnects or is reloaded.');
      } else if (audioWorkletProcessorPort) {
        console.warn('[Main] Starting another Audio Decoder Worker.');
        audioWorkletProcessorPort.postMessage({ path: decoderSaysPath = 'wide' });
        startAudioDecoder();
      }
    };
    const channels = playbackChannels;
    worker.postMessage({
      type: 'init',
      data: {
        initialPipelineStatus: isAudioPipelineActive,
        channels,
        description: channels > 2 ? buildMultiopusDescription(channels) : null,
        opusUrl: opusWasmUrl()
      }
    });
    console.log('[Main] Audio Decoder Worker created and init message sent.');
  }

  /**
   * Builds the playback pipeline: the context, its worklet, and the decoder
   * worker. Nothing is built where the page's policy refuses workers
   * (`workersBlocked`): the decoder runs nowhere else, and a pipeline whose
   * worker the policy refuses would be torn down and rebuilt on every packet.
   * @returns True where a pipeline kept through a reconnect was rewired.
   */
  async function initializeAudio(): Promise<true | undefined> {
    if (!playsAudio()) {
        console.log("Secondary display: Audio pipeline initialization skipped.");
        return;
    }
    if (workersBlocked()) {
      if (!audioRefusedNoted) console.warn("[Main] The page's Content-Security-Policy refuses workers; audio, decoded in one, stays off.");
      audioRefusedNoted = true;
      return;
    }

    if (window.isAudioInitializing || !audioDecodable()) return;
    // Kept through a reconnect in place: only the new socket's line to the decoder is new.
    if (audioDecoderWorker && audioContext && audioContext.state !== 'closed' && audioWorkletNode
        && playbackFitsSettings()) {
      wireSocketToDecoder();
      audioDecoderWorker.postMessage({ type: 'reconnected' });
      return true;
    }
    window.isAudioInitializing = true;
    playbackLowLatency = wantsLowLatencyAudio();
    playbackChannels = getAudioChannelCount();

    try {
      if (audioDecoderWorker) {
      console.warn("Terminating existing audio worker during init.");
      // Detached first so nothing adopts it while it closes its own decoder.
      const outgoingAudioWorker = audioDecoderWorker;
      audioDecoderWorker = null;
      outgoingAudioWorker.postMessage({ type: 'close' });
      await new Promise((resolve: (value: unknown) => void): number => setTimeout(resolve, 50));
      outgoingAudioWorker.terminate();
    }
    if (audioContext) {
      console.warn("Closing existing AudioContext during init.");
      // Not waited for: what the stream plays until the next context stands is lost.
      closeWorkletContext(audioContext, audioWorkletNode).catch((e: unknown): void => console.error('Error closing the last playback AudioContext:', e));
      audioContext = null;
      releaseOutputRoute();
      audioWorkletNode = null;
      audioWorkletProcessorPort = null;
    }
    if (!audioContext) {
      if (!(navigator.audioSession && navigator.audioSession.type === 'play-and-record')) setAudioSessionType('playback');
      audioContext = new(window.AudioContext || window.webkitAudioContext)(playbackContextOptions(playbackLowLatency));
      console.log('Playback AudioContext initialized. Actual sampleRate:', audioContext.sampleRate, 'Initial state:', audioContext.state);
      const context = audioContext;
      let was = context.state;
      playbackSuspended = false;
      context.onstatechange = (): void => {
        if (context !== audioContext) return;
        console.log(`Playback AudioContext state changed to: ${context.state}`);
        if (context.state === 'running') {
          playbackSuspended = false;
          void applyOutputDevice();
        } else if (context.state === 'suspended' && was === 'running') {
          playbackSuspended = true;
        }
        was = context.state;
      };
    }
    try {
      const audioWorkletProcessorCode = `
        class AudioFrameProcessor extends AudioWorkletProcessor {
            constructor(options) {
                super();
                const given = (options && options.processorOptions) || {};
                this.channels = given.channels || 2;
                // What the user has the reserve never shrink under, in samples.
                this.pickedReserve = Math.round(sampleRate * (given.reserveMs || 0) / 1000);
                this.audioBufferQueue = [];
                this.currentAudioData = null;
                this.currentDataOffset = 0;

                // Adaptive jitter buffer, counted in samples per channel. The
                // reserve is what is still to play when a packet arrives that
                // came on time: output starts late enough to leave it, a
                // mid-stream underrun that a packet ends deepens it,
                // and a clean stretch takes back what no arrival of it needed --
                // so steady latency sits at the least reserve (RESERVE_MIN) where
                // packets come on time, and a jittery path (a stall upstream,
                // Gecko routing the socket through the page's thread) buys the
                // reserve it demonstrably needs. Being durations, the depths
                // mean the same at every frame duration.
                const samples = (ms) => Math.round(sampleRate * ms / 1000);
                this.STEP = samples(5);
                this.BLOCK_MAX = 1024;
                // Every seam is smoothed over 2 ms: output fades in when priming
                // ends, the last sample decays to silence when the queue runs
                // dry, and what follows a cut is blended with what the cut
                // took -- a step at any of them is a click on tonal content.
                this.FADE = samples(2);
                this.fadeIn = 0;
                this.fadeOut = 0;
                this.lastOut = new Float32Array(Math.max(this.channels, 8));
                this.frameSamples = 0;
                this.path = 'wide';
                this._learnFrame(samples(10));
                this.reserveBeforeNarrowed = this.reserve;
                // Samples per channel queued, the packet playing included.
                this.held = 0;
                this.priming = true;
                // Output samples since the newest packet arrived, while priming.
                this.waited = 0;
                // The calls into the trim window and into the clean stretch, and
                // the least that was held as a packet of each arrived.
                this.trimCount = 0;
                this.trimMargin = Infinity;
                this.cleanCount = 0;
                this.cleanMargin = Infinity;
                // Calls a stretch must stay clean for its reserve to shrink:
                // four times as many once an underrun has followed a shrinking,
                // which tells of a path that needs the reserve now and then.
                this.CLEAN = 12000;
                this.CLEAN_LONG = 48000;
                this.cleanNeeded = this.CLEAN;
                this.shrunk = false;
                // The first calls that play are the page loading: how long the
                // queue is dry among them is no measure of the path.
                this.settling = 1000;
                // The output device asks for its sound in blocks, each of which
                // runs so many calls at once: the samples run on one reading of
                // the clock, and the largest such block of late.
                this.clock = 0;
                this.run = 0;
                this.block = 0;
                // Underruns in a row at the deepest reserve, and the limit they
                // set on it (_deepen).
                this.futile = 0;
                this.limit = Infinity;
                // The server says when its silence gate closes (a bare quiet
                // mark): what is queued then plays out at once, however short,
                // instead of waiting for packets that are not coming, and
                // running dry after it is the sender's silence. An underrun is
                // judged by what ends it, since the mark can trail the last
                // packet by up to a frame: a packet means a late delivery,
                // which deepens the reserve, and the mark means silence. The
                // frame the server sends right behind the mark, carrying the
                // end of the sound, is marked too (\`ending\`): it is appended
                // to the sound, and whatever it ends is silence as well.
                this.senderQuiet = false;
                this.underrunPending = false;
                this.pendingUnderrunSamples = 0;

                // Concealment counters, in samples: zero-filled output on
                // underrun, and what was cut from the queue.
                this.underrunSamples = 0;
                this.droppedSamples = 0;
                // Output RMS accumulator (channel 0), reported with each stats reply.
                this._levelAcc = 0;
                this._levelCount = 0;
                // The highest sample of any channel, reported and started over likewise.
                this._peak = 0;

                this.enqueue = (buffer, ending) => {
                    const pcmData = new Float32Array(buffer);
                    const frames = pcmData.length / this.channels;
                    this._learnFrame(frames);
                    if (ending) {
                        this.underrunPending = false;
                        this.pendingUnderrunSamples = 0;
                        this.senderQuiet = true;
                    } else {
                        if (this.underrunPending) this._deepen();
                        // An arrival after the sender's pause says nothing of the delivery.
                        else if (!this.senderQuiet && !this.priming) {
                            this.trimMargin = Math.min(this.trimMargin, this.held);
                            this.cleanMargin = Math.min(this.cleanMargin, this.held);
                            // Later than the lesser reserve covers, and heard all the same.
                            if (this.held < this.RESERVE_MAX - this._lesser()) this.futile = 0;
                        }
                        this.senderQuiet = false;
                    }
                    if (this.held + frames > this._ceiling() + frames + this.HEADROOM) this._cut(frames);
                    this.audioBufferQueue.push(pcmData);
                    this.held += frames;
                    this.waited = 0;
                };
                const receive = (data) => {
                    if (!data) return;
                    if (data.path !== undefined) this._path(data.path);
                    if (data.reserveMs !== undefined) this._pickReserve(data.reserveMs);
                    if (data.audioData) {
                        this.enqueue(data.audioData, !!data.quiet);
                    } else if (data.quiet) {
                        this.senderQuiet = true;
                        this.underrunPending = false;
                        this.pendingUnderrunSamples = 0;
                    }
                };
                this.port.onmessage = (event) => {
                    if (event.data.type === 'end') {
                        this.ended = true;
                    } else if (event.data.audioData || event.data.quiet || event.data.path !== undefined || event.data.reserveMs !== undefined) {
                        receive(event.data);
                    } else if (event.data.type === 'pcmPort' && event.data.port) {
                        // The decoder worker's own line in: decoded packets then
                        // reach this processor whatever the page's thread is doing.
                        event.data.port.onmessage = (m) => receive(m.data);
                    } else if (event.data.type === 'getBufferSize') {
                        const level = this._levelCount > 0 ? Math.sqrt(this._levelAcc / this._levelCount) : 0;
                        this._levelAcc = 0;
                        this._levelCount = 0;
                        const peak = this._peak;
                        this._peak = 0;
                        this.port.postMessage({
                            type: 'audioBufferSize',
                            size: this.audioBufferQueue.length,
                            durationMs: this.held * 1000 / sampleRate,
                            underrunSamples: this.underrunSamples,
                            droppedOldest: Math.round(this.droppedSamples / this.frameSamples),
                            level: level,
                            peak: peak
                        });
                    }
                };
            }

            process(inputs, outputs, parameters) {
                if (this.ended) return false;
                const output = outputs[0];
                if (!output || !output[0]) {
                    return true;
                }
                // The decoder hands interleaved f32 data with this.channels channels;
                // de-interleave into however many output channels were configured.
                const chans = output.length;
                const samplesPerBuffer = output[0].length;
                const now = Date.now();
                if (Math.abs(now - this.clock) > 1) {
                    this.block = Math.max(this.run, this.block * 0.999);
                    this.run = 0;
                    this.clock = now;
                }
                this.run += samplesPerBuffer;

                if (this.priming) {
                    // The next packet is due a packet's length after the newest,
                    // so starting now leaves the reserve once the two together
                    // cover it and that packet, or the rest of the block the
                    // device asks for now, where that is more: no packet comes
                    // before the block is out.
                    const due = Math.max(this.frameSamples, Math.min(this.block, this.BLOCK_MAX) - samplesPerBuffer);
                    const covered = this.held + Math.min(this.waited, this.frameSamples);
                    if (this.held === 0 || (covered < this.reserve + due && !this.senderQuiet)) {
                        this.waited += samplesPerBuffer;
                        if (this.underrunPending) this.pendingUnderrunSamples += samplesPerBuffer;
                        this._silence(output, 0);
                        return true;
                    }
                    this.priming = false;
                    this.fadeIn = this.FADE;
                    this.fadeOut = 0;
                }

                let data = this.currentAudioData;
                let offset = this.currentDataOffset;

                for (let sampleIndex = 0; sampleIndex < samplesPerBuffer; sampleIndex++) {
                    if (!data || offset >= data.length) {
                        if (this.audioBufferQueue.length === 0) {
                            this.currentAudioData = null;
                            this.currentDataOffset = 0;
                            this.held = 0;
                            this.fadeOut = this.FADE;
                            this._silence(output, sampleIndex);
                            this._reprime(samplesPerBuffer - sampleIndex);
                            return true;
                        }
                        data = this.currentAudioData = this.audioBufferQueue.shift();
                        offset = this.currentDataOffset = 0;
                    }

                    const gain = this.fadeIn > 0 ? (this.FADE - this.fadeIn-- + 1) / (this.FADE + 1) : 1;
                    for (let c = 0; c < chans; c++) {
                        const v = offset < data.length ? data[offset++] * gain : output[0][sampleIndex];
                        output[c][sampleIndex] = v;
                        this.lastOut[c] = v;
                        if (Math.abs(v) > this._peak) this._peak = Math.abs(v);
                    }
                    const s0 = output[0][sampleIndex];
                    this._levelAcc += s0 * s0;
                    this._levelCount++;
                }

                this.held -= samplesPerBuffer;
                if (this.settling > 0) this.settling--;
                this.currentDataOffset = offset;
                if (data && offset >= data.length) {
                    this.currentAudioData = null;
                    this.currentDataOffset = 0;
                }

                // Reclaims latency: what every arrival of a window found over
                // the reserve is a standing delay, cut in one seam. It takes a
                // step of it, since arrivals land anywhere between two calls.
                if (++this.trimCount >= 250) {
                    const over = this.trimMargin - this.reserve;
                    if (over !== Infinity && over >= this.STEP) this._cut(over);
                    this._restartTrim();
                }
                // A clean stretch on a starved path is shorter: the deeper
                // reserve it bought is held only while it keeps proving needed.
                if (++this.cleanCount >= (this.path === 'starved' ? 750 : this.cleanNeeded)) {
                    // Shrinks only over proven slack, by all of it in one seam:
                    // every arrival must have left it spare, else a smaller
                    // reserve is a periodic audible probe rather than a reclaim.
                    // Less than a step is given back only with the last of it.
                    const spare = Math.min(this.cleanMargin, this.reserve) - this.RESERVE_MIN;
                    if (spare >= this.STEP || (spare >= this.FADE && this.reserve - spare <= this.RESERVE_MIN)) {
                        this.shrunk = true;
                        this.reserve -= spare;
                        this._cut(spare);
                        this._restartTrim();
                    }
                    this.cleanCount = 0;
                    this.cleanMargin = Infinity;
                    this.futile = 0;
                    this.limit = Infinity;
                }

                return true;
            }

            /**
             * Writes silence from \`from\` on, after the rest of a fade-out:
             * the last sample output decaying to zero over the fade.
             * @param {Float32Array[]} output The quantum's output channels.
             * @param {number} from First sample to write.
             */
            _silence(output, from) {
                const n = output[0].length;
                let k = from;
                for (; k < n && this.fadeOut > 0; k++, this.fadeOut--) {
                    const g = this.fadeOut / (this.FADE + 1);
                    for (let c = 0; c < output.length; c++) output[c][k] = this.lastOut[c] * g;
                }
                for (let c = 0; c < output.length; c++) output[c].fill(0, k);
            }

            /**
             * Takes the next \`frames\` samples per channel off the queue.
             * @param {number} frames No more than is held.
             * @returns {Float32Array} Them, interleaved.
             */
            _take(frames) {
                const taken = new Float32Array(frames * this.channels);
                for (let at = 0; at < taken.length;) {
                    const head = this.currentAudioData
                        ? this.currentAudioData.subarray(this.currentDataOffset) : this.audioBufferQueue.shift();
                    const part = head.subarray(0, taken.length - at);
                    taken.set(part, at);
                    at += part.length;
                    this.currentAudioData = part.length < head.length ? head.subarray(part.length) : null;
                    this.currentDataOffset = 0;
                }
                this.held -= frames;
                return taken;
            }

            /**
             * Cuts the next \`frames\` samples per channel out of what is held,
             * blending their head into the head of what follows: it continues
             * whatever played before the cut, so the seam starts where the
             * audio left off. A cut shorter than the blend, or that leaves less
             * than one, is not made.
             * @param {number} frames Samples per channel to cut.
             */
            _cut(frames) {
                if (frames < this.FADE || this.held < frames + this.FADE) return;
                const gone = this._take(frames);
                const next = this._take(this.FADE);
                this.droppedSamples += frames;
                this.trimMargin -= frames;
                this.cleanMargin -= frames;
                const ch = this.channels;
                for (let i = 0; i < next.length; i++) {
                    next[i] = gone[i] + (next[i] - gone[i]) * (Math.floor(i / ch) + 1) / (this.FADE + 1);
                }
                if (this.currentAudioData) this.audioBufferQueue.unshift(this.currentAudioData);
                this.currentAudioData = next;
                this.held += this.FADE;
            }

            /**
             * Deepens the reserve after an underrun that a packet ended: by how
             * late that packet was, DEEPEN at the least and twice that at the
             * most: one long stall is no measure of the path. While the page
             * loads it deepens by the least. It does not wait to see whether the
             * packet was late or the client's clock runs fast: refilled no deeper,
             * a queue that drifts dry is dry again within seconds.
             *
             * The third underrun in a row at the deepest reserve, with no clean
             * stretch and no packet between them that only its depth rode out,
             * tells of stalls longer than any reserve allowed here: its delay
             * buys nothing, so the reserve goes back to the lesser one and stays
             * there until a stretch is clean.
             */
            _deepen() {
                const most = this.settling > 0 ? this.DEEPEN : 2 * this.DEEPEN;
                if (this.path !== 'starved' && this.reserve >= this.RESERVE_MAX && ++this.futile >= 3) {
                    this.limit = this.reserve = this._lesser();
                } else this.reserve = Math.min(this.reserve + Math.min(Math.max(this.pendingUnderrunSamples, this.DEEPEN), most), this._ceiling());
                this.underrunSamples += this.pendingUnderrunSamples;
                this.underrunPending = false;
                this.pendingUnderrunSamples = 0;
                if (this.shrunk) this.cleanNeeded = this.CLEAN_LONG;
                this.shrunk = false;
                this.cleanCount = 0;
                this.cleanMargin = Infinity;
            }

            /** The reserve kept where the deepest one proves futile. */
            _lesser() {
                return this.RESERVE_MIN + 2 * this.DEEPEN;
            }

            /** Starts a trim window anew. */
            _restartTrim() {
                this.trimCount = 0;
                this.trimMargin = Infinity;
            }

            /**
             * Restarts priming after the queue ran dry: after the quiet mark
             * that is the sender's silence, otherwise what ends it says
             * whether the reserve deepens.
             * @param {number} samples Samples zero-filled when it ran dry.
             */
            _reprime(samples) {
                this.priming = true;
                this._restartTrim();
                if (this.senderQuiet) return;
                this.underrunPending = true;
                this.pendingUnderrunSamples += samples;
            }

            /**
             * Sizes the reserve for packets of \`frames\` samples per channel, starting it
             * over: at one packet, or 10 ms where that is less, and never under what the
             * user picked. It never shrinks under that, and may deepen to 50 ms over the
             * pick, or while the path starves the audio to within 20 ms of
             * ${AUDIO_STARVED_CEILING_MS} ms; 20 ms over that and the packet arriving, the
             * oldest samples are cut.
             * @param {number} frames Samples per channel in one packet.
             */
            _learnFrame(frames) {
                if (!(frames > 0) || frames === this.frameSamples) return;
                this.frameSamples = frames;
                this.HEADROOM = Math.round(sampleRate * 0.02);
                this.DEEPEN = Math.max(Math.min(frames, 2 * this.STEP), this.STEP);
                this.RESERVE_MIN = Math.max(Math.min(frames, Math.round(sampleRate * 0.01)), this.pickedReserve);
                this.RESERVE_MAX = this.pickedReserve + Math.max(Math.round(sampleRate * 0.05), frames);
                this.RESERVE_STARVED = Math.round(sampleRate * (${AUDIO_STARVED_CEILING_MS} - 20) / 1000);
                this.reserve = this.RESERVE_MIN;
                this.futile = 0;
                this.limit = Infinity;
            }

            /**
             * Takes a new pick while the sound plays. A deeper reserve is filled
             * by pausing once for what it lacks; what a smaller one leaves over
             * goes with the next trim.
             * @param {number} ms The least reserve, or 0 for one packet.
             */
            _pickReserve(ms) {
                const picked = Math.round(sampleRate * ms / 1000);
                if (picked === this.pickedReserve) return;
                this.pickedReserve = picked;
                const frames = this.frameSamples, was = this.reserve;
                this.frameSamples = 0;
                this._learnFrame(frames);
                this.reserveBeforeNarrowed = this.reserve;
                if (this.reserve > was && !this.priming) {
                    this.priming = true;
                    this.fadeOut = this.FADE;
                }
                this._restartTrim();
                this.cleanCount = 0;
                this.cleanMargin = Infinity;
            }

            /** How deep the reserve may go: further while the path starves the audio, less where depth proved futile. */
            _ceiling() {
                return this.path === 'starved' ? this.RESERVE_STARVED : Math.min(this.RESERVE_MAX, this.limit);
            }

            /**
             * The server's word, through the socket, on the audio's path
             * (AUDIO_PATH_HOLD_MS): 'starved', 'narrowed' or 'wide'. Starved, an
             * underrun deepens the reserve past the ceiling a jittery path is
             * held to, and the clean stretch that shrinks it is shorter; starved
             * no more but still narrowed, the reserve and the queue go back
             * under that ceiling. Wide again, the reserve goes back to what it
             * was before the path narrowed, and what is held past it is cut at
             * once, so the delay after a narrowed path widens again is the one
             * before.
             * @param {string} path The path as the socket reads it now.
             */
            _path(path) {
                if (path === this.path) return;
                const was = this.path;
                this.path = path;
                if (was === 'wide') {
                    this.reserveBeforeNarrowed = this.reserve;
                    return;
                }
                if (path === 'starved') return;
                const reserve = path === 'wide' ? Math.max(this.reserveBeforeNarrowed, this.RESERVE_MIN) : this.RESERVE_MAX;
                this.reserve = Math.min(this.reserve, reserve, this.RESERVE_MAX);
                this._cut(this.held - this.reserve - this.frameSamples - (path === 'wide' ? 0 : this.HEADROOM));
                this._restartTrim();
                this.cleanCount = 0;
                this.cleanMargin = Infinity;
                this.cleanNeeded = this.CLEAN;
                this.shrunk = false;
                this.futile = 0;
                this.limit = Infinity;
            }
        }
        registerProcessor('audio-frame-processor', AudioFrameProcessor);
      `;
      await audioContext.audioWorklet.addModule(workletModuleURL(audioWorkletProcessorCode));
      const workletChannels = playbackChannels;
      if (workletChannels > 2) {
        try {
          audioContext.destination.channelCount = Math.min(
            workletChannels, audioContext.destination.maxChannelCount || workletChannels);
        } catch (e) {
          console.warn('Could not widen audio destination:', e);
        }
      }
      audioWorkletNode = new AudioWorkletNode(audioContext, 'audio-frame-processor', {
        numberOfOutputs: 1,
        outputChannelCount: [workletChannels],
        processorOptions: { channels: workletChannels, reserveMs: audioReserveMs() }
      });
      audioWorkletProcessorPort = audioWorkletNode.port;
      wireDecoderToWorklet();
      audioWorkletProcessorPort.onmessage = (event: MessageEvent<{ type: string; size: number; durationMs: number; underrunSamples?: number; droppedOldest?: number; level?: number; peak: number }>): void => {
        if (event.data.type === 'audioBufferSize') {
            window.currentAudioBufferSize = event.data.size;
            window.currentAudioBufferDuration = event.data.durationMs;
            if (event.data.underrunSamples !== undefined) {
              window.currentAudioUnderrunSamples = event.data.underrunSamples;
            }
            if (event.data.droppedOldest !== undefined) {
              window.currentAudioWorkletDropped = event.data.droppedOldest;
            }
            if (event.data.level !== undefined) {
              // Output RMS as a 0 to 100 level for the dashboards' audio meter.
              window.currentAudioLevel = Math.min(100, Math.round(event.data.level * 141));
            }
            peakPlayed = Math.max(peakPlayed, event.data.peak * audioGainNode.gain.value);
            peakReported?.();
        }
      };
      audioGainNode = audioContext.createGain();
      audioGainNode.gain.value = playbackMuted ? 0 : currentVolume;
      audioWorkletNode.connect(audioGainNode);
      audioGainNode.connect(audioContext.destination);
      console.log('Playback AudioWorkletProcessor initialized and connected through a GainNode for volume control.');
      await applyOutputDevice();

      // Null where the pipeline was taken down while the output device was set.
      if (audioWorkletProcessorPort) startAudioDecoder();
    } catch (error) {
      console.error('Error initializing Playback AudioWorklet:', error);
      if (audioContext) void closeWorkletContext(audioContext, audioWorkletNode);
      audioContext = null;
      releaseOutputRoute();
      audioWorkletNode = null;
      audioWorkletProcessorPort = null;
    }
    } finally {
      window.isAudioInitializing = false;
    }
    // The server's settings came while the pipeline was being built.
    if (audioContext && !playbackFitsSettings()) return initializeAudio();
  }

  refitAudio = (): void => {
    if (audioContext && !playbackFitsSettings()) void initializeAudio();
  };

  /** Reinitializes the audio decoder in its worker, building the whole pipeline first if it is missing. */
  async function initializeDecoderAudio(): Promise<void> {
    if (!audioDecodable()) return;
    if (audioDecoderWorker) {
      console.log('[Main] Requesting Audio Decoder Worker to reinitialize its decoder.');
      audioDecoderWorker.postMessage({
        type: 'reinitialize'
      });
    } else {
      console.warn('[Main] Cannot initialize decoder audio: Audio Decoder Worker not available. Call initializeAudio() first.');
      if (clientMode === 'websockets' && !audioContext) {
        console.log('[Main] Audio context missing, attempting to initialize full audio pipeline for websockets.');
        await initializeAudio();
      }
    }
  }

  const ws_protocol = location.protocol === 'http:' ? 'ws://' : 'wss://';
  const websocketEndpointURL = new URL(`${ws_protocol}${window.location.host}${pathname}`);
  // A token from the page's fragment rides the subprotocols, never the URL.
  const tokenProtocols = sessionTokenProtocols();
  const wsParams = new URLSearchParams();
  if (isTokenAuthMode) {
      if (tokenProtocols.length === 0) wsParams.set('token', authToken);
  } else if (isSharedMode) {
      // The role and slot ride as query parameters; a fragment never reaches the server.
      wsParams.set('role', 'viewer');
      if (detectedSharedModeType && detectedSharedModeType.startsWith('player')) {
          const playerSlot = detectedSharedModeType.replace('player', '');
          if (Number(playerSlot) >= 2 && Number(playerSlot) <= 4) {
              wsParams.set('slot', playerSlot);
          }
      }
  }
  if ([...wsParams.keys()].length > 0) websocketEndpointURL.search = wsParams.toString();
  // Under /api like the signaling socket, so one proxy rule covers everything.
  websocketEndpointURL.pathname += 'api/websockets';

  /**
   * The address to connect to now: which page this is, so that it finds the
   * place it had, and whether it only watches (`watchesOnly`).
   */
  const sessionURL = (): URL => {
    const url = new URL(websocketEndpointURL.href);
    for (const [name, value] of [['tab', pageTabId()], ['browser', browserId()], ['display', displayId], ['watch', watchesOnly ? '1' : null]] as const) {
      if (value) url.searchParams.set(name, value);
    }
    return url;
  };

  // `?socket_worker=false` keeps the socket on the page, which is also what a
  // policy forbidding blob workers leaves; the fallback below is the same path.
  const socketWorkerParam = urlParams.get('socket_worker');
  const socketWorkerEnabled = (socketWorkerParam !== null)
    ? (socketWorkerParam.toLowerCase() === 'true')
    : getBoolParam('socket_worker', true);
  // The count of what a socket read on this page has handed over, where one is.
  let directReceived: (() => number) | null = null;
  /** Opens the session socket on the page, counted here as the worker counts its own. */
  const openPageSocket = (): void => {
    const direct = new WebSocket(sessionURL().href, tokenProtocols);
    direct.binaryType = 'arraybuffer';
    let received = 0;
    const countReceived = (event: MessageEvent): void => {
      const data: unknown = event.data;
      if (data instanceof ArrayBuffer) received += data.byteLength;
      else if (typeof data === 'string' && data.startsWith('_ping,')) {
        event.stopImmediatePropagation();
        try { direct.send('_pong,' + data.slice(6)); } catch (e) { /* a closing socket */ }
      }
    };
    direct.addEventListener('message', countReceived);
    directReceived = () => received;
    websocket = asSessionSocket(direct);
  };
  /**
   * What to ask for a WebTransport session with: nothing in the server's
   * other mode, on a page that can have none (`webTransportBar`), or once the
   * network is known not to carry it: an offer came to nothing on a page that
   * never had a session, or two attempts in a row did on one that had. A
   * `trial` is what finds that the network carries it after all.
   */
  const webTransportAsk = (trial = false): WebTransportAsk | undefined => {
    if (!trial) webTransportAsked = false;
    if (!webTransportWanted || webTransportBar() !== null) return undefined;
    if (!trial && webTransportFailed >= (webTransportOpened ? 2 : 1)) return undefined;
    const offer = sessionURL();
    offer.protocol = location.protocol;
    offer.pathname = offer.pathname.replace(/websockets$/, 'webtransport');
    offer.searchParams.delete('token');
    if (!trial) webTransportAsked = true;
    return { offer: offer.href, headers: sessionAuthHeaders(), patience: WEBTRANSPORT_PATIENCE_MS, again: webTransportOpened, trial };
  };
  /**
   * Tells the dashboard the server's mode and, where that is WebTransport and
   * this page streams over the WebSocket, why: `browser` (`webTransportBar`;
   * outside a secure context nothing streams here, `runPreflightChecks`),
   * `network` where a session did not open or did not hold, else `none`, as of a server that has none for this page, or a page
   * whose policy keeps the socket out of a worker.
   */
  const tellTransport = (): void => {
    let reason: string | null = null;
    if (webTransportWanted && !webTransportOn) {
      const network = webTransportFailed > 0 || webTransportOutcome === 'unreached';
      reason = webTransportBar() ?? (network ? 'network' : 'none');
    }
    describeClient();
    window.postMessage({ type: 'streamTransport', mode: webTransportWanted ? 'webtransport' : 'websockets', reason }, window.location.origin);
  };
  /**
   * Follows the server's mode, which it names on every connection and again
   * when somebody switches it. Another transport takes a new socket, opened as
   * after a drop: the page keeps its picture and sound, and the server the
   * display and its capture. A page that cannot have a session stays as it is.
   */
  const followTransport = (mode: unknown): void => {
    if (mode !== 'websockets' && mode !== 'webtransport') return;
    const wanted = mode === 'webtransport';
    if (wanted === webTransportWanted) { tellTransport(); return; }
    webTransportWanted = wanted;
    webTransportFailed = 0;
    webTransportOutcome = null;
    dropBeside();
    window.__SELKIES_STREAMING_MODE__ = mode;
    storeStreamMode(mode);
    const moves = wanted ? webTransportBar() === null && websocket instanceof WorkerWebSocket : webTransportOn;
    if (!moves) { tellTransport(); return; }
    console.log(`[websockets] The server streams over ${wanted ? 'WebTransport' : 'the WebSocket'} now; going over to it.`);
    changingTransport = true;
    websocket!.close();
  };
  /** Keeps what the user chose of the pipelines for the next socket (`resumeCarriedPipelines`), an uplink still starting among it. */
  const carryPipelines = (): void => {
    carriedPipelines ??= {
      // What a hidden tab paused, the user left on.
      toggled: new Set(pipelinesToggledByUser), video: isVideoPipelineActive || videoPausedForHiddenTab, audio: isAudioPipelineActive,
      microphone: isMicrophoneActive || (micPending !== null && !micPending.withdrawn && pipelinesToggledByUser.has('microphone')),
      webcam: isWebcamActive || (webcamCapture !== null && pipelinesToggledByUser.has('webcam')),
    };
  };
  /** What an attempt at a session came to. */
  const noteOutcome = (outcome: WebTransportOutcome): void => {
    webTransportOutcome = outcome;
    webTransportOpened ||= outcome === 'opened';
    if (outcome === 'blocked') webTransportFailed++;
    console.log(`[websockets] ${outcome === 'opened' ? 'Connected over WebTransport' : `No WebTransport session (${outcome})`}.`);
  };
  /** A socket being opened beside the one in use, and the timer of the next. */
  let beside: WorkerWebSocket | null = null;
  let besideTimer: number | null = null;
  /** The socket gone over from, whose stream runs on until the next one's begins. */
  let leaving: SessionSocket | null = null;
  let leavingTimer: number | null = null;
  /** Lets go of the socket being opened beside the one in use, and of the plan for one. */
  const dropBeside = (): void => {
    if (besideTimer !== null) clearTimeout(besideTimer);
    besideTimer = null;
    const last = beside;
    beside = null;
    if (last) {
      last.onopen = last.onclose = last.onoutcome = null;
      last.close();
    }
    // Held for a socket that is not coming.
    if (inputHeldSince && !reconnectingInPlace && websocket?.readyState === WebSocket.OPEN) flushHeldInput();
  };
  /** Ends the socket gone over from. */
  const endLeaving = (): void => {
    if (leavingTimer !== null) clearTimeout(leavingTimer);
    leavingTimer = null;
    const last = leaving;
    leaving = null;
    if (!last) return;
    last.onmessage = null;
    last.close();
  };
  /**
   * Opens a socket beside the one in use, which the page goes over to as it opens.
   * @param ask What to ask for a WebTransport session with; without, it is a WebSocket.
   * @param missed Called where none opened.
   */
  const openBeside = (ask: WebTransportAsk | undefined, missed: () => void): WorkerWebSocket => {
    const next = new WorkerWebSocket(sessionURL().href, playsAudio(), tokenProtocols, undefined, ask);
    beside = next;
    // Not where another page has taken the session meanwhile.
    next.onopen = (): void => { if (sessionOver) dropBeside(); else goOver(next); };
    next.onclose = (): void => { dropBeside(); missed(); };
    return next;
  };
  /**
   * Plans the trial of a session beside the WebSocket a page fell back to: the
   * network may carry UDP by then. It touches nothing until it has shown that
   * its path holds; the input is then held for as long as the WebSocket takes
   * to hand over what was sent before, so that nothing overtakes it.
   */
  const planTrial = (): void => {
    if (besideTimer !== null || beside || webTransportOn || !webTransportWanted || webTransportBar() !== null || sessionOver) return;
    // The server offers none, or was not asked yet.
    if (webTransportOutcome === null || webTransportOutcome === 'none' || webTransportOutcome === 'opened' && !webTransportFailed) return;
    // Pages of one address that lost it together do not come back together.
    besideTimer = setTimeout((): void => {
      besideTimer = null;
      const last = websocket;
      if (document.hidden || clipboardSends || reconnectingInPlace || !(last instanceof WorkerWebSocket) || last.readyState !== WebSocket.OPEN) { planTrial(); return; }
      const ask = webTransportAsk(true);
      if (!ask) return;
      webTransportWait = Math.min(2 * webTransportWait, WEBTRANSPORT_TRIAL_MAX_MS);
      const next = openBeside(ask, planTrial);
      next.onoutcome = (outcome: WebTransportOutcome): void => {
        console.log(`[websockets] WebTransport tried again: ${outcome}.`);
        if (outcome !== 'opened') return;
        inputHeldSince = performance.now();
        void last.drained().then((): void => { if (beside === next && !sessionOver) next.take(); });
      };
    }, webTransportWait * (1 + Math.random() / 4));
  };
  /**
   * Opens a socket beside a session gone silent, a session where the network
   * still carries one and else a WebSocket, and lets it go where the session
   * speaks again first.
   */
  const onSilence = (silent: boolean): void => {
    dropBeside();
    if (!silent) return;
    console.log('[websockets] The WebTransport session went silent; opening another connection beside it.');
    const open = (): void => {
      openBeside(webTransportAsk(), (): void => { besideTimer = setTimeout((): void => { besideTimer = null; open(); }, BESIDE_AGAIN_MS); }).onoutcome = noteOutcome;
    };
    open();
  };
  /**
   * Goes over to a socket that opened beside the one in use, whose picture and
   * sound run on until the new stream begins (`endLeaving`); its messages are
   * the new socket's from here on. The microphone and the webcam stop and start
   * again there, and the MIDI inputs are named to it, as over a reconnect.
   */
  const goOver = (next: WorkerWebSocket): void => {
    const last = websocket!;
    beside = null;
    if (webTransportOn) sessionLeft(1006);
    else webTransportFailed = 0;
    webTransportOn = next.outcome === 'opened';
    webTransportOpened ||= webTransportOn;
    if (webTransportOn) webTransportOutcome = 'opened';
    // The network keeps the page off a session, however long the last one had held.
    else webTransportFailed ||= 1;
    console.log(`[websockets] Going over to ${webTransportOn ? 'WebTransport' : 'the WebSocket'}.`);
    endLeaving();
    leaving = last;
    leavingTimer = setTimeout(endLeaving, GO_OVER_MS);
    last.onopen = last.onerror = last.onclose = null;
    last.onsilence = null;
    last.onmessage = (event: SocketMessage): void => {
      const kind = event.data instanceof ArrayBuffer && event.data.byteLength > 0 ? new Uint8Array(event.data, 0, 1)[0] : 0;
      if (kind === 0x01 || kind === 0x03 || kind === 0x04) onSocketMessage(event);
    };
    pageVisibilityWanted = false;
    pagePings.closed();
    streamStats.disconnected();
    midi.disconnected();
    incomingClipboard.reset();
    if (!inputHeldSince) inputHeldSince = performance.now();
    carryPipelines();
    if (!isSharedMode) { stopMicrophoneCapture(); stopWebcamCapture(); }
    modeSinceOpen = false;
    wsGzTx = false;
    streamStarted = false;
    reconnectingInPlace = true;
    if (reconnectNoticeTimer !== null) clearTimeout(reconnectNoticeTimer);
    reconnectNoticeTimer = setTimeout((): void => {
      reconnectNoticeTimer = null;
      if (streamStarted) return;
      endReconnectInPlace();
      if (isVideoPipelineActive && statusDisplayElement) statusDisplayElement.classList.remove('hidden');
    }, RECONNECT_NOTICE_MS);
    websocket = next;
    wireSessionSocket();
    bindSessionSocket();
    websocket.onopen!();
  };
  /** Counts how long the session that ended had held: one cut at once counts as failed. */
  const sessionLeft = (code?: number): void => {
    webTransportOn = false;
    const held = performance.now() - socketOpenedAt;
    if (held >= RECONNECT_STABLE_MS) webTransportFailed = 0;
    else if (code === 1006) webTransportFailed++;
    if (held >= WEBTRANSPORT_HELD_MS) webTransportWait = WEBTRANSPORT_TRIAL_MS;
  };
  /** Wires the decoders' lines into the socket just opened. */
  const wireSessionSocket = (): void => {
    // The socket itself is in a worker, so this handle is what page-side
    // tooling has to observe or close the transport through.
    window.selkiesTransport = websocket;
    wireSocketToDecoder();
    // A fresh socket worker holds the divert default; re-point it.
    videoDivertOn = false;
    wireSocketToVideoWorker();
  };
  /**
   * Opens the session socket and wires the decoders' lines into it; the page
   * binds its handlers to it next (`bindSessionSocket`). Runs again for each
   * in-place reconnect. The socket is read in a worker unless
   * `socket_worker=false` or the page's policy refuses workers
   * (`workersBlocked`): then on the page, where a busy thread costs audio its
   * cadence, as it does in Gecko with the worker too (`SOCKET_WORKER_SRC`),
   * which is still better than no session. Engines report that
   * refusal after the worker was handed back, so a worker socket the policy
   * refused is replaced by a page socket in place.
   */
  const openSessionSocket = (): void => {
    directReceived = null;
    try {
      if (!socketWorkerEnabled) throw new Error('socket_worker=false');
      if (workersBlocked()) throw new Error("the page's Content-Security-Policy refuses workers");
      const candidate: WorkerWebSocket = new WorkerWebSocket(sessionURL().href, playsAudio(), tokenProtocols, (): void => {
        if (websocket !== candidate) return;
        console.warn("[websockets] the page's Content-Security-Policy refused the socket worker; reading on the page");
        openPageSocket();
        wireSessionSocket();
        bindSessionSocket();
      }, webTransportAsk());
      websocket = candidate;
      if (streamStats.open) websocket.setStats!(true);
    } catch (e) {
      if (socketWorkerEnabled) console.warn('[websockets] socket worker unavailable, reading on the page:', e);
      openPageSocket();
    }
    wireSessionSocket();
  };
  openSessionSocket();

  /**
   * Acks the newest video frame the client is done with, so the server can
   * pace its sends against what this client actually keeps up with. JPEG
   * composites on the page and acks what reached the screen; a client whose
   * rendering falls behind is then throttled instead of being sent frames it
   * will never show. Full-frame video presents through sinks the page cannot
   * observe, so there the newest received id is the best the client knows. An unchanged id is repeated every ACK_HEARTBEAT_MS, the
   * liveness signal an idle damage-gated stream otherwise lacks.
   */
  const sendBackpressureAck = (): void => {
    // While the divert runs, the socket worker acks the newest id itself, on
    // this same cadence, through a stalled page in Chromium; Gecko and
    // WebKit's Linux ports hold its acks with the page (SOCKET_WORKER_SRC).
    // The frames of a socket gone over from are nothing the next one counts.
    if (videoDivertOn || leaving) return;
    if (websocket && websocket.readyState === WebSocket.OPEN) {
      try {
        const fromPresent = currentEncoderMode === 'jpeg' && lastPresentedVideoFrameId !== null;
        const acked = fromPresent ? lastPresentedVideoFrameId : lastReceivedVideoFrameId;
        const at = fromPresent ? lastPresentedVideoFrameAt : lastReceivedVideoFrameAt;
        const now = performance.now();
        if (acked !== -1 && acked !== null &&
            (acked !== lastAckSentId || now - lastAckSentAt >= ACK_HEARTBEAT_MS || now - at < ACK_HEARTBEAT_MS)) {
          // How long this id waited for the tick; the server subtracts it so a
          // throttled ack cadence is not reported as network latency. The
          // stamp is this clock as the ack leaves, and the count of what the
          // socket has handed over follows it: the socket worker stamps by its
          // own clock and adds its count as the ack passes it, this page where
          // it reads the socket itself.
          const held = Math.max(0, Math.round(now - at));
          const counted = directReceived ? ` ${directReceived()}` : '';
          websocket.send(`CLIENT_FRAME_ACK ${acked} ${held} ${(performance.timeOrigin + now).toFixed(1)}${counted}`);
          lastAckSentId = acked; lastAckSentAt = now;
        }
      } catch (error) {
        console.error('[Backpressure] Error sending frame ACK:', error);
      }
    }
  };

  /**
   * Metrics tick: refreshes the audio buffer depth the backpressure gates
   * read and publishes `window.fps` — composites presented per second for
   * JPEG, and the wire's frame ids per second for full-frame video, whose
   * sinks present outside the page — independent of whether a dashboard is
   * open.
   */
  const sendClientMetrics = (): void => {
    if (audioWorkletProcessorPort) {
      audioWorkletProcessorPort.postMessage({
        type: 'getBufferSize'
      });
    }
    describeClient();
    // A shared page keeps its local audio stats live but sends nothing.
    if (isSharedMode) return;

    const now = performance.now();
    const elapsedWire = now - lastWireFpsUpdateTime;
    const elapsedFullFrame = now - lastFpsUpdateTime;
    const fpsUpdateInterval = 1000;

    const wireFrameIds = uniqueWireFrameIdsThisPeriod.size + divertedWireFramesThisPeriod;
    if (wireFrameIds > 0) {
      if (elapsedWire >= fpsUpdateInterval) {
        window.fps = Math.round((wireFrameIds * 1000) / elapsedWire);
        uniqueWireFrameIdsThisPeriod.clear();
        divertedWireFramesThisPeriod = 0;
        lastWireFpsUpdateTime = now;
        frameCount = 0;
        lastFpsUpdateTime = now;
      }
    } else if (frameCount > 0) {
      if (elapsedFullFrame >= fpsUpdateInterval) {
        const fullFrameFps = (frameCount * 1000) / elapsedFullFrame;
        window.fps = Math.round(fullFrameFps);
        frameCount = 0;
        lastFpsUpdateTime = now;
        lastWireFpsUpdateTime = now;
      }
    } else {
      if (elapsedWire >= fpsUpdateInterval || elapsedFullFrame >= fpsUpdateInterval) {
        window.fps = 0;
        lastFpsUpdateTime = now;
        lastWireFpsUpdateTime = now;
      }
    }

    retireCrashCountWhenHealthy();
    checkVideoOutputWatchdog();
  };

  /**
   * Starts the session's sound on a page that came back from a second display
   * (`switchDisplayInPlace`), once the server's settings are here: the pipeline
   * is built where the page never had one, and its decoder started over where
   * it did.
   */
  resumeAudioForPrimaryDisplay = (): void => {
    void initializeAudio().then((kept: true | undefined): void => {
      if (!kept) void initializeDecoderAudio();
      if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: true } });
      if (websocket && websocket.readyState === WebSocket.OPEN) {
        if (serverSettingsReceived) {
          try { websocket.send('START_AUDIO'); } catch (e) { /* closed */ }
        } else {
          pendingInitialAudioStart = true;
        }
      }
    });
  };

  /**
   * Sends the initial SETTINGS payload (every stored user pick, the client
   * geometry or manual resolution, the `scaling_dpi` the desktop is asked for
   * seeded into this very first payload so the desktop comes up at the right
   * density without a second capture restart, the display identity, the
   * keyboard layout, and the audio-RED capability; a secondary sends only its
   * own suffixed per-display keys, never the primary's), advertises gzip,
   * requests the cache-only clipboard, and starts the metrics and ack timers.
   * That `scaling_dpi` is `effectiveScalingDpi`, the value a live change
   * sends, never the stored pick as it stands: under CSS scaling with an
   * automatic resolution the pick already divides the requested resolution,
   * so the desktop is asked for 96 rather than scaled a second time.
   */
  const onSocketOpen = async (): Promise<void> => {
    console.log('[websockets] Connection opened!');
    socketOpenedAt = performance.now();
    reconnectUnopened = 0;
    initialSettingsSent = false;
    greeted = false;
    // Each connection starts over: the server registers it by the start
    // policy, applied here again by its first server_settings payload. A
    // reconnect in place keeps what the user chose (`resumeCarriedPipelines`).
    const carried = carriedPipelines;
    pipelinesToggledByUser = carried ? new Set(carried.toggled) : new Set();
    serverSettingsReceived = false;
    pendingInitialAudioStart = false;
    audioDecoderFailures = 0;
    isVideoPipelineActive = carried && carried.toggled.has('video') ? carried.video : true;
    isAudioPipelineActive = carried && carried.toggled.has('audio') ? carried.audio : (displayId === 'primary');
    if (!isSharedMode) isMicrophoneActive = false;
    window.postMessage({
      type: 'pipelineStatusUpdate',
      video: isVideoPipelineActive,
      audio: isAudioPipelineActive
    }, window.location.origin);
    // This start and the status before the probes below: the server's MODE, and the
    // server_settings that follows it without waiting for this page's SETTINGS, can land
    // while they run, and the state they leave must stand.
    status = 'connected_waiting_mode';
    loadingText = 'Connection established. Waiting for server mode...';
    updateStatusDisplay();
    await settleFullColorSupport();
    await settleTenBitSupport();
    if (await h264FramingReady === 'avcc') console.info('[Selkies] H.264 decodes here with an avcC description; frames are reframed for it.');
    // The first answer is the baseline; a later one that differs is a new build.
    void entryPageChanged().then((changed: boolean): void => { if (changed) location.reload(); });
    wsEverOpened = true;
    noteAudioCoding(null);
    streamModeSettled();
    if (typeof DecompressionStream !== 'undefined') {
      try { websocket!.send('_gz,1'); } catch (e) { /* handshake is best-effort */ }
    }
    // The server's `_ping,<n>` is answered where the socket is read, past proxies that answer
    // a protocol ping themselves.
    // Over WebTransport none can stand between, and this page's own code answers its pings.
    if (!webTransportOn) { try { websocket!.send('_ping,1'); } catch (e) { /* handshake is best-effort */ } }
    // Padding frames (0x07) are dropped unread, so the server may probe this path with them.
    try { websocket!.send('_pad,1'); } catch (e) { /* handshake is best-effort */ }
    // Pieces (0x09) of a large message are joined back before anything reads them.
    try { websocket!.send('_frag,1'); } catch (e) { /* handshake is best-effort */ }
    try { websocket!.send('_stillparts,1'); } catch (e) { /* handshake is best-effort */ }
    try { websocket!.send('_still,1'); } catch (e) { /* handshake is best-effort */ }
    // A shared viewer says so too: one page that does not has every page sent plain Opus.
    try { websocket!.send('_audio,red,pcm'); } catch (e) { /* handshake is best-effort */ }
    window.postMessage({ type: 'trackpadModeUpdate', enabled: trackpadMode }, window.location.origin);
    if (!isSharedMode) {
      const settingsPrefix = `${storageAppName}_`;
      const settingsToSend: Record<string, unknown> = {};
      const dpr = streamDensity();

      const knownSettings = [
        'video_crf', 'encoder', 'manual_resolution',
        'audio_bitrate', 'audio_codec', 'audio_frame_duration_ms', 'video_fullcolor', 'video_10bit', 'video_streaming_mode',
        'jpeg_quality', 'paint_over_jpeg_quality', 'use_cpu', 'cpu_encode_threading', 'video_paintover_crf',
        'video_paintover_burst_frames', 'use_paint_over_quality', 'video_lossless_still',
        'enable_binary_clipboard', 'rate_control_mode', 'video_bitrate',
        'force_aligned_resolution'
      ];
      const booleanSettingKeys = [
        'manual_resolution', 'video_fullcolor', 'video_10bit', 'video_streaming_mode',
        'use_cpu', 'cpu_encode_threading', 'use_paint_over_quality', 'video_lossless_still',
        'enable_binary_clipboard', 'force_aligned_resolution'
      ];
      const integerSettingKeys = [
        'video_crf', 'audio_bitrate', 'jpeg_quality',
        'paint_over_jpeg_quality', 'video_paintover_crf',
        'video_paintover_burst_frames', 'video_bitrate'
      ];

      for (const key in localStorage) {
        if (Object.hasOwnProperty.call(localStorage, key) && key.startsWith(settingsPrefix)) {
          const unprefixedKey = key.substring(settingsPrefix.length);
          const displaySuffix = `_${displayId}`;
          const isSpecific = displayId !== 'primary' && unprefixedKey.endsWith(displaySuffix);
          const baseKey = isSpecific ? unprefixedKey.slice(0, -displaySuffix.length) : unprefixedKey;

          if (!isSpecific && displayId !== 'primary' && PER_DISPLAY_SETTINGS.includes(baseKey)) {
            continue;
          }
          if (knownSettings.includes(baseKey)) {
            if (!sendsStored(baseKey)) continue;
            let value: string | boolean | number | null = localStorage.getItem(key);
            if (booleanSettingKeys.includes(baseKey)) {
              value = (value === 'true');
            } else if (integerSettingKeys.includes(baseKey)) {
              value = Number.parseInt(value!, 10);
              if (Number.isNaN(value)) continue;
            }
            settingsToSend[baseKey] = value;
          }
        }
      }

      if (settingsToSend.encoder !== undefined && encoderIsFallback()) settingsToSend.encoderFallback = true;
      if (window.manual_resolution && manual_width != null && manual_height != null) {
        settingsToSend['manual_resolution'] = true;
        settingsToSend['manual_width'] = alignResolution(manual_width);
        settingsToSend['manual_height'] = alignResolution(manual_height);
      } else {
        const videoContainer = document.querySelector('.video-container');
        const rect = videoContainer ? videoContainer.getBoundingClientRect() : {
          width: window.innerWidth,
          height: window.innerHeight
        };
        settingsToSend['manual_resolution'] = false;
        [settingsToSend['initialClientWidth'], settingsToSend['initialClientHeight']] =
          floorRequest(capStreamSize(Math.floor(rect.width * dpr + 1e-9), Math.floor(rect.height * dpr + 1e-9))
            .map(alignResolution));
      }

      settingsToSend['scaling_dpi'] = effectiveScalingDpi();
      framerateAsked = requestedStreamFramerate();
      if (framerateAsked !== null) settingsToSend['framerate'] = framerateAsked;
      if (detectedKeyboardLayout) {
        settingsToSend['keyboardLayout'] = detectedKeyboardLayout;
      }
      settingsToSend['color_scheme'] = currentColorScheme();
      settingsToSend['useCssScaling'] = useCssScaling;
      settingsToSend['displayId'] = displayId;
      settingsToSend['tabId'] = pageTabId();
      const ccStart = recalledCcStart(displayId);
      if (ccStart !== null) settingsToSend['ccStartKbps'] = ccStart;
      settingsToSend['displayScale'] = currentDisplayScale(dpr);
      reportedStreamDensity = dpr;
      if (displayId !== 'primary') {
          settingsToSend['displayPosition'] = displayPosition;
      }
      settingsToSend['audioRedundancy'] = true;

      const initialWidth = window.manual_resolution && manual_width != null && manual_height != null
        ? alignResolution(manual_width)
        : Number(settingsToSend['initialClientWidth'] || 0);
      const initialHeight = window.manual_resolution && manual_width != null && manual_height != null
        ? alignResolution(manual_height)
        : Number(settingsToSend['initialClientHeight'] || 0);
      requestedStreamWidth = initialWidth;
      requestedStreamHeight = initialHeight;
      awaitingRequestedStreamSize = initialWidth > 0 && initialHeight > 0;
      if (decodedStreamWidth !== initialWidth || decodedStreamHeight !== initialHeight) {
        decodedStreamWidth = 0;
        decodedStreamHeight = 0;
      }
      const initialEncoder = typeof settingsToSend.encoder === 'string' ? settingsToSend.encoder : currentEncoderMode;
      const initialFullcolor = typeof settingsToSend.video_fullcolor === 'boolean' ? settingsToSend.video_fullcolor : video_fullcolor;
      const initialTenBit = typeof settingsToSend.video_10bit === 'boolean' ? settingsToSend.video_10bit : video_10bit;
      syncDecodePaceForStream({
        encoder: initialEncoder,
        width: initialWidth,
        height: initialHeight,
        fullcolor: initialFullcolor,
        tenBit: initialTenBit,
      }, false);

      try {
        const settingsJson = JSON.stringify(settingsToSend);
        const message = `SETTINGS,${settingsJson}`;
        websocket!.send(message);
        initialSettingsSent = true;
        // The socket may have been cut before the answer to a switch.
        announceDisplay(displayId);
        // A new socket starts the display unpaced; the pace follows the settings that claim it.
        if (decodePace !== null) sendDecodePace();
        console.log('[websockets] Sent initial settings (resolutions are physical) to server:', settingsToSend);
      } catch (e) {
        console.error('[websockets] Error constructing or sending initial settings:', e);
      }
    } else {
        // All a viewer's settings may say. Unasked, it is shown the primary.
        if (displayId !== 'primary') websocket!.send(`SETTINGS,${JSON.stringify({ displayId })}`);
        console.log("Shared mode: WebSocket opened. Waiting for 'MODE websockets' from server to start identification sequence.");
    }
    taggedClipboardFetch.armLegacyWindow(5000);
    websocket!.send('cr');
    console.log('[websockets] Sent initial clipboard request (cr) to server (cache-only).');
    greeted = true;
    flushHeldInput();

    if (metricsIntervalId === null) {
      metricsIntervalId = setInterval(sendClientMetrics, METRICS_INTERVAL_MS);
      console.log(`[websockets] Started client metrics every ${METRICS_INTERVAL_MS}ms.`);
    }
    if (!isSharedMode) {
        if (backpressureIntervalId === null) {
          backpressureIntervalId = setInterval(sendBackpressureAck, BACKPRESSURE_INTERVAL_MS);
          console.log(`[websockets] Started sending backpressure ACKs every ${BACKPRESSURE_INTERVAL_MS}ms.`);
        }
    }
  };

  /**
   * Order-preserving dispatch chain for received control text. Inflating a
   * 0x05 gzip frame is asynchronous, so control messages queue behind a
   * pending inflation to keep their arrival order (multipart clipboard
   * chunks); the chain is engaged only while one is pending, so the common
   * case stays synchronous. Media frames never queue: their frame ids order
   * them and the compression never touches them.
   */
  let __wsCtrlChain = Promise.resolve();
  let __wsGzPending = 0;
  const __inflateGz = async (buf: ArrayBuffer): Promise<string> => {
    const stream = new Response(new Blob([buf]).stream().pipeThrough(new DecompressionStream('gzip')));
    return new TextDecoder().decode(await stream.arrayBuffer());
  };

  /**
   * Whether the server echoed `_gz,1`, after which text sends of 512 bytes or
   * more (clipboard) are gzipped into 0x05 frames through each socket's
   * `send`, which `gzipTextSends` patches. Small text (input verbs) and binary
   * (microphone, webcam) are never wrapped, and a send chain keeps multipart
   * chunks in sequence.
   */
  let wsGzTx = false;
  let __wsSendChain = Promise.resolve();
  let __wsSendPending = 0;
  const __compressGz05 = async (str: string): Promise<ArrayBuffer> => {
    const buf = await new Response(new Blob([str]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer();
    const out = new Uint8Array(buf.byteLength + 1);
    out[0] = 0x05;
    out.set(new Uint8Array(buf), 1);
    return out.buffer;
  };
  const gzipTextSends = (sock: SessionSocket): void => {
    const rawSend = sock.send.bind(sock);
    sock.send = (data: string | ArrayBuffer | ArrayBufferView): void => {
      if (wsGzTx && typeof data === 'string' && data.length >= 512) {
        __wsSendPending++;
        __wsSendChain = __wsSendChain.then(async (): Promise<void> => {
          try { rawSend(await __compressGz05(data)); }
          catch (e) { rawSend(data); }
          finally { __wsSendPending--; }
        });
      } else if (typeof data === 'string' && __wsSendPending > 0) {
        __wsSendChain = __wsSendChain.then((): void => rawSend(data));
      } else {
        rawSend(data);
      }
    };
  };

  /**
   * Dispatches one message from the server (see the module docblock for the
   * framing): audio to the decode worker, JPEG stripes to the JPEG decoder,
   * H.264 to the worker, main, or per-stripe decoder the mode selects, and
   * every control text to its handler. Every video chunk clears the
   * START_VIDEO watchdog and bumps `window.videoChunksReceived`, the "encoded
   * video ever arrived" signal the visibility probe reads.
   * @param event
   */
  const __rawWsMessage = (event: SocketMessage): void => {
    if (event.data instanceof ArrayBuffer) {
      const arrayBuffer = event.data;
      const dataView = new DataView(arrayBuffer);
      if (arrayBuffer.byteLength < 1) return;
      // The server's padding while it probes a cut stream's path (`_pad,1`) carries nothing.
      if (dataView.getUint8(0) === 0x07) return;
      streamStats.noteBytes(arrayBuffer.byteLength);
      const dataTypeByte = dataView.getUint8(0);
      if (dataTypeByte === 0x08) {
        stillOverlay.receive(arrayBuffer);
        return;
      }
      // When the socket's thread took the message, or failing that now.
      const arrival = !streamStats.open ? Number.NaN : event.at! > 0 ? event.at! : performance.timeOrigin + performance.now();

      if (dataTypeByte === 0x03 || dataTypeByte === 0x04) {
        window.videoChunksReceived++;
        lastVideoChunkAt = performance.now();
        if (startVideoWatchdogTimer !== null) {
          clearStartVideoWatchdog();
        }
      }
      if (isSharedMode && (dataTypeByte === 0x03 || dataTypeByte === 0x04)) {
        lastSharedVideoChunkTime = performance.now();
        sharedStallRecoveryAttempts = 0;
        sharedStallNextRecoveryTime = 0;
      }

      if (dataTypeByte === 1) {
        if (!playsAudio()) return;

        const audioHeaderLength = 2;
        if (arrayBuffer.byteLength < audioHeaderLength) return;

        if ((isAudioPipelineActive || isSharedMode) && audioDecodable()) {
          if (audioDecoderWorker) {
            if (audioContext && audioContext.state !== 'running' && !playbackPaused()) {
              audioContext.resume().catch((e: unknown): void => console.error("Error resuming audio context", e));
            }
            const quiet = (new Uint8Array(arrayBuffer, 1, 1)[0] & AUDIO_QUIET) !== 0;
            if (quiet && arrayBuffer.byteLength <= 2) {
              audioDecoderWorker.postMessage({ type: 'quiet' });
              return;
            }
            const raw = (new Uint8Array(arrayBuffer, 1, 1)[0] & AUDIO_PCM) !== 0;
            noteAudioCoding(raw);
            if (raw) {
              if (!isSharedMode && window.currentAudioBufferDuration >= audioRelayCeiling()) {
                window.currentAudioDropped++;
                return;
              }
              audioDecoderWorker.postMessage({ type: 'pcm', data: { message: arrayBuffer, path: pageReadsPath() } }, [arrayBuffer]);
              return;
            }
            const opusFrames = extractOpusFrames(arrayBuffer).filter((opus: ArrayBuffer): number => opus.byteLength);
            for (let i = 0; i < opusFrames.length; i++) {
              if (!isSharedMode && window.currentAudioBufferDuration >= audioRelayCeiling()) {
                window.currentAudioDropped++;
                break;
              }
              audioDecoderWorker.postMessage({
                type: 'decode',
                data: {
                  opusBuffer: opusFrames[i],
                  timestamp: performance.now() * 1000,
                  quiet: quiet && i === opusFrames.length - 1,
                  path: pageReadsPath()
                }
              }, [opusFrames[i]]);
            }
          } else {
            console.warn("AudioDecoderWorker not ready. Attempting to initialize audio pipeline.");
            void initializeAudio().then((): void => {
              if (audioDecoderWorker && !(new Uint8Array(arrayBuffer, 1, 1)[0] & AUDIO_PCM)) {
                const opusFrames = extractOpusFrames(arrayBuffer);
                for (const opusDataArrayBuffer of opusFrames) {
                  if (opusDataArrayBuffer.byteLength === 0) continue;
                  if (!isSharedMode && window.currentAudioBufferDuration >= audioRelayCeiling()) { window.currentAudioDropped++; break; }
                  audioDecoderWorker.postMessage({
                    type: 'decode',
                    data: { opusBuffer: opusDataArrayBuffer, timestamp: performance.now() * 1000 }
                  }, [opusDataArrayBuffer]);
                }
              }
            });
          }
        }

      } else if (dataTypeByte === 0x03) {
        const jpegHeaderLength = 6;
        if (arrayBuffer.byteLength < jpegHeaderLength) return;
        // The JPEG rung of the refusal ladder lands with its first stripe.
        if (codecRefusalPending === 'jpeg') codecRefusalPending = null;

        const jpegFrameId = dataView.getUint16(2, false);
        stripeClock.note(jpegFrameId);
        if (!isSharedMode) { lastReceivedVideoFrameId = jpegFrameId; lastReceivedVideoFrameAt = performance.now(); }
        const stripe_y_start = dataView.getUint16(4, false);
        const jpegDataBuffer = arrayBuffer.slice(jpegHeaderLength);

        const canProcessJpeg =
          (!isSharedMode && isVideoPipelineActive && currentEncoderMode === 'jpeg') ||
          (isSharedMode && currentEncoderMode === 'jpeg');

        if (canProcessJpeg) {
          if (jpegDataBuffer.byteLength === 0) return;
          // Under way as the divert turned on.
          if (videoDivertOn && videoDivertStriped) { handStripeOver(arrayBuffer); return; }
          jpegStripesTaken.delete(stripe_y_start);
          jpegStripesTaken.set(stripe_y_start, arrayBuffer);
          void decodeAndQueueJpegStripe(stripe_y_start, jpegDataBuffer, jpegFrameId, arrival);
        }

      } else if (dataTypeByte === 0x04) {
        const EXPECTED_HEADER_LENGTH = 12;
        if (arrayBuffer.byteLength < EXPECTED_HEADER_LENGTH) return;

        const video_frame_type_byte = dataView.getUint8(1);
        const vncFrameID = dataView.getUint16(2, false);
        stripeClock.note(vncFrameID);
        if (!isSharedMode) {
            lastReceivedVideoFrameId = vncFrameID;
            lastReceivedVideoFrameAt = performance.now();
            // Full-frame video presents through sinks the page cannot count, so its
            // rate is measured off the wire.
            uniqueWireFrameIdsThisPeriod.add(lastReceivedVideoFrameId);
        }
        const vncStripeYStart = dataView.getUint16(4, false);
        const stripeWidth = dataView.getUint16(6, false);
        const stripeHeight = dataView.getUint16(8, false);
        const referenceFrameId = dataView.getUint16(10, false);
        const h264Payload = arrayBuffer.slice(EXPECTED_HEADER_LENGTH);

        // A shared viewer asks for no size, so the stream geometry is learned
        // from the frame header itself; the canvas box the sinks mirror follows.
        if (isSharedMode && stripeWidth > 0 && stripeHeight > 0 &&
            (manual_width !== stripeWidth || manual_height !== stripeHeight)) {
            manual_width = stripeWidth;
            manual_height = stripeHeight;
            console.log(`Shared mode: stream is ${manual_width}x${manual_height} (physical).`);
            applyManualCanvasStyle(manual_width, manual_height, true);
        }
        // Terminal, not the fallback ladder: reloading cannot conjure a
        // decoder, and a shared viewer has no JPEG pipeline to drop to.
        if (isSharedMode && typeof VideoDecoder === 'undefined') {
            if (!sharedDecoderUnavailableNoticed) {
                sharedDecoderUnavailableNoticed = true;
                console.error('Shared viewing needs WebCodecs VideoDecoder, which this browser lacks.');
                if (statusDisplayElement) {
                    statusDisplayElement.textContent = 'This browser cannot decode the shared stream (no WebCodecs).';
                    statusDisplayElement.classList.remove('hidden');
                }
            }
            return;
        }

        const isKeyFrame = wireFrameIsKey(video_frame_type_byte);
        // A step of the refusal ladder lands with the new stream's first frame;
        // the refused stream still in flight until then is dropped.
        if (codecRefusalPending) {
            if (wireCodecName(video_frame_type_byte) !== codecOfEncoder(codecRefusalPending)) return;
            codecRefusalPending = null;
        }

        const picture = wireCodecName(video_frame_type_byte) === 'h264'
            ? pagePictures?.next(new Uint8Array(h264Payload)) : undefined;

        if (decodeInWorker && isVideoEncoder(currentEncoderMode) && (isSharedMode || isVideoPipelineActive)) {
            if (h264Payload.byteLength === 0) return;
            if (isKeyFrame) {
                const keyCodec = wireCodecString(video_frame_type_byte, h264Payload, stripeWidth, stripeHeight);
                if (keyCodec !== workerKeyframeCodec) {
                    workerKeyframeCodec = keyCodec;
                }
            }
            const workerCodec = workerKeyframeCodec || wireCodecString(video_frame_type_byte, null, stripeWidth, stripeHeight);
            if (feedWorkerDecoder(isKeyFrame, h264Payload, stripeWidth, stripeHeight, workerCodec, vncFrameID, referenceFrameId, arrival, picture)) {
                observeDecodedStreamSize(workerDecoderW, workerDecoderH);
                return;
            }
        }

        // The page decodes a full frame through its decoder at row 0, for a
        // shared viewer exactly as for the primary.
        const canProcessVncStripe =
            isVideoEncoder(currentEncoderMode) &&
            (isSharedMode || isVideoPipelineActive);

        if (canProcessVncStripe) {
            if (h264Payload.byteLength === 0) return;

            let decoderInfo = vncStripeDecoders[vncStripeYStart];
            const chunkType = isKeyFrame ? 'key' : 'delta';
            const needKeyframe = !decoderInfo || !decoderInfo.hasReceivedKeyframe;
            if (chunkType === 'delta' && needKeyframe) {
                requestKeyframe();
                return;
            }
            // A reframed row is rebuilt on a key frame whose parameter sets changed too.
            const reframed = decoderInfo && decoderInfo.framed && isKeyFrame
                && !sameBytes(avcDescription(new Uint8Array(h264Payload)), decoderInfo.description!);
            if (!decoderInfo || decoderInfo.decoder.state === 'closed' || reframed ||
                (decoderInfo.decoder.state === 'configured' && (decoderInfo.width !== stripeWidth || decoderInfo.height !== stripeHeight))) {

                if(decoderInfo && decoderInfo.decoder.state !== 'closed') {
                    try { decoderInfo.decoder.close(); } catch(e) { console.warn("Error closing old VNC stripe decoder:", e); }
                }

                const newStripeDecoder = new VideoDecoder({
                    output: handleDecodedVncStripeFrame.bind(null, vncStripeYStart),
                    error: (e: DOMException): void => handleStripeDecodeError(e, vncStripeYStart)
                });
                if (vncStripeYStart === 0) pageGate.configured();
                if (vncStripeYStart === 0 && !decodeInWorker) {
                    observeDecodedStreamSize(stripeWidth, stripeHeight);
                }
                const dynamicCodec = wireCodecString(video_frame_type_byte, h264Payload, stripeWidth, stripeHeight);
                const framed = h264Framing() === 'avcc' && dynamicCodec.startsWith('avc1');
                const description = framed ? avcDescription(new Uint8Array(h264Payload)) : null;
                const decoderConfig = decoderConfigFor({
                    codec: dynamicCodec,
                    codedWidth: stripeWidth,
                    codedHeight: stripeHeight,
                    optimizeForLatency: true,
                    colorSpace: decoderColorSpace(dynamicCodec, sessionFullRange),
                    ...(description ? { description } : {})
                });
                pageDecode.config = decoderConfig;
                probePageHardware(decoderConfig);
                vncStripeDecoders[vncStripeYStart] = {
                    decoder: newStripeDecoder,
                    config: null,
                    pendingChunks: [],
                    width: stripeWidth,
                    height: stripeHeight,
                    framed: framed,
                    description: description,
                    hasReceivedKeyframe: false
                };
                const built = decoderInfo = vncStripeDecoders[vncStripeYStart];

                if (!firstConfigAskedAt) firstConfigAskedAt = performance.now();
                supportedDecoderConfig(decoderConfig)
                    .then((config: VideoDecoderConfig | null): void | Promise<never> => {
                        if (config) {
                            built.config = config;
                            return newStripeDecoder.configure(config);
                        } else {
                            // The catch below closes the decoder while the map entry still points at it.
                            answerRefusedCodec(dynamicCodec, wireCodecName(video_frame_type_byte));
                            const refusal: Error & { quiet?: boolean } = new Error(`config not supported: ${dynamicCodec}`);
                            refusal.quiet = true;
                            return Promise.reject(refusal);
                        }
                    })
                    .then((): void => {
                        processPendingChunksForStripe(vncStripeYStart);
                    })
                    .catch((e: Error & { quiet?: boolean }): void => {
                        if (!e.quiet) console.error(`Error configuring VNC stripe decoder Y=${vncStripeYStart}:`, e);
                        if (vncStripeDecoders[vncStripeYStart] && vncStripeDecoders[vncStripeYStart].decoder === newStripeDecoder) {
                            try { if (newStripeDecoder.state !== 'closed') newStripeDecoder.close(); } catch (_) {}
                            delete vncStripeDecoders[vncStripeYStart];
                        }
                    });
            }

            if (decoderInfo) {
                if (chunkType === 'delta' && !decoderInfo.hasReceivedKeyframe) {
                    requestKeyframe();
                    return;
                }
                if (chunkType === 'key') decoderInfo.hasReceivedKeyframe = true;
                // A frame naming its reference is let go and named, so the encoder
                // predicts past it; a key frame is asked for only where that cannot help,
                // and one that finds the decoder behind takes the place of its backlog.
                const queued = decoderInfo.decoder.decodeQueueSize;
                const decision = pageGate.decide(chunkType === 'key', vncFrameID, referenceFrameId, queued, picture);
                pagePace.decided(queued, decision === 'lost' || decision === 'overload' || decision === 'flush');
                if (decision === 'lost') {
                    sendLostFrame(vncFrameID);
                    return;
                }
                if (decision === 'no_key' || decision === 'overload') {
                    decoderInfo.hasReceivedKeyframe = false;
                    requestKeyframe();
                    return;
                }
                if (decision === 'flush' && decoderInfo.config) {
                    try {
                        decoderInfo.decoder.reset();
                        decoderInfo.decoder.configure(decoderInfo.config);
                    } catch (e) {
                        initiateFallback(asError(e), `stripe_flush_Y=${vncStripeYStart}`);
                        return;
                    }
                }
                const chunkTimestamp = chunkStamp();
                const chunkData = {
                    type: chunkType as EncodedVideoChunkType,
                    timestamp: chunkTimestamp,
                    data: decoderInfo.framed ? annexbToAvcc(new Uint8Array(h264Payload)) : h264Payload
                };
                if (decoderInfo.decoder.state === "configured") {
                    const chunk = new EncodedVideoChunk(chunkData);
                    if (streamStats.open) {
                        pageDecode.starts.set(chunkTimestamp, performance.now());
                        pageDecode.arrivals.set(Math.trunc(chunkTimestamp), arrival);
                    }
                    try {
                        decoderInfo.decoder.decode(chunk);
                    } catch (e) {
                        initiateFallback(asError(e), `stripe_decode_Y=${vncStripeYStart}`);
                    }
                } else if (decoderInfo.decoder.state === "unconfigured" || (decoderInfo.decoder.state as string) === "configuring") {
                    // A mismatched geometry is a straggler from the previous encoder
                    // mode; queued, it would fail later and trip the fallback reload.
                    if (decoderInfo.width && (decoderInfo.width !== stripeWidth || decoderInfo.height !== stripeHeight)) {
                        console.warn(`Dropping stale stripe chunk for Y=${vncStripeYStart}: ${stripeWidth}x${stripeHeight} vs decoder ${decoderInfo.width}x${decoderInfo.height}.`);
                        return;
                    }
                    decoderInfo.pendingChunks.push(chunkData);
                } else {
                     console.warn(`VNC stripe decoder for Y=${vncStripeYStart} in unexpected state: ${decoderInfo.decoder.state}. Dropping chunk.`);
                }
            }
        }

      } else {
        console.warn('Unknown binary data payload type received:', dataTypeByte);
      }
    } else if (typeof event.data === 'string') {
      if (event.data.startsWith('CC_RATE ')) {
        // The rate congestion control has held this display at, for a restarted server to start at.
        rememberCcStart(displayId, Number.parseFloat(event.data.substring(8)));
        return;
      }
      if (event.data.startsWith('CONNECTION ')) {
        streamStats.setConnection(event.data.substring(11) === 'poor');
        return;
      }
      if (event.data.startsWith('DISPLAY_SWITCHED ')) {
        announceDisplay(event.data.substring('DISPLAY_SWITCHED '.length).trim());
        return;
      }
      if (event.data === 'PAGE_VISIBILITY') {
        pageVisibilityWanted = true;
        reportPageVisibility();
        return;
      }
      if (event.data.startsWith('DISPLAY_OWNER ')) {
        // The owner beside which this page controlled the display is gone or
        // hid its tab: its settings and its window size lay the display out
        // now. A page that owned the display before sends no first SETTINGS
        // again, which alone carries the window size, so the size goes too.
        console.log('[websockets] This page owns the display now.');
        // A codec refused beside the owner was the owner's pick, and a refusal
        // here said nothing of what the server holds: this page may ask now.
        if (codecRefusalUnanswerable) {
          encoderLocked = false;
          endCodecRefusal();
          answerRefusedCodec(currentEncoderMode, codecOfEncoder(currentEncoderMode));
        }
        sendFullSettingsUpdateToServer('display owner');
        if (typeof handleResizeUI_globalRef === 'function') handleResizeUI_globalRef();
        return;
      }
      if (event.data.startsWith('KILL ')) {
        const reason = event.data.substring(5);
        console.error(`Received KILL message from server: ${reason}`);
        // A display the tab went to and the host has no more: its next load opens the primary.
        // One another page connected to is there to take back.
        if (sameWindowSecondary && !/ connected\b/.test(reason)) rememberSelectedDisplay('primary');
        endForGood();
        if (websocket) {
            websocket.onclose = (): void => {};
            websocket.close();
            pagePings.closed();
        }
        if (statusDisplayElement) {
            statusDisplayElement.textContent = `Connection Terminated: ${reason}`;
            statusDisplayElement.classList.remove('hidden');
        }
        return;
      }
      if (event.data.startsWith('AUTH_SUCCESS,')) {
        let permissions: RoleVerdict;
        try {
          const payloadStr = event.data.substring(13);
          const parsed: unknown = JSON.parse(payloadStr);
          if (!isRoleVerdict(parsed)) throw new Error(`not a role verdict: ${payloadStr}`);
          permissions = parsed;
        } catch (e) {
          console.error("Failed to parse AUTH_SUCCESS message:", e);
          return;
        }
        if (permissions.limited) {
          if (initializationComplete && !isSharedMode) {
            // It controlled the session before a drop, and somebody has its place now.
            console.log('Every place to control the session is taken by now. Coming back to watch.');
            reconnectByReload = true;
            websocket!.close();
            return;
          }
          watchesOnly = true;
        }
        clientRole = permissions.role;
        clientSlot = permissions.slot;
        console.log(`Authentication successful. Received Role: ${clientRole}, Slot: ${clientSlot}`);
        publishViewerGrants({ pad: slotList(clientSlot) !== null });
        window.postMessage({ type: 'clientRoleUpdate', role: clientRole, limited: permissions.limited === true }, window.location.origin);

        if (window.webrtcInput && typeof window.webrtcInput.updateControllerSlot === 'function') {
            window.webrtcInput.updateControllerSlot(clientSlot);
        }

        if (clientRole === 'viewer') {
            console.log("The server made this client a 'viewer'. Applying shared mode compatibility settings.");
            isSharedMode = true;
            clearPinnedStreamFit(canvas?.parentElement);
            if (window.webrtcInput) {
                window.webrtcInput.setSharedMode(true);
            }
            detectedSharedModeType = 'shared';
            playerInputTargetIndex = slotPlayerIndex(clientSlot);
            if (!manual_width || manual_width <= 0 || !manual_height || manual_height <= 0) {
                manual_width = 1280; manual_height = 720;
            }
            applyManualCanvasStyle(manual_width, manual_height, true);
            window.addEventListener('resize', (): void => {
                if (isSharedMode && manual_width && manual_height && manual_width > 0 && manual_height > 0) {
                    applyManualCanvasStyle(manual_width, manual_height, true);
                }
            });
            updateUIForSharedMode();

            if (initializationComplete) {
                console.log("Post-init sync: Forcing shared mode state because 'MODE websockets' was handled before auth.");
                sharedClientState = 'ready';

                if (websocket && websocket.readyState === WebSocket.OPEN) {
                     websocket.send('STOP_VIDEO');
                     setTimeout((): void => {
                        if (websocket && websocket.readyState === WebSocket.OPEN) {
                            if (document.hidden) {
                                // Hidden on connect: stays paused until the next tab-show.
                                sharedVideoPaused = true;
                                console.log("Shared mode: hidden on init, leaving video paused.");
                            } else {
                                startSharedVideo(websocket);
                            }
                        }
                    }, 250);
                }
            }
        }
      }
      if (event.data.startsWith('MK_ACCESS,')) {
        const accessLevel = Number.parseInt(event.data.split(',')[1]);
        const hasAccess = (accessLevel === 1);
        console.log(`Received MK_ACCESS update: ${hasAccess}`);
        publishViewerGrants({ input: hasAccess });
        inputTaken = hasAccess;
        if (machineTrouble) updateStatusDisplay();
        if (hasAccess) midi.permitted();

        if (window.webrtcInput) {
            if (hasAccess) {
                if (!window.webrtcInput.isInputAttached()) {
                    console.log("MK Access Granted: Attaching input context.");
                    window.webrtcInput.attach_context();
                }
            } else {
                console.log("MK Access Revoked: Detaching input context.");
                window.webrtcInput.detach_context();
            }
        }
      }
      if (event.data.startsWith('ROLE_UPDATE,')) {
        let newPermissions: RoleVerdict;
        try {
          const payloadStr = event.data.substring(12);
          const parsed: unknown = JSON.parse(payloadStr);
          if (!isRoleVerdict(parsed)) throw new Error(`not a role verdict: ${payloadStr}`);
          newPermissions = parsed;
        } catch (e) {
          console.error("Failed to parse ROLE_UPDATE message:", e);
          return;
        }
        console.log(`Received role update. New role: ${newPermissions.role}, New slot: ${newPermissions.slot}`);
        const oldSlot = clientSlot;
        clientRole = newPermissions.role;
        clientSlot = newPermissions.slot;
        publishViewerGrants({ pad: slotList(clientSlot) !== null });

        if (window.webrtcInput && typeof window.webrtcInput.updateControllerSlot === 'function') {
            window.webrtcInput.updateControllerSlot(clientSlot);
        }

        if (oldSlot !== null && clientSlot === null) {
            if (window.webrtcInput && window.webrtcInput.gamepadManager) {
                console.log("Controller slot revoked, disabling gamepad polling.");
                window.webrtcInput.gamepadManager.disable();
            }
        } else if (oldSlot === null && clientSlot !== null) {
            if (window.webrtcInput && window.webrtcInput.gamepadManager && isGamepadEnabled) {
                console.log("Controller slot granted and global gamepad toggle is ON. Enabling gamepad polling.");
                window.webrtcInput.gamepadManager.enable();
            } else if (window.webrtcInput && window.webrtcInput.gamepadManager) {
                console.log("Controller slot granted, but global gamepad toggle is OFF. Polling remains disabled.");
            }
        }
      }
      if (event.data === 'MODE websockets') {
        const inputKept = inputInitialized;
        modeSinceOpen = true;
        flushHeldInput();
        clientMode = 'websockets';
        console.log('[websockets] Switched to websockets mode.');
        status = 'initializing';
        loadingText = `Initializing ${webTransportOn ? 'WebTransport' : 'WebSocket'} mode...`;
        updateStatusDisplay();

        if (!isTokenAuthMode) {
            const hash = urlFragmentKeyword();
            if (watchesOnly || hash === '#shared' || /^#display(?:[1-9]\d+|[2-9])-shared$/.test(hash) || viewOnlyQuery) {
                clientRole = 'viewer'; clientSlot = null;
            } else if (hash.startsWith('#player')) {
                clientRole = 'viewer'; clientSlot = Number.parseInt(hash.substring(7), 10) || null;
                // #playerN addresses slot N, the same 0-based input target an assigned slot yields.
                if (clientSlot !== null) playerInputTargetIndex = clientSlot - 1;
            } else {
                clientRole = 'controller';
                clientSlot = 1;
                playerInputTargetIndex = 0;
            }
            console.log(`Legacy mode detected. Role from hash: ${clientRole}, Slot: ${clientSlot}`);
            publishViewerGrants({ pad: clientRole === 'viewer' && slotList(clientSlot) !== null, input: false });
            initializeInput();
        }

        // The last socket's stream may still run, up to the reset of this one's.
        if (!leaving) {
            clearAllVncStripeDecoders();
            cleanupJpegStripeQueue();
        }

        if (!isSharedMode) {
            stopMicrophoneCapture();
            stopWebcamCapture();
            if (!isTokenAuthMode) {
                initializeInput();
            }
            // No main decoder here: only shared mode feeds it, and an idle one
            // would pin a scarce hardware decode session.
        }

        void initializeAudio().then((kept: true | undefined): void => {
          if (!kept) void initializeDecoderAudio();
        });

        if (isTokenAuthMode) {
            initializeInput();
        }

        if (window.webrtcInput && typeof window.webrtcInput.setTrackpadMode === 'function') {
          window.webrtcInput.setTrackpadMode(trackpadMode);
          // The page keeps its Input across a reconnect, and the echo it asked
          // for ended with the old socket.
          window.webrtcInput.resumePointerEcho();
          // So does the cursor a held pointer lock had composited.
          window.webrtcInput.resumePointerLock();
          // And the pads its server had associated, let go of with what they held.
          if (inputKept) window.webrtcInput.resyncGamepads();
        }

        if (playButtonElement) playButtonElement.classList.add('hidden');
        if (statusDisplayElement && !reconnectingInPlace) statusDisplayElement.classList.remove('hidden');
        // A hidden tab may hold none, and takes it as it shows.
        if (wakeLockDropped && !document.hidden) void requestWakeLock();
        wakeLockDropped = false;

        schedulePaintVideoFrame();

        if (isSharedMode) {
            sharedClientState = 'ready';
            console.log("Shared mode: Received 'MODE websockets'. Requesting initial stream with STOP/START_VIDEO. State: ready.");
            armSharedStallWatchdog();
            if (websocket && websocket.readyState === WebSocket.OPEN) {
                 websocket.send('STOP_VIDEO');
                 setTimeout((): void => {
                    if (websocket && websocket.readyState === WebSocket.OPEN) {
                        if (document.hidden) {
                            // Hidden on connect: stays paused until the next tab-show.
                            sharedVideoPaused = true;
                            console.log("Shared mode: hidden on init, leaving video paused.");
                        } else {
                            startSharedVideo(websocket);
                        }
                    }
                }, 250);
            }
        } else {
            if (websocket && websocket.readyState === WebSocket.OPEN) {
              // The server sends server_settings only after MODE, so the
              // payload has not been seen yet when this runs. Hold the
              // initial request until it arrives, otherwise a policy of
              // audio off would start audio here only to stop it again.
              if (isAudioPipelineActive) {
                if (serverSettingsReceived) websocket.send('START_AUDIO');
                else pendingInitialAudioStart = true;
              }
            }
        }
        loadingText = 'Waiting for stream...';
        updateStatusDisplay();
        initializationComplete = true;
        streamStats.subscribe();
        if (firstFrameRecoveryTimer !== null) clearInterval(firstFrameRecoveryTimer);
        let firstFrameNudges = 0;
        firstFrameRecoveryTimer = setInterval((): void => {
          if (streamStarted || !isVideoPipelineActive || codecRefusalUnanswerable || !websocket || websocket.readyState !== WebSocket.OPEN || firstFrameNudges >= 5) {
            clearInterval(firstFrameRecoveryTimer);
            firstFrameRecoveryTimer = null;
            return;
          }
          firstFrameNudges++;
          console.log(`No frame since connect; requesting keyframe (attempt ${firstFrameNudges}).`);
          requestKeyframe();
        }, 3000);
      }
      else if (clientMode === 'websockets') {
        if (event.data.startsWith('{')) {
          let parsed: unknown;
          try {
            parsed = JSON.parse(event.data);
          } catch (e) {
            console.error('Error parsing JSON:', e);
            return;
          }
          if (!isServerMessage(parsed)) {
            const type = fields(parsed).type;
            if (typeof type === 'string' && SERVER_MESSAGE_TYPES.includes(type)) console.warn('Unreadable server message:', event.data.slice(0, 200));
            return;
          }
          const obj = parsed;
          if (obj.type === 'stream_info') {
            streamStats.setInfo(obj.info);
            noteSessionRange(obj.info);
          }
          else if (obj.type === 'stream_stats') streamStats.serverSample(obj.stats);
          else if (obj.type === 'display_settings') {
              followDisplaySettings(obj.settings || {});
          }
          else if (obj.type === 'server_settings') {
              lastServerSettings = obj.settings;
              if (!isSharedMode && displayId !== 'primary' && obj.settings.second_screen && obj.settings.second_screen.value === false) {
                  console.error("The server reports no second display is available. This client will not function.");
                  if (sameWindowSecondary) rememberSelectedDisplay('primary');
                  if (statusDisplayElement) {
                      statusDisplayElement.textContent = 'Error: A second display is not available on this server.';
                      statusDisplayElement.classList.remove('hidden');
                  }
                  if (websocket) {
                      websocket.onclose = (): void => {};
                      websocket.close();
                      pagePings.closed();
                  }
                  endForGood();
                  return;
              }
              followMachineTrouble(machineTroubleOf(obj.settings));
              const changes = sanitizeAndStoreSettings(obj.settings);
              refitAudio();
              if (audioWorkletProcessorPort) audioWorkletProcessorPort.postMessage({ reserveMs: audioReserveMs() });
              if (typeof window['encoder'] === 'string' && window['encoder'] !== currentEncoderMode) {
                  const newEnc = window['encoder'];
                  console.log(`Server settings switch encoder ${currentEncoderMode} -> ${newEnc}.`);
                  currentEncoderMode = newEnc;
                  clearObservedDecodeFacts();
                  updateVideoDivert();
                  clearAllVncStripeDecoders();
                  cleanupJpegStripeQueue();
              }
              if (Number.isFinite(Number.parseFloat(String(window['framerate'])))) {
                  framerate = Number.parseFloat(String(window['framerate']));
              }
              const fr = obj.settings.framerate;
              framerateSpan = fr && fr.min !== undefined ? { min: fr.min, max: fr.max! } : null;
              followDisplayFramerate('server framerate span');
              if (typeof window['video_fullcolor'] === 'boolean') {
                  video_fullcolor = window['video_fullcolor'];
              }
              const fcEntry = obj.settings && obj.settings.video_fullcolor;
              fullColorLocked = !!(fcEntry && fcEntry.locked);
              if (video_fullcolor) void declineUndecodableFullColor('full color the server announced is not decoded here');
              if (typeof window['video_10bit'] === 'boolean') {
                  video_10bit = window['video_10bit'];
              }
              const tbEntry = obj.settings && obj.settings.video_10bit;
              tenBitLocked = !!(tbEntry && tbEntry.locked);
              if (typeof window['video_streaming_mode'] === 'boolean') {
                  video_streaming_mode = window['video_streaming_mode'];
              }
              // The server-advertised value, not window.command_enabled, which
              // for an unlocked bool keeps the client's persisted value.
              const ce = obj.settings && obj.settings.command_enabled;
              serverCommandEnabled = (ce && typeof ce.value === 'boolean') ? ce.value : true;
              const so = obj.settings && obj.settings.server_os;
              window.webrtcInput?.setServerWindows(so?.value === 'windows');
              window.webrtcInput?.setKeypadKeys(obj.settings?.keypad_keys?.value === true);
              // What the webcam is started with, ahead of the start policy, which may start it.
              const wce = obj.settings && obj.settings.webcam_encoder;
              const wceValue = wce ? stringOr(wce.value) : undefined;
              if (wce && wceValue !== undefined && WEBCAM_ENCODER_PREFERENCES.includes(wceValue)) {
                const stored = getStringParam('webcam_encoder', wceValue);
                webcamEncoderPreference = wce.locked || !WEBCAM_ENCODER_PREFERENCES.includes(stored) ? wceValue : stored;
              }
              const wmb = obj.settings && obj.settings.webcam_max_bitrate;
              const wmbKbps = wmb ? numberOr(wmb.value) : undefined;
              if (wmbKbps !== undefined && wmbKbps > 0) webcamMaxBitrate = wmbKbps * 1000;
              webcamSize = webcamSizeOf(obj.settings);
              // The start policy reads the server values (same reasoning as
              // command_enabled) and runs before the held initial audio
              // request is resolved, so nothing is started only to be stopped.
              const isInitialServerSettings = !serverSettingsReceived;
              if (!serverSettingsReceived) {
                serverSettingsReceived = true;
                applyStartPolicy(obj.settings);
                resumeCarriedPipelines(obj.settings);
                // A socket that opened while the tab is hidden pauses as a hide would have,
                // after the start policy has said whether video runs at all.
                if (document.hidden && !isSharedMode) {
                  console.log('Tab is hidden on connect, pausing video until it is shown.');
                  pauseVideoForHiddenTab();
                }
              }
              if (pendingInitialAudioStart) {
                  pendingInitialAudioStart = false;
                  if (isAudioPipelineActive && websocket && websocket.readyState === WebSocket.OPEN) {
                      websocket.send('START_AUDIO');
                  }
              }
              // Deployment policy the resize paths read; absent keeps resizing enabled.
              const er = obj.settings && obj.settings.enable_resize;
              if (er && typeof er.value === 'boolean') window.enable_resize = er.value;
              if (window.enable_resize !== false || obj.settings.manual_resolution?.value === true) {
                clearPinnedStreamFit(canvas?.parentElement);
              }
              const floor = numberOr(obj.settings.resize_min_short_side?.value) ?? 0;
              const floorMoved = floor !== resizeMinShortSide;
              resizeMinShortSide = floor;
              setIntParam('resize_min_short_side', floor);
              clipboard_in_enabled = clipboardDirectionOpen(obj.settings, 'in', getStringParam('clipboard_in_enabled', null));
              clipboard_out_enabled = clipboardDirectionOpen(obj.settings, 'out', getStringParam('clipboard_out_enabled', null));
              keepClipboardCrlf(obj.settings);
              const ebc = obj.settings && obj.settings.enable_binary_clipboard;
              if (ebc && typeof ebc.value === 'boolean') {
                enable_binary_clipboard = ebc.locked ? ebc.value : getBoolParam('enable_binary_clipboard', ebc.value);
              }
              const cssScaling = resolvedCssScaling(obj.settings);
              if (cssScaling !== useCssScaling) {
                  window.postMessage({ type: 'setUseCssScaling', value: cssScaling },
                                     window.location.origin);
              }
              inputToggles.resolve(obj.settings);
              mediaKeys.resolve(obj.settings);
              mediaPlayer.resolve(obj.settings);
              midi.resolve(obj.settings);
              // After the gates above, so the one-time initial push honors them.
              void maybeSendInitialClipboard();
              titleFromSettings(obj.settings);
              // Ahead of its settings, which the dashboards lay the user's picks for the display over.
              announceDisplay(obj.displayId);
              window.postMessage({ type: 'serverSettings', payload: obj.settings }, window.location.origin);
              followTransport(obj.settings.mode?.value);
              if (Object.keys(changes).length > 0) {
                  console.log('Client settings were sanitized by server rules. Sending updates back to server:', changes);
                  handleSettingsMessage(changes, true);
              }
              if (obj.settings.encoder_backends) {
                const backends = obj.settings.encoder_backends.value;
                encoderBackends = isEncoderBackends(backends) ? backends : null;
              }
              // After the backend table, which says whether the stream runs at 10 bits at all.
              if (video_10bit) void declineUndecodableTenBit('10-bit the server announced is not decoded here');
              returnTenBitWorker();
              if (typeof window['encoder'] === 'string') settleServerEncoder(window['encoder'], obj.settings.encoder);
              const serverForcesManual = obj.settings && obj.settings.manual_resolution && obj.settings.manual_resolution.value === true;

              if (serverForcesManual || window.manual_resolution) {
                  console.log(`Manual resolution mode active (Server forced: ${serverForcesManual}, Client pref: ${window.manual_resolution}). Switching to manual resize handlers.`);
                  if (serverForcesManual) {
                      const serverWidth = obj.settings.manual_width ? Number.parseInt(String(obj.settings.manual_width.value), 10) : 0;
                      const serverHeight = obj.settings.manual_height ? Number.parseInt(String(obj.settings.manual_height.value), 10) : 0;
                      if (serverWidth > 0 && serverHeight > 0) {
                          console.log(`Applying server-enforced manual resolution: ${serverWidth}x${serverHeight}`);
                          window.manual_resolution = true;
                          manual_width = serverWidth;
                          manual_height = serverHeight;
                          expectStreamSize(alignResolution(serverWidth), alignResolution(serverHeight), false);
                          applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
                          // The framebuffer a deployment names arrives after the
                          // connect, so the DPI default follows it here; the
                          // re-send this triggers finds the value already moved.
                          if (followDerivedDpi('server resolution')) {
                              sendFullSettingsUpdateToServer('server resolution');
                          }
                      } else {
                          console.warn("Server dictated manual mode but did not provide valid dimensions.");
                      }
                  } else {
                      if (manual_width && manual_height) {
                          applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
                      }
                  }
                  disableAutoResize();
              } else {
                  console.log("Server settings payload confirms auto mode. Switching to auto resize handlers.");
                  enableAutoResize();
                  restylePinnedPrimaryOnInitialServerSettings(isInitialServerSettings);
                  // The connect's request went out before the floor was known.
                  if (floorMoved) handleResizeUI_globalRef?.();
              }
              syncDecodePaceForStream(currentDecodePaceStream());
          }
          else if (obj.type === 'server_apps') {
            if (obj.apps && Array.isArray(obj.apps)) {
              window.postMessage({
                type: 'systemApps',
                apps: obj.apps
              }, window.location.origin);
            }
          } else if (obj.type === 'print_document') {
            // A second display page is the same browser as the primary one.
            if (displayId === 'primary') void printJobs.announce(obj.name, obj.size_bytes);
          } else if (obj.type === 'file_dialog') {
            if (displayId === 'primary') fileDialogs.receive(obj);
          } else if (obj.type === 'clipboard_files') {
            if (displayId === 'primary' && clipboard_out_enabled) offerCopiedFiles(obj);
          } else if (obj.type === 'media_player') {
            if (displayId === 'primary') mediaPlayer.receive(obj);
          } else if (obj.type === 'agents') {
            if (displayId === 'primary') agents.receive(obj);
          } else if (obj.type === 'pipeline_status') {
            let statusChanged = false;
            if (obj.video !== undefined && obj.video !== isVideoPipelineActive) {
              isVideoPipelineActive = obj.video;
              statusChanged = true;
              if (!isVideoPipelineActive && isVideoEncoder(currentEncoderMode) && !isSharedMode) {
                  clearAllVncStripeDecoders();
              }
            }
            if (obj.audio !== undefined && obj.audio !== isAudioPipelineActive) {
              isAudioPipelineActive = obj.audio;
              statusChanged = true;
              if (audioDecoderWorker) audioDecoderWorker.postMessage({
                type: 'updatePipelineStatus',
                data: {
                  isActive: isAudioPipelineActive
                }
              });
              if (websocket && websocket.setAudioActive) websocket.setAudioActive(isAudioPipelineActive);
            }
            if (statusChanged) window.postMessage({
              type: 'pipelineStatusUpdate',
              video: isVideoPipelineActive,
              audio: isAudioPipelineActive
            }, window.location.origin);
         } else if (obj.type === 'stream_resolution') {
           // Another display's resolution would rescale this page's canvas and
           // input mapping; a server without the field only ever sent the primary's.
           // A viewer is told of the display it is shown alone, which the server picks.
           const resolutionDisplayId = obj.displayId || 'primary';
           if (!isSharedMode && resolutionDisplayId !== displayId) {
             console.log(`Ignoring stream_resolution for display '${resolutionDisplayId}' (this page renders '${displayId}').`);
           } else if (isSharedMode) {
             if (sharedClientState === 'error' || sharedClientState === 'idle') {
               console.log(`Shared mode: Received stream_resolution while in state '${sharedClientState}'. Ignoring.`);
             } else {
               const physicalNewWidth = Number.parseInt(String(obj.width), 10);
               const physicalNewHeight = Number.parseInt(String(obj.height), 10);

               if (physicalNewWidth > 0 && physicalNewHeight > 0) {
                 // Shared-mode sizing works in physical stream pixels; the
                 // viewer's own DPR is unrelated to the controller's stream.
                 const alignedNewWidth = alignResolution(physicalNewWidth);
                 const alignedNewHeight = alignResolution(physicalNewHeight);
                 let dimensionsChanged = (manual_width !== alignedNewWidth || manual_height !== alignedNewHeight);

                 if (dimensionsChanged) {
                   console.log(`Shared mode: Received new stream resolution ${alignedNewWidth}x${alignedNewHeight} (physical).`);
                   manual_width = alignedNewWidth;
                   manual_height = alignedNewHeight;
                   applyManualCanvasStyle(manual_width, manual_height, true);
                 }

                 if (sharedClientState === 'ready' && dimensionsChanged) {
                   console.log(`Shared mode: Clearing decoders and canvas for new resolution.`);
                   clearAllVncStripeDecoders();
                   if (canvasContext && canvas!.width > 0 && canvas!.height > 0) {
                     canvasContext.setTransform(1, 0, 0, 1, 0, 0);
                     canvasContext.clearRect(0, 0, canvas!.width, canvas!.height);
                   }
                   pictureCleared(false);
                 }
               } else {
                 console.warn(`Shared mode: Received invalid stream_resolution dimensions: ${obj.width}x${obj.height}`);
               }
             }
           } else {
             document.querySelector('.video-container')?.classList.remove('display-switching');
             const appliedWidth = Number.parseInt(String(obj.width), 10);
             const appliedHeight = Number.parseInt(String(obj.height), 10);
             if (appliedWidth > 0 && appliedHeight > 0) {
               // The realized resolution can differ from the request (encoder
               // alignment, RandR cell snapping, a rejected mode-set); canvas,
               // decoder, and input mapping follow it.
               const dprUsed = window.manual_resolution ? 1 : streamDensity();
               const bufferWidth = alignResolution(appliedWidth);
               const bufferHeight = alignResolution(appliedHeight);
               expectStreamSize(bufferWidth, bufferHeight);
               const requested = !window.manual_resolution && lastRequestedStreamRes &&
                   bufferWidth === lastRequestedStreamRes[0] && bufferHeight === lastRequestedStreamRes[1];
               if (canvas && bufferWidth > 0 && bufferHeight > 0 &&
                   (canvas.width !== bufferWidth || canvas.height !== bufferHeight)) {
                 // Frames can come ahead of their size.
                 const started = Object.keys(vncStripeDecoders).length > 0;
                 clearAllVncStripeDecoders();
                 pictureCleared(started);
                 if (!window.manual_resolution && window.enable_resize === false && displayId === 'primary') {
                   setRealizedBuffer(bufferWidth, bufferHeight);
                   fitPinnedCanvas();
                 } else if (requested) {
                   // This page's own request, which the buffer has not caught up with.
                   resetCanvasStyle(lastRequestedStreamRes![2], lastRequestedStreamRes![3]);
                 } else {
                   console.log(`Server realized stream resolution ${appliedWidth}x${appliedHeight} (canvas buffer ${canvas.width}x${canvas.height}); reconciling.`);
                   if (window.manual_resolution) {
                     window.streamResolutionDiverged = true;
                     manual_width = bufferWidth;
                     manual_height = bufferHeight;
                     applyManualCanvasStyle(manual_width, manual_height, scaleLocallyManual);
                   } else {
                     const deviceDpr = window.devicePixelRatio || 1;
                     const container = canvas.parentElement;
                     const containerRect = container?.getBoundingClientRect();
                     const fallbackW = (bufferWidth + 0.5) / dprUsed;
                     const fallbackH = (bufferHeight + 0.5) / dprUsed;
                     const containerW = containerRect && containerRect.width > 0 ? containerRect.width : fallbackW;
                     const containerH = containerRect && containerRect.height > 0 ? containerRect.height : fallbackH;
                     const box = autoStreamBox({
                       streamWidth: bufferWidth,
                       streamHeight: bufferHeight,
                       containerWidth: containerW,
                       containerHeight: containerH,
                       targetWidth: fallbackW,
                       targetHeight: fallbackH,
                       dpr: deviceDpr,
                       allowExact: !isSharedMode && Math.abs(dprUsed - deviceDpr) <= 1e-6,
                     });
                     if (box.exact) {
                       setRealizedBuffer(bufferWidth, bufferHeight);
                       placeAutoCanvas(box, containerW, containerH, dprUsed);
                       updateCanvasImageRendering();
                       syncSinkToCanvasStyle();
                       if (window.webrtcInput && typeof window.webrtcInput.resize === 'function') {
                         window.webrtcInput.resize();
                       }
                     } else {
                       // CSS times the density no longer equals server pixels: input routes through the canvas box.
                       window.streamResolutionDiverged = true;
                       // +0.5 keeps the divide/multiply round trip on a fractional density
                       // from flooring one even step below the realized size.
                       applyManualCanvasStyle(fallbackW, fallbackH, true);
                     }
                   }
                 }
               }
             } else {
               console.warn(`Received invalid stream_resolution dimensions: ${obj.width}x${obj.height}`);
             }
           }
         } else {
            console.warn(`Unexpected JSON message type:`, (obj as { type?: unknown }).type, obj);
          }
        } else if (event.data.startsWith('cursor,')) {
          try {
            const cursorData: unknown = JSON.parse(event.data.substring(7));
            if (!isCursorData(cursorData)) throw new Error('not a cursor');
            if (window.webrtcInput && typeof window.webrtcInput.updateServerCursor === 'function') {
                void window.webrtcInput.updateServerCursor(cursorData);
            }
          } catch (e) {
            console.error('Error parsing cursor data:', e);
          }
        } else if (event.data.startsWith('clipboard_reply,')) {
            if (event.data.substring(16) === 'cr') armTaggedClipboardReply();
        } else if (event.data === 'clipboard_secret') {
            incomingClipboard.markSecret();
        } else if (event.data === 'clipboard_copied') {
            incomingClipboard.markCopied();
        } else if (event.data.startsWith('clipboard_start,')) {
            const parts = event.data.split(',');
            // Consumed at a payload's first frame, so message order decides which payload settles the connect-time fetch.
            incomingClipboard.begin(parts[1], Number.parseInt(parts[2], 10), consumeInitClipboardFetch());
        } else if (event.data.startsWith('clipboard_data,')) {
            // Handed to the worker as it arrives, so the page never holds the payload.
            incomingClipboard.push(event.data.substring(15));
        } else if (event.data === 'clipboard_finish') {
            incomingClipboard.finish();
        } else if (event.data.startsWith('clipboard_binary,')) {
            const parts = event.data.split(',');
            if (parts.length < 3) {
                console.error('Malformed binary clipboard message from server:', event.data);
                return;
            }
            incomingClipboard.single(parts[1], parts[2], consumeInitClipboardFetch());
        } else if (event.data.startsWith('clipboard,')) {
            incomingClipboard.single('text/plain', event.data.substring(10), consumeInitClipboardFetch());
        } else if (event.data.startsWith('system,')) {
          try {
            const systemMsg = fields(JSON.parse(event.data.substring(7)));
            if (systemMsg.action === 'reload') window.location.reload();
            else if (systemMsg.action === 'midi_unavailable') midi.unavailable();
            else if (systemMsg.action === 'machine_no_agent') sayNoAgent();
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('command_error,') && !isSharedMode) {
              // Surfaced in the warning channel, or the optimistic UI reads as success.
              window.postMessage({
                type: 'fileUpload',
                payload: {
                  status: 'warning',
                  fileName: 'command',
                  message: systemMsg.action.slice('command_error,'.length),
                  code: 'commandFailed',
                },
              }, window.location.origin);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('apps_') && !isSharedMode) {
              // The apps panel's jobs and installed set, told to every page.
              forwardAppsEvent(systemMsg.action);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('rumble,') && window.webrtcInput) {
              const [slot, strong, weak, ms] = systemMsg.action.split(',').slice(1).map(Number);
              window.webrtcInput.rumble(slot, strong, weak, ms);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('light,') && window.webrtcInput) {
              const [slot, ...color] = systemMsg.action.split(',').slice(1).map(Number);
              window.webrtcInput.gamepadLight(slot, color);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('pointer,') && window.webrtcInput) {
              window.webrtcInput.onPointerEcho(systemMsg.action);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('machine_pointer,') && window.webrtcInput) {
              window.webrtcInput.onMachinePointer(systemMsg.action);
            }
            else if (typeof systemMsg.action === 'string' &&
                systemMsg.action.startsWith('caret,') && window.webrtcInput) {
              window.webrtcInput.onCaret(systemMsg.action);
            }
          } catch (e) {
            console.error('Error parsing system data:', e);
          }
        } else if (event.data === 'VIDEO_STARTED' && !isSharedMode) {
          clearStartVideoWatchdog();
          isVideoPipelineActive = true;
          window.postMessage({ type: 'pipelineStatusUpdate', video: true }, window.location.origin);
        }
        else if (event.data === 'VIDEO_STOPPED' && !isSharedMode) {
          console.log("Client: Received VIDEO_STOPPED. Updating isVideoPipelineActive=false. Expecting PIPELINE_RESETTING from server for full state reset.");
          isVideoPipelineActive = false;
          window.postMessage({ type: 'pipelineStatusUpdate', video: false }, window.location.origin);
        }
        else if (event.data.startsWith('PIPELINE_RESETTING ')) {
            const parts = event.data.split(' ');
            const resetDisplayId = parts.length > 1 ? parts[1] : 'primary';
            console.log(`[websockets] Received PIPELINE_RESETTING for display '${resetDisplayId}'.`);
            if (isSharedMode || resetDisplayId === displayId) {
                endLeaving();
                performServerInitiatedVideoReset(`PIPELINE_RESETTING from server for display '${resetDisplayId}'`);

                if (isSharedMode) {
                    console.log(`Shared mode: Pipeline reset. Client remains in ready state.`);
                    sharedClientState = 'ready';
                } else {
                    console.log(`Display '${displayId}': Video reset complete.`);
                }
            } else {
                console.log(`Ignoring PIPELINE_RESETTING for '${resetDisplayId}' as this client is '${isSharedMode ? 'shared' : displayId}'.`);
            }
        }
        else if (event.data.startsWith('DISPLAY_CONFIG_UPDATE,')) {
            try {
                const jsonPayload = event.data.substring(event.data.indexOf(',') + 1);
                const payload: unknown = JSON.parse(jsonPayload);
                if (!isDisplayConfig(payload)) throw new Error('not a display configuration');

                latestDisplayLayouts = payload.layouts || null;
                window.postMessage({ type: 'displaysUpdate', displays: payload.displays ?? [] }, window.location.origin);
                serverWayland = !!payload.wayland;
                serverFingerScroll = !!payload.finger_scroll;
                if (window.webrtcInput && window.webrtcInput.setFingerScroll) {
                    window.webrtcInput.setFingerScroll(serverFingerScroll);
                }
                serverPen = !!payload.pen;
                if (window.webrtcInput) window.webrtcInput.setPen(serverPen);
                serverTouch = !!payload.touch;
                if (window.webrtcInput) window.webrtcInput.setTouch(serverTouch);
                serverGamepadMotion = !!payload.gamepad_motion;
                if (window.webrtcInput) window.webrtcInput.setGamepadMotion(gamepadMotionWanted());
                if (window.webrtcInput && window.webrtcInput.setDisplayLayouts) {
                    window.webrtcInput.setDisplayLayouts(latestDisplayLayouts, displayId);
                }
                followStreamDensity();
                if (displayId === 'primary') {
                    const secondaryConnected = payload.displays!.some((d) => d !== 'primary');
                    if (isSecondaryDisplayConnected !== secondaryConnected) {
                        console.log(`Secondary display connection status changed to: ${secondaryConnected}`);
                        isSecondaryDisplayConnected = secondaryConnected;
                        applyEffectiveCursorSetting();
                    }
                }
            } catch (e) {
                console.error('Error parsing DISPLAY_CONFIG_UPDATE:', e, 'Original data:', event.data);
            }
        }
        else if (event.data === 'AUDIO_STARTED' && !isSharedMode) {
          isAudioPipelineActive = true;
          window.postMessage({ type: 'pipelineStatusUpdate', audio: true }, window.location.origin);
          if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: true } });
          if (websocket && websocket.setAudioActive) websocket.setAudioActive(true);
        } else if (event.data === 'AUDIO_STOPPED' && !isSharedMode) {
          isAudioPipelineActive = false;
          window.postMessage({ type: 'pipelineStatusUpdate', audio: false }, window.location.origin);
          if (audioDecoderWorker) audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: false } });
          if (websocket && websocket.setAudioActive) websocket.setAudioActive(false);
        } else if (event.data === 'AUDIO_DISABLED' && !isSharedMode) {
          console.log("Server reports audio is disabled. Tearing down audio workers.");
          audioEnabled = false;
          isAudioPipelineActive = false;
          if (audioDecoderWorker) {
            audioDecoderWorker.postMessage({ type: 'updatePipelineStatus', data: { isActive: false } });
            if (websocket && websocket.setAudioActive) websocket.setAudioActive(false);
            audioDecoderWorker.postMessage({ type: 'close' });
            setTimeout((): void => {
              if (audioDecoderWorker) {
                audioDecoderWorker.terminate();
                audioDecoderWorker = null;
              }
            }, 50);
          }
          if (audioContext) {
            closeWorkletContext(audioContext, audioWorkletNode).catch((e: unknown): void => { console.error("Error closing AudioContext on AUDIO_DISABLED:", e); });
            audioContext = null;
            releaseOutputRoute();
            audioWorkletNode = null;
            audioWorkletProcessorPort = null;
          }
          window.postMessage({ type: 'pipelineStatusUpdate', audio: false }, window.location.origin);
        } else if (event.data === 'MICROPHONE_DISABLED' && !isSharedMode) {
          console.log("Server reports microphone is disabled. Stopping microphone capture.");
          microphoneEnabled = false;
          stopMicrophoneCapture();
          window.postMessage({ type: 'pipelineStatusUpdate', microphone: false }, window.location.origin);
        } else if (event.data === 'WEBCAM_DISABLED' && !isSharedMode) {
          console.log("Server reports webcam is disabled. Stopping webcam capture.");
          webcamEnabled = false;
          stopWebcamCapture();
          window.postMessage({ type: 'pipelineStatusUpdate', webcam: false }, window.location.origin);
        } else if (event.data === 'WEBCAM_KEYFRAME') {
          // The server's decoder lost its reference or just started.
          if (webcamCapture) webcamCapture.requestKeyframe();
        } else if (event.data.startsWith('CAPTURE_DEMAND ') && !isSharedMode) {
          // The user's own toggle outranks the session, as in applyStartPolicy.
          const [subject, wanted] = event.data.slice('CAPTURE_DEMAND '.length).split(' ');
          if (subject === 'webcam' && webcamEnabled && !pipelinesToggledByUser.has('webcam')) {
            if (wanted !== '1') stopWebcamCapture();
            else if (!webcamDemandRefused) startWebcamCapture(true);
          } else if (subject === 'microphone' && microphoneEnabled && !pipelinesToggledByUser.has('microphone')) {
            if (wanted !== '1') stopMicrophoneCapture();
            else if (!micDemandRefused) void startMicrophoneCapture(true);
          }
        }
      }
    }
  };

  /** The pieces (0x09) of the message being joined on this page's reader. */
  let pagePieces: Uint8Array[] = [];
  /**
   * Takes one `0x09` piece read on the page (the socket worker joins its own):
   * its first resets the message, and its last completes it.
   * @param piece The whole piece message, opcode and flags included.
   * @returns The joined message once its last piece came, else null.
   */
  const joinPiece = (piece: ArrayBuffer): ArrayBuffer | null => {
    const flags = new Uint8Array(piece, 1, 1)[0];
    if (flags & 0x04) pageStarvedAt = performance.now();
    if (flags & 0x08) pageNarrowedAt = performance.now();
    if (flags & 0x02) pagePieces = [];
    pagePieces.push(new Uint8Array(piece, 2));
    if (!(flags & 0x01)) return null;
    const whole = new Uint8Array(pagePieces.reduce((n, p) => n + p.byteLength, 0));
    let off = 0;
    for (const p of pagePieces) { whole.set(p, off); off += p.byteLength; }
    pagePieces = [];
    return whole.buffer;
  };

  /** Inflates 0x05 frames and routes everything through `__rawWsMessage` in order (see `__wsCtrlChain`). */
  const onSocketMessage = (event: SocketMessage): void => {
    const d = event.data;
    if (d instanceof ArrayBuffer) {
      if (d.byteLength >= 2 && new Uint8Array(d, 0, 1)[0] === 0x09) {
        const whole = joinPiece(d);
        if (whole) onSocketMessage({ data: whole, at: event.at });
        return;
      }
      if (d.byteLength >= 1 && new Uint8Array(d, 0, 1)[0] === 0x05) {
        __wsGzPending++;
        const gz = d.slice(1);
        __wsCtrlChain = __wsCtrlChain.then(async (): Promise<void> => {
          try { __rawWsMessage({ data: await __inflateGz(gz) }); }
          catch (e) { console.error('[websockets] gzip control inflate failed:', e); }
          finally { __wsGzPending--; }
        });
        return;
      }
      __rawWsMessage(event);
      return;
    }
    if (d === '_gz,1') {
      if (typeof CompressionStream !== 'undefined') wsGzTx = true;
      return;
    }
    // Only a socket read on the page brings one here: the worker keeps its own.
    if (d.startsWith('_sent,')) {
      pagePings.answered(Number(d.slice(6)));
      return;
    }
    if (__wsGzPending > 0) {
      __wsCtrlChain = __wsCtrlChain.then((): void => __rawWsMessage({ data: d }));
    } else {
      __rawWsMessage({ data: d });
    }
  };

  const onSocketError = (event: object): void => {
    console.error('[websockets] Error:', event);
    status = 'error';
    loadingText = `${webTransportOn ? 'WebTransport' : 'WebSocket'} connection error.`;
    updateStatusDisplay();
    if (metricsIntervalId) {
      clearInterval(metricsIntervalId);
      metricsIntervalId = null;
    }
    if (backpressureIntervalId) {
      clearInterval(backpressureIntervalId);
      backpressureIntervalId = null;
    }
    dropWakeLock();
    if (isSharedMode) {
        console.error("Shared mode: WebSocket error. Resetting shared state to 'error'.");
        sharedClientState = 'error';
    }
  };

  /**
   * Tears the session down and reconnects in place (`scheduleReconnect`),
   * except after an invalid token (4001) or when another live connection
   * superseded this one, where auto-reconnecting would evict the new holder
   * and the two pages would trade the session forever. A reconnect in place
   * (`reconnectingInPlace`) keeps the picture, playback, and the wake lock,
   * holds input, and tells nobody for RECONNECT_NOTICE_MS; the microphone and
   * webcam stop and start again on the next socket (`resumeCarriedPipelines`).
   * A drop with no close frame (1006: an ingress retiring its connections,
   * the network) of a socket that had held reopens at once.
   */
  const onSocketClose = (event: SocketClose): void => {
    console.log('[websockets] Connection closed', event);
    const wasOver = webTransportOn ? 'WebTransport' : 'WebSocket';
    dropBeside();
    endLeaving();
    if (webTransportOn) sessionLeft(event.code);
    pageVisibilityWanted = false;
    stillOverlay.reset();
    pagePings.closed();
    streamStats.disconnected();
    mediaPlayer.disconnected();
    agents.disconnected();
    midi.disconnected();
    // No renewal will come; a rumble playing stops now rather than at its lease.
    if (window.webrtcInput && typeof window.webrtcInput.stopRumble === 'function') window.webrtcInput.stopRumble();
    incomingClipboard.reset();
    // The auth probe reloads the page when the origin now answers 401.
    if (window.__selkiesAuthProbe) window.__selkiesAuthProbe();
    // The next socket's settings say it anew.
    machineTrouble = null;
    if (event.code === 4001) {
        console.error("Server rejected connection: Invalid token. Disabling reconnect.");
        endForGood();
        loadingText = 'Connection Failed: Invalid Token';
        updateStatusDisplay();
        return;
    } else if (event.code === 4002) {
        // A new role builds the page differently, so it comes back through a reload.
        console.log("Server closed connection due to permission change. Reconnecting...");
        reconnectByReload = true;
    }
    const superseded = /superseded/i.test(event.reason || '');
    if (superseded) {
        console.warn("Session superseded by a new connection. Auto-reconnect disabled.");
        endForGood();
    }
    status = 'disconnected';
    modeSinceOpen = false;
    loadingText = superseded
      ? 'Session opened elsewhere. Reload this page to take over.'
      : `${wasOver} disconnected. Attempting to reconnect...`;
    updateStatusDisplay();
    if (metricsIntervalId) {
      clearInterval(metricsIntervalId);
      metricsIntervalId = null;
    }
    if (backpressureIntervalId) {
      clearInterval(backpressureIntervalId);
      backpressureIntervalId = null;
    }
    const inPlace = !superseded && !reconnectByReload;
    // A drop of a socket that had opened starts one; an attempt failing inside it does not.
    // One may drop as soon as it opened, as it does where the server names another transport than
    // this page came back over (`followTransport`): with the settings not here yet, what the last
    // drop carried stands, and an uplink the user turned on may still be starting.
    if (inPlace && socketOpenedAt) {
      carryPipelines();
      reconnectingInPlace = true;
      inputHeldSince = performance.now();
    }
    cleanupJpegStripeQueue();
    clearAllVncStripeDecoders();
    deactivateStripeWorker();
    if (!isSharedMode) { stopMicrophoneCapture(); stopWebcamCapture(); }
    isVideoPipelineActive = false;
    isAudioPipelineActive = false;
    isMicrophoneActive = false;
    // What a drop that does not come back soon gives up.
    const teardown = (): void => {
      dropWakeLock();
      if (audioDecoderWorker) {
        audioDecoderWorker.postMessage({
          type: 'close'
        });
        audioDecoderWorker = null;
      }
      window.postMessage({
        type: 'pipelineStatusUpdate',
        video: false,
        audio: false
      }, window.location.origin);
    };
    if (reconnectingInPlace && inPlace) {
      // The gap is the sender's silence, not a late delivery to deepen the jitter target for.
      if (audioWorkletProcessorPort) audioWorkletProcessorPort.postMessage({ quiet: true });
      if (reconnectNoticeTimer === null) {
        reconnectNoticeTimer = setTimeout((): void => {
          reconnectNoticeTimer = null;
          if (streamStarted) return;
          endReconnectInPlace();
          if (modeSinceOpen) {
            // Landed: the pipelines stay, and the notice waits only on a frame that is due.
            if (isVideoPipelineActive && statusDisplayElement) statusDisplayElement.classList.remove('hidden');
            return;
          }
          teardown();
          if (statusDisplayElement) statusDisplayElement.classList.remove('hidden');
        }, RECONNECT_NOTICE_MS);
      }
    } else {
      endReconnectInPlace();
      teardown();
    }
    if (isSharedMode) {
        console.log("Shared mode: WebSocket closed. Resetting shared state to 'idle'.");
        sharedClientState = 'idle';
        clearSharedStallWatchdog();
    }
    // The next socket's ids start over, and its stream at a key frame.
    lastReceivedVideoFrameId = -1;
    lastPresentedVideoFrameId = null;
    lastAckSentId = -1;
    stripePendingFrameId = null;
    stripePendingDirty = false;
    wsGzTx = false;
    if (!superseded) {
      // Shown again until the next socket's first frame hides it, after the
      // notice timer where the reconnect is in place.
      streamStarted = false;
      if (statusDisplayElement && !reconnectingInPlace) statusDisplayElement.classList.remove('hidden');
      if (socketOpenedAt && performance.now() - socketOpenedAt >= RECONNECT_STABLE_MS) reconnectAttempts = 0;
      scheduleReconnect((event.code === 1006 || changingTransport) && reconnectAttempts === 0);
    }
    changingTransport = false;
    socketOpenedAt = 0;
  };

  /**
   * Binds the handlers above to the socket `openSessionSocket` made.
   * @returns
   */
  const bindSessionSocket = (): void => {
    gzipTextSends(websocket!);
    audioSocketNew = true;
    websocket!.onopen = (): void => { void onSocketOpen(); planTrial(); };
    websocket!.onmessage = onSocketMessage;
    websocket!.onerror = onSocketError;
    websocket!.onclose = onSocketClose;
    websocket!.onsilence = onSilence;
  };
  bindSessionSocket();
  reopenSessionSocket = (): void => {
    openSessionSocket();
    bindSessionSocket();
  };
}

let wsEverOpened = false;

/**
 * Brings the session socket back in place after a drop, keeping the page and
 * what it holds (fullscreen, the keyboard lock, the user activation audio
 * needs, the dashboard's state): the first attempt RECONNECT_FIRST_MS after
 * the drop, each later one twice as far out up to RECONNECT_MAX_MS. An
 * attempt asks the transport endpoint first (`serverAnswers`) and waits for
 * the next while nothing answers; the network coming back (`online`) starts
 * the ladder over. An `immediate` attempt opens the socket at once, unasked:
 * the first after a cut of a socket that had held, whose server is most
 * likely still there. The page reloads instead (`reloadPossiblyFlippingMode`)
 * only where no new socket can recover the session: the server now serves
 * WebRTC (a 409), it changed this client's role (4002), or it answers while
 * RECONNECT_UNOPENED_MAX sockets in a row never opened; a socket that opens
 * onto a new build reloads too (`entryPageChanged`). A transport switch in
 * progress owns the page, so an attempt stands down during it.
 * @param [immediate]
 * @returns
 */
function scheduleReconnect(immediate: boolean = false): void {
  if (reconnectTimer !== null || !reopenSessionSocket) return;
  const delay = Math.min(RECONNECT_FIRST_MS * 2 ** reconnectAttempts, RECONNECT_MAX_MS);
  reconnectAttempts++;
  if (immediate && !window.__selkiesModeSwitching && !reconnectByReload) {
    reopenInPlace(true);
    return;
  }
  const timer = setTimeout(async (): Promise<void> => {
    if (window.__selkiesModeSwitching) { reconnectTimer = null; return; }
    // The same path derivation as the data socket, so the probe hits its route.
    const probeURL = new URL(window.location.href);
    probeURL.pathname = getRoutePrefix() + '/api/websockets';
    const res = await serverAnswers(probeURL.href, sessionAuthHeaders());
    if (reconnectTimer !== timer) return;
    reconnectTimer = null;
    if (!res) { scheduleReconnect(); return; }
    if (res.status === 409 || reconnectByReload || reconnectUnopened >= RECONNECT_UNOPENED_MAX) {
      reloadPossiblyFlippingMode(res);
      return;
    }
    reopenInPlace();
  }, delay);
  reconnectTimer = timer;
}

/**
 * Opens the next session socket, one attempt of the reconnect ladder. Only a
 * socket an answering server failed to open counts toward
 * RECONNECT_UNOPENED_MAX, so an `unasked` one does not.
 * @param [unasked]
 * @returns
 */
function reopenInPlace(unasked: boolean = false): void {
  if (!unasked) reconnectUnopened++;
  console.log(`[websockets] Reconnecting in place (attempt ${reconnectAttempts}).`);
  reopenSessionSocket!();
  // A path that swallows the handshake holds the socket connecting for minutes.
  // A WebTransport session asked for first has its own limits ahead of the socket's.
  const sock = websocket;
  setTimeout((): void => {
    if (websocket === sock && sock!.readyState === WebSocket.CONNECTING) sock!.close();
  }, RECONNECT_OPEN_MS + (webTransportAsked ? WEBTRANSPORT_ATTEMPT_MS : 0));
}

window.addEventListener('online', (): void => {
  if (reconnectTimer === null) return;
  stopReconnecting();
  reconnectAttempts = 0;
  scheduleReconnect();
});

/**
 * Cancels the reconnect ladder, for a verdict that forbids reconnecting or a
 * page going away.
 * @returns
 */
function stopReconnecting(): void {
  if (reconnectTimer !== null) clearTimeout(reconnectTimer);
  reconnectTimer = null;
}

/**
 * Whether the server's entry page differs from the one this page loaded
 * (`entryPageTag`): a new build this page's scripts may not speak. The first
 * answer, taken when a socket first opens, is the baseline; a page that
 * cannot be read counts as unchanged.
 * @returns
 */
async function entryPageChanged(): Promise<boolean> {
  const tag = await entryPageTag(sessionAuthHeaders());
  if (tag === null) return false;
  if (entryPageValidators === null) {
    entryPageValidators = tag;
    return false;
  }
  return tag !== entryPageValidators;
}

/**
 * Reloads the page, the reconnect ladder's last rung. A 409 on the transport
 * endpoint means the server is serving WebRTC, and the stored stream mode is
 * switched first (`flipStreamMode`), only if this session never connected.
 * @param res The endpoint's answer (`serverAnswers`).
 * @returns
 */
function reloadPossiblyFlippingMode(res: Response): void {
  if (!wsEverOpened && res.status === 409 && flipStreamMode('webrtc')) {
    console.warn('[websockets] Server is serving WebRTC (endpoint 409); switching stored mode.');
  }
  location.reload();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initWebsockets);
} else {
  initWebsockets();
}

/**
 * Closes every queued JPEG stripe image and resets the frame-boundary blit
 * latch, which stale would blit the previous mode's back-buffer once.
 */
function cleanupJpegStripeQueue(): void {
  let closedCount = 0;
  while (jpegStripeRenderQueue.length > 0) {
    const segment = jpegStripeRenderQueue.shift();
    if (segment && segment.image && typeof segment.image.close === 'function') {
      try {
        segment.image.close();
        closedCount++;
      } catch (e) {
        /* ignore */
      }
    }
  }
  if (closedCount > 0) console.log(`Cleanup: Closed ${closedCount} JPEG stripe images.`);
  jpegStripesTaken.clear();
  lastDrawnJpegStripe = {};
  stripePendingFrameId = null;
  stripePendingDirty = false;
}

/**
 * Multistream Opus layouts for surround: the decoder needs an OpusHead
 * description carrying the same stream, coupled, and mapping tables the
 * server encodes with.
 */
const MULTIOPUS_CLIENT_LAYOUTS: Record<number, { streams: number; coupled: number; mapping: number[] }> = {
  6: { streams: 4, coupled: 2, mapping: [0, 4, 1, 2, 3, 5] },
  8: { streams: 5, coupled: 3, mapping: [0, 6, 1, 2, 3, 4, 5, 7] },
};

/**
 * The server's `audio_channels` setting, limited to the layouts the decoder handles.
 * @returns 1, 2, 6, or 8; 2 when unset or unknown.
 */
function getAudioChannelCount(): number {
  const ch = Number.parseInt(String(window.audio_channels), 10);
  return (ch === 1 || ch === 2 || ch === 6 || ch === 8) ? ch : 2;
}

/**
 * Where the web build serves libopus-wasm, which the audio workers import
 * where the engine has no WebCodecs audio; resolved against the page, as the
 * gamepad DB is, since a worker's own URL is a blob.
 * @returns
 */
function opusWasmUrl(): string {
  return new URL('codecs/libopus-wasm/index.js', document.baseURI).href;
}

/**
 * Builds the OpusHead description for a surround layout: magic, version 1,
 * channel count, a zero pre-skip (a live stream has nothing to trim), the
 * 48 kHz input rate, zero output gain, mapping family 1 (multistream), then
 * the stream and coupled counts and the channel mapping table.
 * @param channels
 * @returns `null` for a layout the client does not know.
 */
function buildMultiopusDescription(channels: number): ArrayBuffer | null {
  const layout = MULTIOPUS_CLIENT_LAYOUTS[channels];
  if (!layout) return null;
  const buf = new ArrayBuffer(21 + channels);
  const u8 = new Uint8Array(buf);
  const dv = new DataView(buf);
  u8.set([0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64]);
  u8[8] = 1;
  u8[9] = channels;
  dv.setUint16(10, 0, true);
  dv.setUint32(12, 48000, true);
  dv.setInt16(16, 0, true);
  u8[18] = 1;
  u8[19] = layout.streams;
  u8[20] = layout.coupled;
  u8.set(layout.mapping, 21);
  return buf;
}

/**
 * Source of the Opus decode worker. It answers `init` (channels and the
 * surround description), `decode`, `pcm` (a message of raw samples, which
 * needs no decoding), `reinitialize`, `reconnected` (a new connection,
 * whichever side holds its socket), `updatePipelineStatus`,
 * and `close`, and posts `decodedAudioData` with interleaved f32 PCM,
 * `decoderInitialized`, `decoderInitFailed`, and `decoderError`. A decoder an
 * error closed is started again by the next packet off the socket's own line,
 * once in `DECODER_RESTART_MS` at most, and by the next one the page relays.
 *
 * Surround is decoded one elementary stream at a time (`surroundDecoder`):
 * the engines' own multistream decoding either fails outright (WebKit) or
 * reorders the channels as if they were in Vorbis order (Chromium and
 * Gecko), while plain mono and stereo Opus decode alike everywhere, and the
 * stream table of the description puts each channel back where the server's
 * encoder read it -- the order the worklet's output takes as the speaker
 * layout. Every WebCodecs decoder, a surround stream's included, is
 * configured with the OpusHead of its mono or stereo stream (`opusHead`), the
 * description the codec registration defines: WebKit's GStreamer decoder
 * (WebKitGTK and WPE) builds its input caps from it and, given none, offers
 * caps its Opus element refuses, failing every packet, while Chromium and
 * Gecko decode alike with it or without it. An engine without AudioDecoder
 * decodes on libopus in WASM (`wasmDecoder`) loaded from the `opusUrl` of
 * `init`.
 */
const audioDecoderWorkerCode = `
${opusModuleSource.replace(/^export /gm, '')}
  let decoderAudio;
  let pipelineActive = true;
  let currentDecodeQueueSize = 0;
  // libopus-wasm, where the engine has no AudioDecoder, and whether no decoder
  // can be had, which leaves packets undecoded until the page asks again.
  let opusUrl = null;
  let decoderUnavailable = false;
  // A decoder closed by an error is started again by the next packet, though no
  // sooner than this after its last start, so one that always fails cannot spin.
  const DECODER_RESTART_MS = 5000;
  let decoderStartedAt = 0;
  // Set once the page hands over the worklet's line; until then decoded packets
  // go back through the page, which is also the path a worklet-less build takes.
  let pcmPort = null;
  let audioIn = null;
  // The line the sound comes down, and when it last did: a new socket's takes
  // over from the last one's with its first packet.
  let audioLine = null, audioLineAt = -Infinity;
  let lastAudioTs = null;
  // Set with each socket's port, for the first RED packet off it.
  let audioSocketNew = false;
  // What the socket reads of the audio's path (AUDIO_PATH_HOLD_MS): told to
  // the worklet as it changes, ahead of the PCM decoded after it.
  let path = 'wide';
  function notePath(now) {
    if (now === path) return;
    path = now;
    if (pcmPort) pcmPort.postMessage({ path });
    else self.postMessage({ type: 'audioPath', path });
  }

  // Outputs still due before a pending mark goes out; 0 when none is pending.
  let quietAfter = 0;
  // Per decode in flight, in order: whether that frame ends a sound, so its PCM
  // goes to the worklet marked quiet.
  const endsSound = [];

  // Tells the worklet the server's silence gate closed, behind the PCM of every
  // packet before the mark and ahead of any after it: a mark that overtakes a
  // decode waits for the outputs due when it came, and no more.
  function forwardQuiet() {
    if (currentDecodeQueueSize > 0) { quietAfter = currentDecodeQueueSize; return; }
    postQuiet();
  }

  function postQuiet() {
    quietAfter = 0;
    if (pcmPort) pcmPort.postMessage({ quiet: true });
    else self.postMessage({ type: 'audioQuiet' });
  }

  // One decode's output has gone to the worklet (or been dropped).
  function outputDone() {
    if (quietAfter > 0 && --quietAfter === 0) postQuiet();
  }

  function audioTsNewer(a, b) {
    const d = (a - b) >>> 0;
    return d !== 0 && d < 0x80000000;
  }

  function extractOpusFrames(arrayBuffer) {
    const bytes = new Uint8Array(arrayBuffer);
    if (arrayBuffer.byteLength <= 2) return [];
    const nRed = bytes[1] & ~${AUDIO_QUIET};
    if (!nRed) { lastAudioTs = null; return [arrayBuffer.slice(2)]; }
    // With n_red > 0 the bytes after the flag word are headers, not Opus, so a
    // truncated fixed part leaves no primary to salvage.
    if (arrayBuffer.byteLength < 6 + nRed * 4 + 1) { lastAudioTs = null; return []; }
    const pts = ((bytes[2] << 24) | (bytes[3] << 16) | (bytes[4] << 8) | bytes[5]) >>> 0;
    let pos = 6;
    const offsets = [], lens = [];
    for (let i = 0; i < nRed; i++) {
      const field = (bytes[pos + 1] << 16) | (bytes[pos + 2] << 8) | bytes[pos + 3];
      offsets.push((field >> 10) & 0x3fff);
      lens.push(field & 0x3ff);
      pos += 4;
    }
    pos += 1;
    // The declared block lengths must fit the payload: slice() clamps silently,
    // and the primary cannot be located without trustworthy lengths.
    let declared = pos;
    for (let i = 0; i < nRed; i++) { declared += lens[i]; }
    if (declared > arrayBuffer.byteLength) { lastAudioTs = null; return []; }
    const blocks = [];
    for (let i = 0; i < nRed; i++) {
      blocks.push({ ts: (pts - offsets[i]) >>> 0, buf: arrayBuffer.slice(pos, pos + lens[i]) });
      pos += lens[i];
    }
    blocks.push({ ts: pts, buf: arrayBuffer.slice(pos) });
    if (audioSocketNew && lastAudioTs !== null && !audioTsNewer(pts, lastAudioTs)) lastAudioTs = null;
    audioSocketNew = false;
    if (lastAudioTs === null) {
      lastAudioTs = pts;
      return [blocks[blocks.length - 1].buf];
    }
    const out = [];
    let last = lastAudioTs;
    for (const b of blocks) {
      if (audioTsNewer(b.ts, last)) { out.push(b.buf); last = b.ts; }
    }
    lastAudioTs = last;
    return out;
  }
  const decoderConfig = {
    codec: 'opus',
    numberOfChannels: 2,
    sampleRate: 48000,
  };

  // The OpusHead of a mono or stereo stream (RFC 7845 5.1): version 1, a zero
  // pre-skip, 48 kHz, zero gain, mapping family 0.
  function opusHead(channels) {
    const head = new Uint8Array(19);
    head.set([0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 1, channels]);
    new DataView(head.buffer).setUint32(12, 48000, true);
    return head.buffer;
  }

  // An Opus frame length field at pos (RFC 6716 3.2.1): [bytes it takes, length].
  function frameLength(u8, pos) {
    const b = u8[pos];
    return b < 252 ? [1, b] : [2, b + 4 * u8[pos + 1]];
  }

  // The elementary packets of a multistream packet. Every stream but the last
  // is self-delimited (RFC 6716 Appendix B): a plain packet with one more
  // length field in front of its last frame's data, which is cut out here.
  function splitStreams(buf, streams) {
    const u8 = new Uint8Array(buf);
    const out = [];
    let pos = 0;
    for (let s = 0; s < streams - 1; s++) {
      if (pos >= u8.length) return null;
      const start = pos;
      const code = u8[pos++] & 3;
      let pad = 0, data = 0, sdAt, sdSize, n, len;
      if (code === 2) {
        [n, len] = frameLength(u8, pos); pos += n; data = len;
      } else if (code === 3) {
        const count = u8[pos++];
        if (count & 0x40) {
          let p;
          do { p = u8[pos++]; pad += p === 255 ? 254 : p; } while (p === 255);
        }
        if (count & 0x80) {
          for (let i = 0; i < (count & 0x3f) - 1; i++) { [n, len] = frameLength(u8, pos); pos += n; data += len; }
        }
      }
      sdAt = pos;
      [sdSize, len] = frameLength(u8, pos);
      pos += sdSize;
      data = code === 1 ? 2 * len : code === 3 && !(u8[start + 1] & 0x80) ? (u8[start + 1] & 0x3f) * len : data + len;
      const end = pos + data + pad;
      if (end > u8.length) return null;
      const plain = new Uint8Array(end - start - sdSize);
      plain.set(u8.subarray(start, sdAt), 0);
      plain.set(u8.subarray(sdAt + sdSize, end), sdAt - start);
      out.push(plain.buffer);
      pos = end;
    }
    out.push(buf.slice(pos));
    return out;
  }

  // A decoder for the surround layout of an OpusHead description: one mono or
  // stereo decoder per elementary stream, whose outputs are reassembled into
  // interleaved frames of the channels the mapping table names, in order.
  function surroundDecoder(description, channels, onPcm, onError) {
    const head = new Uint8Array(description);
    const streams = head[19], coupled = head[20];
    const mapping = Array.from(head.subarray(21, 21 + channels));
    const decoders = [], held = [];
    const assemble = () => {
      while (held.every((q) => q.length > 0)) {
        const parts = held.map((q) => q.shift());
        const frames = parts[0].frames;
        const pcm = new Float32Array(frames * channels);
        mapping.forEach((coded, c) => {
          if (coded === 255) return;
          const stream = coded < 2 * coupled ? coded >> 1 : coupled + coded - 2 * coupled;
          const plane = parts[stream].planes[coded < 2 * coupled ? coded & 1 : 0];
          for (let f = 0; f < frames && f < plane.length; f++) pcm[f * channels + c] = plane[f];
        });
        onPcm(pcm.buffer);
      }
    };
    for (let k = 0; k < streams; k++) {
      held.push([]);
      decoders.push(new AudioDecoder({
        output: (d) => {
          const planes = [];
          for (let c = 0; c < d.numberOfChannels; c++) {
            const plane = new Float32Array(d.numberOfFrames);
            d.copyTo(plane, { planeIndex: c, format: 'f32-planar' });
            planes.push(plane);
          }
          held[k].push({ frames: d.numberOfFrames, planes });
          d.close();
          assemble();
        },
        error: onError,
      }));
    }
    return {
      get state() {
        return decoders.some((d) => d.state === 'closed') ? 'closed'
          : decoders.every((d) => d.state === 'configured') ? 'configured' : 'unconfigured';
      },
      async configure() {
        for (let k = 0; k < streams; k++) {
          const width = k < coupled ? 2 : 1;
          decoders[k].configure({ codec: 'opus', sampleRate: 48000, numberOfChannels: width, description: opusHead(width) });
        }
      },
      decode(chunk) {
        const bytes = new Uint8Array(chunk.byteLength);
        chunk.copyTo(bytes);
        const parts = splitStreams(bytes.buffer, streams);
        if (!parts) throw new Error('malformed multistream packet');
        parts.forEach((part, k) => decoders[k].decode(
          new EncodedAudioChunk({ type: 'key', timestamp: chunk.timestamp, data: part })));
      },
      close() {
        for (const d of decoders) { try { d.close(); } catch (e) { /* closed */ } }
      },
    };
  }

  // libopus in WASM for an engine with no AudioDecoder: mono and stereo decode
  // as they are, surround one elementary stream at a time into the order of
  // the description's mapping table, as surroundDecoder does. A packet's PCM
  // goes out a microtask after its decode call, as a WebCodecs output would,
  // so the caller's queue accounting has run first.
  function wasmDecoder(config, onPcm, onError) {
    const channels = config.numberOfChannels;
    const head = channels > 2 && config.description ? new Uint8Array(config.description) : null;
    const streams = head ? head[19] : 1, coupled = head ? head[20] : 0;
    const mapping = head ? Array.from(head.subarray(21, 21 + channels)) : null;
    const decoders = [];
    const dec = {
      state: 'configuring',
      decode(buffer) {
        const parts = head ? splitStreams(buffer, streams) : [buffer];
        if (!parts) throw new Error('malformed multistream packet');
        queueMicrotask(() => {
          if (dec.state !== 'configured') return;
          let outs;
          try { outs = parts.map((part, k) => decoders[k].decodeFloat(new Uint8Array(part))); }
          catch (e) { onError(e); return; }
          if (!head) { onPcm(outs[0].buffer); return; }
          const frames = outs[0].length / (coupled ? 2 : 1);
          const pcm = new Float32Array(frames * channels);
          mapping.forEach((coded, c) => {
            if (coded === 255) return;
            const paired = coded < 2 * coupled;
            const out = outs[paired ? coded >> 1 : coded - coupled];
            for (let f = 0; f < frames; f++) pcm[f * channels + c] = paired ? out[2 * f + (coded & 1)] : out[f];
          });
          onPcm(pcm.buffer);
        });
      },
      close() {
        dec.state = 'closed';
        for (const d of decoders) { try { d.free(); } catch (e) { /* freed */ } }
      },
    };
    dec.ready = (async () => {
      if (!opusUrl) throw new Error('no AudioDecoder and no WASM decoder to fall back on');
      const opus = await loadOpus(opusUrl, () => dec.state !== 'closed');
      for (let k = 0; k < streams; k++) {
        decoders.push(await opus.createDecoder({ sampleRate: 48000, channels: head ? (k < coupled ? 2 : 1) : channels }));
      }
      if (dec.state === 'closed') dec.close();
      else dec.state = 'configured';
    })();
    return dec;
  }

  // A packet as the decoder takes it: a chunk for WebCodecs, the bytes for WASM.
  function packet(buffer, timestamp) {
    return typeof AudioDecoder === 'undefined' ? buffer : new EncodedAudioChunk({ type: 'key', timestamp, data: buffer });
  }

  function postPcm(pcm, ending) {
    if (pcmPort) pcmPort.postMessage(ending ? { audioData: pcm, quiet: true } : { audioData: pcm }, [pcm]);
    else self.postMessage({ type: 'decodedAudioData', pcmBuffer: pcm, quiet: ending }, [pcm]);
  }

  // Raw samples need no decoder: whole frames go to the worklet as they came.
  // What comes straight from the socket worker, the page does not see: whether as raw samples.
  let codingTold = null;
  function noteCoding(raw) {
    if (raw === codingTold) return;
    codingTold = raw;
    self.postMessage({ type: 'coding', pcm: raw });
  }
  function forwardPcm(message) {
    const samples = message.slice(2);
    lastAudioTs = null;
    if (samples.byteLength === 0 || samples.byteLength % (4 * decoderConfig.numberOfChannels)) return;
    postPcm(samples, (new Uint8Array(message, 1, 1)[0] & ${AUDIO_QUIET}) !== 0);
  }

  async function initializeDecoderInWorker() {
    // Whatever its state: a surround one reads closed with one of its streams' decoders, the others open.
    if (decoderAudio) { try { decoderAudio.close(); } catch (e) { /* closed */ } }
    currentDecodeQueueSize = 0;
    endsSound.length = 0;
    quietAfter = 0;
    decoderUnavailable = false;
    decoderStartedAt = performance.now();
    const onError = (e) => {
      console.error('[AudioWorker] AudioDecoder error:', e.message, e);
      currentDecodeQueueSize = Math.max(0, currentDecodeQueueSize -1);
      endsSound.shift();
      outputDone();
    };
    const onPcm = (pcm) => {
      currentDecodeQueueSize = Math.max(0, currentDecodeQueueSize - 1);
      postPcm(pcm, !!endsSound.shift());
      outputDone();
    };
    const failed = (reason) => {
      decoderAudio = null;
      decoderUnavailable = true;
      self.postMessage({ type: 'decoderInitFailed', reason });
    };
    if (typeof AudioDecoder === 'undefined') {
      const wasm = wasmDecoder(decoderConfig, onPcm, onError);
      decoderAudio = wasm;
      try {
        await wasm.ready;
        if (decoderAudio === wasm) self.postMessage({ type: 'decoderInitialized', wasm: true });
      } catch (e) {
        if (decoderAudio === wasm) failed(String((e && e.message) || e));
      }
      return;
    }
    const surround = decoderConfig.numberOfChannels > 2 && decoderConfig.description;
    decoderAudio = surround
      ? surroundDecoder(decoderConfig.description, decoderConfig.numberOfChannels, onPcm, onError)
      : new AudioDecoder({ output: handleDecodedAudioFrameInWorker, error: onError });
    const config = surround ? decoderConfig : { ...decoderConfig, description: opusHead(decoderConfig.numberOfChannels) };
    try {
      const support = await AudioDecoder.isConfigSupported(
        surround ? { codec: 'opus', sampleRate: 48000, numberOfChannels: 2 } : config);
      if (support.supported) {
        await decoderAudio.configure(config);
        self.postMessage({ type: 'decoderInitialized' });
      } else {
        failed('configNotSupported');
      }
    } catch (e) {
      failed(e.message);
    }
  }

  async function handleDecodedAudioFrameInWorker(frame) {
    currentDecodeQueueSize = Math.max(0, currentDecodeQueueSize - 1);
    const ending = !!endsSound.shift();
    if (!frame || typeof frame.copyTo !== 'function' || typeof frame.allocationSize !== 'function' || typeof frame.close !== 'function') {
        if(frame && typeof frame.close === 'function') { try { frame.close(); } catch(e) { /* ignore */ } }
        outputDone();
        return;
    }
    let pcmDataArrayBuffer;
    try {
      const requiredByteLength = frame.allocationSize({ planeIndex: 0, format: 'f32' });
      if (requiredByteLength === 0) {
          try { frame.close(); } catch(e) { /* ignore */ }
          return;
      }
      pcmDataArrayBuffer = new ArrayBuffer(requiredByteLength);
      const pcmDataView = new Float32Array(pcmDataArrayBuffer);
      await frame.copyTo(pcmDataView, { planeIndex: 0, format: 'f32' });
      postPcm(pcmDataArrayBuffer, ending);
      pcmDataArrayBuffer = null;
    } catch (error) { /* console.error */ }
    finally {
      if (frame && typeof frame.close === 'function') {
        try { frame.close(); } catch (e) { /* ignore */ }
      }
      outputDone();
    }
  }

  self.onmessage = async (event) => {
    const { type, data } = event.data;
    switch (type) {
      case 'init':
        pipelineActive = data.initialPipelineStatus;
        if (data.channels) {
          decoderConfig.numberOfChannels = data.channels;
        }
        if (data.description) {
          decoderConfig.description = data.description;
        }
        if (data.opusUrl) opusUrl = data.opusUrl;
        await initializeDecoderInWorker();
        break;
      case 'quiet': forwardQuiet(); break;
      case 'pcm':
        if (data.path !== undefined) notePath(data.path);
        forwardPcm(data.message);
        break;
      case 'decode':
        if (data.path !== undefined) notePath(data.path);
        if (decoderAudio && decoderAudio.state === 'configured') {
          const chunk = packet(data.opusBuffer, data.timestamp || (performance.now() * 1000));
          try {
            if (currentDecodeQueueSize < 20) {
                 decoderAudio.decode(chunk); currentDecodeQueueSize++;
                 endsSound.push(!!data.quiet);
            }
          } catch (e) {
              currentDecodeQueueSize = Math.max(0, currentDecodeQueueSize - 1);
              if (decoderAudio.state === 'closed' || decoderAudio.state === 'unconfigured') await initializeDecoderInWorker();
          }
        } else if (!decoderUnavailable && (!decoderAudio || decoderAudio.state !== 'configuring')) {
          await initializeDecoderInWorker();
        }
        break;
      case 'reinitialize': await initializeDecoderInWorker(); break;
      case 'forgetCoding': codingTold = null; break;
      case 'pcmPort': pcmPort = event.data.port; break;
      case 'audioIn':
        const line = event.data.port;
        audioIn = line;
        audioSocketNew = true;
        audioIn.onmessage = (m) => {
          // The last socket's sound runs on until this one's can be told from
          // it, by the time its packets name, or it has ended.
          if (audioLine !== line) {
            const over = performance.now() - audioLineAt >= ${AUDIO_LINE_OVER_MS};
            const timed = m.data.buffer.byteLength > 2 && (new Uint8Array(m.data.buffer, 1, 1)[0] & ~${AUDIO_QUIET}) !== 0;
            if (audioLine && !over && !timed) return;
            if (audioLine) audioLine.onmessage = null;
            audioLine = line;
            audioSocketNew = over;
          }
          audioLineAt = performance.now();
          if (m.data.path !== undefined) notePath(m.data.path);
          const flags = m.data.buffer.byteLength < 2 ? 0 : new Uint8Array(m.data.buffer, 1, 1)[0];
          const quiet = (flags & ${AUDIO_QUIET}) !== 0;
          if (m.data.buffer.byteLength > 2) noteCoding((flags & ${AUDIO_PCM}) !== 0);
          if (flags & ${AUDIO_PCM}) { forwardPcm(m.data.buffer); return; }
          if (quiet && m.data.buffer.byteLength <= 2) { forwardQuiet(); return; }
          if (!decoderAudio || decoderAudio.state !== 'configured') {
            if (decoderAudio && decoderAudio.state === 'closed' && performance.now() - decoderStartedAt >= DECODER_RESTART_MS) void initializeDecoderInWorker();
            return;
          }
          const frames = extractOpusFrames(m.data.buffer).filter((opus) => opus.byteLength);
          frames.forEach((opus, i) => {
            try {
              decoderAudio.decode(packet(opus, performance.now() * 1000));
              currentDecodeQueueSize++;
              endsSound.push(quiet && i === frames.length - 1);
            } catch (err) { /* a reconfiguring decoder drops the packet */ }
          });
        };
        break;
      // The network may carry a codec now that was given up on.
      case 'reconnected': if (decoderUnavailable) await initializeDecoderInWorker(); break;
      case 'updatePipelineStatus': pipelineActive = data.isActive; break;
      case 'close':
        if (decoderAudio && decoderAudio.state !== 'closed') { try { decoderAudio.close(); } catch (e) { /* ignore */ } }
        decoderAudio = null; self.close(); break;
      default: break;
    }
  };
`;

/**
 * Source of the microphone AudioWorklet: converts captured frames to s16 and
 * posts them to the page, going quiet after a run of silent chunks. A context
 * left at the engine's own rate is brought to 24 kHz first
 * (`startMicrophoneCapture`).
 */
const micWorkletProcessorCode = `
class MicWorkletProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.SILENCE_THRESHOLD_CHUNKS = 300;
    this.silentChunkCounter = 0;
    this.isSending = true;
    // Resampling to 24 kHz: a Hann-windowed sinc low-pass under the new
    // Nyquist, then linear interpolation between its outputs.
    this.step = sampleRate / 24000;
    if (this.step !== 1) {
      const n = 31, cut = Math.min(0.5, 10800 / sampleRate);
      const taps = Array.from({ length: n }, (_, i) => {
        const x = i - (n - 1) / 2;
        const sinc = x === 0 ? 2 * cut : Math.sin(2 * Math.PI * cut * x) / (Math.PI * x);
        return sinc * (0.5 - 0.5 * Math.cos(2 * Math.PI * i / (n - 1)));
      });
      const sum = taps.reduce((a, b) => a + b, 0);
      this.taps = Float32Array.from(taps, (t) => t / sum);
      this.history = new Float32Array(n);
      this.prev = 0;
      this.at = 1;
    }
    // The encode worker's own line in: capture then reaches it whatever the
    // page's thread is doing. Until it is handed over, the page relays.
    this.out = this.port;
    this.port.onmessage = (e) => {
      if (e.data && e.data.type === 'end') this.ended = true;
      else if (e.data && e.data.port) this.out = e.data.port;
    };
  }
  resample(input) {
    const out = [];
    const h = this.history, taps = this.taps;
    for (let i = 0; i < input.length; i++) {
      h.copyWithin(0, 1);
      h[h.length - 1] = input[i];
      let y = 0;
      for (let k = 0; k < h.length; k++) y += taps[k] * h[k];
      for (; this.at <= 1; this.at += this.step) out.push(this.prev + (y - this.prev) * this.at);
      this.at -= 1;
      this.prev = y;
    }
    return out;
  }
  process(inputs, outputs, parameters) {
    if (this.ended) return false;
    const input = inputs[0];
    if (input && input[0]) {
      const inputChannelData = this.step === 1 ? input[0] : this.resample(input[0]);
      const int16Array = Int16Array.from(inputChannelData, x => x * 32767);
      const isCurrentChunkSilent = int16Array.every(item => item === 0);
      if (!isCurrentChunkSilent) {
        this.isSending = true;
        this.silentChunkCounter = 0;
      } else {
        this.silentChunkCounter++;
      }
      if (this.silentChunkCounter >= this.SILENCE_THRESHOLD_CHUNKS) {
        this.isSending = false;
      }
      if (this.isSending) {
        this.out.postMessage(int16Array.buffer, [int16Array.buffer]);
      }
    }
    return true;
  }
}
registerProcessor('mic-worklet-processor', MicWorkletProcessor);
`;

/**
 * Source of the microphone encode worker, which hosts the Opus AudioEncoder
 * off the main thread, mirroring the decode worker. The page forwards s16 PCM
 * as `pcm` messages and receives ready-to-send `0x02 + Opus` frames as
 * `chunk`; the restricted low-delay application is probed first. An engine
 * without AudioEncoder encodes alike on libopus in WASM, loaded from the
 * `opusUrl` of `init`.
 */
const micEncodeWorkerCode = `
${opusModuleSource.replace(/^export /gm, '')}
  let encoder = null, tsUs = 0, active = true, wirePort = null, wasm = false;
  // One Opus packet out as a 0x02 frame.
  const send = (opus) => {
    if (!active) return;
    const buf = new ArrayBuffer(1 + opus.byteLength);
    const frame = new Uint8Array(buf);
    frame[0] = 0x02;
    frame.set(opus, 1);
    if (wirePort) wirePort.postMessage(buf, [buf]);
    else self.postMessage({ type: 'chunk', buffer: buf }, [buf]);
  };
  // libopus in WASM for an engine with no AudioEncoder: the settings the
  // WebCodecs path asks for, in its default 20 ms frames, which the worklet's
  // render quanta are gathered into here.
  const wasmEncoder = async (url) => {
    const opus = await loadOpus(url, () => active);
    const enc = await opus.createEncoder({ sampleRate: 24000, channels: 1, frameSize: 480,
      application: opus.Application.RestrictedLowDelay, bitrate: ${MIC_BITRATE} });
    const frame = new Int16Array(enc.frameSize);
    let fill = 0;
    return {
      state: 'configured',
      encode(buffer) {
        const pcm = new Int16Array(buffer);
        for (let i = 0; i < pcm.length;) {
          const n = Math.min(frame.length - fill, pcm.length - i);
          frame.set(pcm.subarray(i, i + n), fill);
          fill += n;
          i += n;
          if (fill === frame.length) { fill = 0; send(enc.encode(frame)); }
        }
      },
      close() { this.state = 'closed'; enc.free(); },
    };
  };
  const onPcm = (buffer) => {
    if (!active || !encoder || encoder.state !== 'configured') return;
    if (!buffer || !(buffer instanceof ArrayBuffer) || buffer.byteLength === 0) return;
    if (wasm) { try { encoder.encode(buffer); } catch (err) {} return; }
    const numFrames = buffer.byteLength / 2;
    const audioData = new AudioData({ format: 's16', sampleRate: 24000, numberOfFrames: numFrames, numberOfChannels: 1, timestamp: tsUs, data: buffer });
    tsUs += Math.round(numFrames * 1e6 / 24000);
    try { encoder.encode(audioData); } catch (err) {}
    audioData.close();
  };
  self.onmessage = async (e) => {
    const m = e.data;
    if (m.type === 'pcmPort') { m.port.onmessage = (ev) => onPcm(ev.data); return; }
    if (m.type === 'wirePort') { wirePort = m.port; return; }
    if (m.type === 'init') {
      if (typeof AudioEncoder === 'undefined') {
        try {
          if (!m.opusUrl) throw new Error('no AudioEncoder and no WASM encoder to fall back on');
          const enc = await wasmEncoder(m.opusUrl);
          if (!active) { enc.close(); return; }
          encoder = enc;
          wasm = true;
          self.postMessage({ type: 'ready', wasm: true });
        } catch (err) { self.postMessage({ type: 'error', message: String(err && err.message) }); }
        return;
      }
      const base = { codec: 'opus', sampleRate: 24000, numberOfChannels: 1, bitrate: ${MIC_BITRATE} };
      let cfg = { ...base, opus: { application: 'lowdelay' } };
      try { const s = await AudioEncoder.isConfigSupported(cfg); if (!s || !s.supported) cfg = base; } catch (err) { cfg = base; }
      try {
        encoder = new AudioEncoder({
          output: (chunk) => {
            const opus = new Uint8Array(chunk.byteLength);
            chunk.copyTo(opus);
            send(opus);
          },
          error: (err) => self.postMessage({ type: 'error', message: String(err && err.message) }),
        });
        encoder.configure(cfg);
        self.postMessage({ type: 'ready' });
      } catch (err) { self.postMessage({ type: 'error', message: String(err && err.message) }); }
      return;
    }
    if (m.type === 'pcm') { onPcm(m.buffer); return; }
    if (m.type === 'stop') { active = false; try { encoder && encoder.state !== 'closed' && encoder.close(); } catch (err) {} encoder = null; return; }
  };
`;

/**
 * Names this page's audio to the platform's audio session
 * (`navigator.audioSession`, WebKit): 'playback' while it plays the stream,
 * so iOS keeps it audible with the ring/silent switch on (an AudioContext
 * otherwise joins the ambient session that switch mutes, where the WebRTC
 * transport's media element plays regardless), and 'play-and-record' from
 * the microphone's request until it stops. The session ends a microphone
 * track under any other type the page set, so a playback context built
 * meanwhile, even with the request still pending on a permission prompt,
 * leaves that type in place, which plays as well. A no-op where the engine
 * has no audio session.
 * @param type 'playback' or 'play-and-record'.
 */
function setAudioSessionType(type: string): void {
  try {
    if (navigator.audioSession && navigator.audioSession.type !== type) navigator.audioSession.type = type;
  } catch (e) { /* the engine refused the type */ }
}

/**
 * Starts the microphone uplink: getUserMedia at 24 kHz mono with processing
 * on, the capture worklet, and the encode worker whose Opus frames go
 * straight onto the socket, so only encoded bytes cross the wire and the
 * server decodes in pcmflux. A track that ends (the device unplugged, its
 * permission taken back) stops the uplink. Only a device the user picked in the
 * dashboard is insisted on: the one used last gives way to the default one
 * (`lastInputDeviceId`). Blocked for shared viewers.
 *
 * @param [askedByServer] The session asked rather than the user, so a refusal
 *   latches instead of raising a dialog.
 */
async function startMicrophoneCapture(askedByServer: boolean = false): Promise<void> {
  if (microphoneSwitchTimer !== null) {
    clearTimeout(microphoneSwitchTimer);
    microphoneSwitchTimer = null;
  }
  if (isSharedMode) {
    console.log("Shared mode: Microphone capture blocked.");
    isMicrophoneActive = false;
    postSidebarButtonUpdate();
    return;
  }
  // A request withdrawn is still open until the browser answers it, and holds up no other.
  if (isMicrophoneActive || (micPending && !micPending.withdrawn) || !navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
    if (!isMicrophoneActive) isMicrophoneActive = false;
    postSidebarButtonUpdate();
    return;
  }
  const pending = { withdrawn: false };
  const ask = (deviceId: string | null | undefined): Promise<MediaStream> => navigator.mediaDevices.getUserMedia({
    audio: {
      deviceId: deviceId ? { exact: deviceId } : undefined,
      sampleRate: 24000,
      channelCount: 1,
      echoCancellation: true,
      noiseSuppression: true,
      autoGainControl: true
    },
    video: false
  });
  micPending = pending;
  try {
    setAudioSessionType('play-and-record');
    const stream = await ask(preferredInputDeviceId ?? lastInputDeviceId).catch((e: unknown): Promise<MediaStream> => {
      // Not asked for as `ideal`: Chromium opens its default device over that.
      if (pending.withdrawn || preferredInputDeviceId || !lastInputDeviceId || errorName(e) !== 'OverconstrainedError') throw e;
      return ask(null);
    });
    if (pending.withdrawn) {
      stream.getTracks().forEach((track: MediaStreamTrack): void => track.stop());
      // Another start may be under way by now, and record.
      if (micPending === pending) setAudioSessionType('playback');
      return;
    }
    micStream = stream;
    const [track] = stream.getAudioTracks();
    if (track) lastInputDeviceId = track.getSettings().deviceId;
    if (micAudioContext && micAudioContext.state !== 'closed') await micAudioContext.close();
    // Withdrawn from here on, the stop has let go of all there was.
    if (pending.withdrawn) return;
    micAudioContext = new AudioContext({
      sampleRate: 24000
    });
    try {
      micSourceNode = micAudioContext.createMediaStreamSource(micStream);
    } catch (e) {
      // An engine that cannot resample a stream into a context of another
      // rate (Firefox before 148) refuses it at 24 kHz; at its default rate the
      // context runs at the stream's, and the capture worklet resamples.
      if (errorName(e) !== 'NotSupportedError') throw e;
      await micAudioContext.close();
      if (pending.withdrawn) return;
      micAudioContext = new AudioContext();
      micSourceNode = micAudioContext.createMediaStreamSource(micStream);
      console.info(`[Main] Microphone captured at ${micAudioContext.sampleRate} Hz and resampled to 24 kHz, the engine refusing a 24 kHz context.`);
    }
    if (micAudioContext.state === 'suspended') await micAudioContext.resume();
    if (pending.withdrawn) return;
    if (typeof micWorkletProcessorCode === 'undefined' || !micWorkletProcessorCode) throw new Error("micWorkletProcessorCode undefined");
    await micAudioContext.audioWorklet.addModule(workletModuleURL(micWorkletProcessorCode));
    if (pending.withdrawn) return;
    micWorkletNode = new AudioWorkletNode(micAudioContext, 'mic-worklet-processor');
    const micEncodeWorkerURL = URL.createObjectURL(new Blob([micEncodeWorkerCode], { type: 'application/javascript' }));
    micEncodeWorker = new Worker(micEncodeWorkerURL);
    URL.revokeObjectURL(micEncodeWorkerURL);
    micEncodeWorker.onmessage = (event: MessageEvent<{ type: string; buffer: ArrayBuffer; wasm?: boolean; message?: string }>): void => {
      const m = event.data;
      if (m.type === 'chunk') {
        if (!(websocket && websocket.readyState === WebSocket.OPEN && isMicrophoneActive)) return;
        try { websocket.send(m.buffer); } catch (e) { console.error("Error sending mic Opus:", e); }
      } else if (m.type === 'ready' && m.wasm) {
        console.log('[Main] Microphone encodes Opus on libopus in WASM, the engine having no AudioEncoder.');
      } else if (m.type === 'error') {
        console.error("Mic AudioEncoder error:", m.message);
      }
    };
    micEncodeWorker.onerror = (e: ErrorEvent): void => console.error("Mic encode worker error:", e && e.message);
    micEncodeWorker.postMessage({ type: 'init', opusUrl: opusWasmUrl() });
    if (websocket && websocket.connectSend) {
      // Capture worklet -> encode worker -> socket worker, no page hop: a
      // stalled page then delays outgoing voice no more than incoming.
      const pcmLine = new MessageChannel();
      micWorkletNode.port.postMessage({ port: pcmLine.port1 }, [pcmLine.port1]);
      micEncodeWorker.postMessage({ type: 'pcmPort', port: pcmLine.port2 }, [pcmLine.port2]);
      const wireLine = new MessageChannel();
      micEncodeWorker.postMessage({ type: 'wirePort', port: wireLine.port1 }, [wireLine.port1]);
      websocket.connectSend(wireLine.port2);
    }
    micWorkletNode.port.onmessage = (event: MessageEvent<ArrayBuffer | null>): void => {
      const pcm16Buffer = event.data;
      if (!(micEncodeWorker && isMicrophoneActive)) return;
      if (!pcm16Buffer || !(pcm16Buffer instanceof ArrayBuffer) || pcm16Buffer.byteLength === 0) return;
      try { micEncodeWorker.postMessage({ type: 'pcm', buffer: pcm16Buffer }, [pcm16Buffer]); }
      catch (e) { console.error("Mic PCM forward error:", e); }
    };
    micWorkletNode.port.onmessageerror = (event: MessageEvent): void => console.error("Error from mic worklet:", event);
    micSourceNode.connect(micWorkletNode);
    isMicrophoneActive = true;
    const ended = (): void => {
      if (micStream === stream) stopMicrophoneCapture();
    };
    if (track) track.addEventListener('ended', ended);
    if (track && track.readyState === 'ended') ended();
    else postSidebarButtonUpdate();
  } catch (error) {
    console.error('Failed to start microphone capture:', error);
    if (!askedByServer && !pending.withdrawn) alert(`Microphone error: ${String(errorName(error))} - ${String(messageOf(error))}`);
    else if (isCaptureRefusal(error)) micDemandRefused = true;
    // What a later start has by now is its own.
    if (micPending !== pending) return;
    stopMicrophoneCapture();
    // A refused request leaves the stop above nothing to release.
    setAudioSessionType('playback');
  } finally {
    if (micPending === pending) micPending = null;
  }
}

/**
 * Stops the microphone uplink and releases the stream, worklet, worker, and
 * context; a start still under way is withdrawn, so the stream its permission
 * prompt gives it is released at once.
 */
function stopMicrophoneCapture(): void {
  if (microphoneSwitchTimer !== null) {
    clearTimeout(microphoneSwitchTimer);
    microphoneSwitchTimer = null;
  }
  if (micPending) micPending.withdrawn = true;
  if (!isMicrophoneActive && !micStream && !micAudioContext) {
    if (isMicrophoneActive) {
      isMicrophoneActive = false;
      postSidebarButtonUpdate();
    }
    return;
  }
  if (micStream) {
    micStream.getTracks().forEach((track: MediaStreamTrack): void => track.stop());
    micStream = null;
  }
  if (micAudioContext) {
    closeWorkletContext(micAudioContext, micWorkletNode).catch((e: unknown): void => console.error('Error closing mic AudioContext:', e));
    micAudioContext = null;
  }
  if (micWorkletNode) {
    micWorkletNode.port.onmessage = null;
    micWorkletNode.port.onmessageerror = null;
    try {
      micWorkletNode.disconnect();
    } catch (e) {}
    micWorkletNode = null;
  }
  if (micEncodeWorker) {
    try { micEncodeWorker.postMessage({ type: 'stop' }); } catch (e) {}
    try { micEncodeWorker.terminate(); } catch (e) {}
    micEncodeWorker = null;
  }
  if (micSourceNode) {
    try {
      micSourceNode.disconnect();
    } catch (e) {}
    micSourceNode = null;
  }
  setAudioSessionType('playback');
  if (isMicrophoneActive) {
    isMicrophoneActive = false;
    postSidebarButtonUpdate();
  }
}

/**
 * Send-buffer budget of the webcam uplink, in milliseconds of its own bitrate.
 * A frame is dropped rather than queued past it: a camera frame that old is
 * of no use to the session by the time it lands, and a fixed byte budget is a
 * latency budget in disguise that at these rates spans many seconds.
 */
const WEBCAM_QUEUE_MS = 250;
/**
 * Payload of the last frame sent, so the budget above can never fall below one
 * frame. The rungs that are not rate-controlled (JPEG is quality-driven) put
 * frames far larger than a nominal bitrate implies, and a budget under one
 * frame admits nothing until each send has fully drained -- half the camera's
 * rate, or a stall on a slow link.
 */
let webcamLastFrameBytes = 0;

/**
 * Starts the webcam uplink (lib/webcam-capture.ts): each encoded frame is
 * sent as one binary `[0x06][codec][flags][payload]` message that the
 * server's virtual camera decodes for the V4L2 device. Flags bit 0 marks a
 * keyframe; bits 1 to 2 carry the frame's clockwise rotation in quarter turns
 * and bit 3 a horizontal flip applied after it, the orientation metadata the
 * encoder never bakes into the bitstream. The encoder targets the server's
 * `webcam_max_bitrate`, the ceiling the WebRTC offer puts on the same camera,
 * and the send queue is bounded by it. Frames are dropped rather than queued
 * while the socket is backed up (`WEBCAM_QUEUE_MS`). Blocked for shared
 * viewers.
 *
 * @param [askedByServer] The session asked rather than the user, so a refusal
 *   latches instead of raising a dialog.
 */
function startWebcamCapture(askedByServer: boolean = false): void {
  if (isSharedMode || webcamCapture) {
    return;
  }
  webcamCapture = new WebcamCapture({
    encoderPreference: webcamEncoderPreference,
    bitrate: webcamMaxBitrate,
    ...webcamSize,
    sendFrame: (codec: number, keyframe: boolean, payload: Uint8Array<ArrayBufferLike>, rotation: number | undefined, flip: boolean | undefined): void => {
      if (!(websocket && websocket.readyState === WebSocket.OPEN && isWebcamActive)) {
        return;
      }
      const messageBuffer = new ArrayBuffer(3 + payload.byteLength);
      const bytes = new Uint8Array(messageBuffer);
      bytes[0] = 0x06;
      bytes[1] = codec;
      bytes[2] = (keyframe ? 0x01 : 0x00) | ((((rotation || 0) / 90) & 0x03) << 1) | (flip ? 0x08 : 0x00);
      bytes.set(payload, 3);
      try {
        webcamLastFrameBytes = messageBuffer.byteLength;
        websocket.send(messageBuffer);
      } catch (e) {
        console.error("Error sending webcam frame:", e);
      }
    },
    canSend: (): boolean => !websocket
      || websocket.bufferedAmount <= Math.max(
        webcamCapture!.bitrate / 8 * WEBCAM_QUEUE_MS / 1000, webcamLastFrameBytes),
    onStateChange: (active: boolean): void => {
      isWebcamActive = active;
      // The capture also ends by itself, with its track: kept, it would refuse the next start.
      if (!active) webcamCapture = null;
      postSidebarButtonUpdate();
    },
    onError: (error: Error): void => {
      console.error('Webcam capture error:', error);
      if (!askedByServer) alert(`Webcam error: ${error.name || 'Error'} - ${error.message || error}`);
      else if (isCaptureRefusal(error)) webcamDemandRefused = true;
      stopWebcamCapture();
    },
  });
  if (websocket && websocket.connectWebcam) {
    // Encoded frames go encode worker -> socket worker directly; the socket
    // worker frames them and answers dropped-send gaps with a keyframe ask.
    webcamCapture.setWireProvider((): MessagePort | null => {
      if (!websocket || !websocket.connectWebcam) return null;
      const line = new MessageChannel();
      websocket.connectWebcam(line.port2);
      return line.port1;
    });
  }
  void webcamCapture.start(preferredWebcamDeviceId!);
}

/** Stops the webcam uplink. */
function stopWebcamCapture(): void {
  if (webcamCapture) {
    webcamCapture.stop();
    webcamCapture = null;
  }
  if (isWebcamActive) {
    isWebcamActive = false;
    postSidebarButtonUpdate();
  }
}

/** Tears everything down as the page goes away: timers, capture, socket, audio, decoders, and buffers, then resets the UI state. */
function cleanup(): void {
  if (metricsIntervalId) {
    clearInterval(metricsIntervalId);
    metricsIntervalId = null;
  }
  if (backpressureIntervalId) {
    clearInterval(backpressureIntervalId);
    backpressureIntervalId = null;
  }
  clearSharedStallWatchdog();
  void releaseWakeLock();
  stopReconnecting();
  if (window.isCleaningUp) return;
  window.isCleaningUp = true;
  console.log("Cleanup: Starting cleanup process...");
  screenWatch?.stop();
  screenWatch = null;
  if (!isSharedMode) { stopMicrophoneCapture(); stopWebcamCapture(); }
  fileUploader.leave();

  if (websocket) {
    websocket.onopen = null;
    websocket.onmessage = null;
    websocket.onerror = null;
    websocket.onclose = null;
    if (websocket.readyState === WebSocket.OPEN || websocket.readyState === WebSocket.CONNECTING) websocket.close();
    websocket = null;
    pagePings.closed();
    window.selkiesTransport = null;
    videoDivertOn = false;
  }
  mediaPlayer.disconnected();
  agents.disconnected();
  if (audioContext) {
    closeWorkletContext(audioContext, audioWorkletNode).catch((e: unknown): void => console.error('Cleanup error:', e));
    audioContext = null;
    releaseOutputRoute();
    audioWorkletNode = null;
    audioWorkletProcessorPort = null;
    window.currentAudioBufferSize = 0;
    if (audioDecoderWorker) {
      audioDecoderWorker.postMessage({ type: 'close' });
      audioDecoderWorker.terminate(); 
      audioDecoderWorker = null;
    }
  }
  cleanupJpegStripeQueue();
  clearAllVncStripeDecoders();
  preferredInputDeviceId = null;
  lastInputDeviceId = undefined;
  preferredOutputDeviceId = null;
  status = 'connecting';
  loadingText = '';
  streamStarted = false;
  inputInitialized = false;
  if (statusDisplayElement) statusDisplayElement.textContent = 'Connecting...';
  if (statusDisplayElement) statusDisplayElement.classList.remove('hidden');
  if (playButtonElement) playButtonElement.classList.remove('hidden');
  if (overlayInput) overlayInput.style.cursor = 'auto';
  isVideoPipelineActive = true;
  isAudioPipelineActive = true;
  isMicrophoneActive = false;
  pipelinesToggledByUser.clear();
  serverSettingsReceived = false;
  pendingInitialAudioStart = false;
  window.fps = 0;
  frameCount = 0;
  lastFpsUpdateTime = performance.now();
  console.log("Cleanup: Finished cleanup process.");
  window.isCleaningUp = false;
}

/**
 * Resets the video state after the server's PIPELINE_RESETTING: the shared
 * keyframe gate, the frame id, every buffer, and the decoders of the current
 * mode, clearing the canvas for the modes that repaint it whole.
 * @param [reason] Logged.
 */
function performServerInitiatedVideoReset(reason: string = "unknown"): void {
  console.log(`Performing server-initiated video reset. Reason: ${reason}. Current lastReceivedVideoFrameId before reset: ${lastReceivedVideoFrameId}`);

  lastReceivedVideoFrameId = -1;
  lastPresentedVideoFrameId = null;
  lastAckSentId = -1;
  if (websocket && typeof websocket.resetVideoAck === 'function') websocket.resetVideoAck();
  console.log(`  Reset lastReceivedVideoFrameId to ${lastReceivedVideoFrameId}.`);

  cleanupJpegStripeQueue();

  if (isVideoEncoder(currentEncoderMode)) {
    clearAllVncStripeDecoders();
  }
  // A worker decoder the stream just torn down disqualified gets its turn back.
  if (workerDecodeFailed) {
    workerDecodeFailed = false;
    workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
    workerKeyframeCodec = null;
    updateVideoDivert();
  }

  if (canvasContext && canvas && !isVideoEncoder(currentEncoderMode)) {
    try {
      canvasContext.setTransform(1, 0, 0, 1, 0, 0);
      canvasContext.clearRect(0, 0, canvas.width, canvas.height);
      console.log("  Cleared canvas during server-initiated reset.");
    } catch (e) {
      console.error("  Error clearing canvas during server-initiated reset:", e);
    }
  }

}

/** Tells the server the decoder let frame `id` go, so the encoder predicts past it (`LOST_FRAME`). */
function sendLostFrame(id: number): void {
    if (websocket && websocket.readyState === WebSocket.OPEN) {
        websocket.send(`LOST_FRAME ${id}`);
        requests.lost++;
    }
}

let lastKeyframeRequestTime = -Infinity;
/**
 * Asks the server for an IDR when a decoder waits for its first keyframe
 * (a recreated stripe decoder, a shared viewer joining). The GOP is
 * infinite, so this is the only recovery path and shared viewers request
 * too; debounced here, harder for shared viewers, and rate-limited server-side.
 * @param [replaced] For a decoder just rebuilt in place of the stream's last
 *     one, which goes out at once.
 * @param [manual] For an explicit user refresh action, which bypasses the
 *     automatic recovery debounce window (still throttled by the UI cooldown
 *     and server rate limit).
 */
function requestKeyframe(replaced = false, manual = false): void {
    // A stream this browser cannot decode, whose encoder it cannot change, is not helped by one,
    // short of a decoder that replaced the one refusing it.
    if (codecRefusalUnanswerable && !replaced) return;
    if (!websocket || websocket.readyState !== WebSocket.OPEN) return;
    const now = performance.now();
    if (!replaced && !manual && now - lastKeyframeRequestTime < (isSharedMode ? 1500 : 500)) return;
    lastKeyframeRequestTime = now;
    websocket.send("REQUEST_KEYFRAME");
    requests.keyframes++;
}

/**
 * Sees to it that a picture just cleared comes back, which a still screen
 * would not send again on its own: asks for it now where `started` frames were
 * lost with it, and where nothing has been shown a little later, as the server
 * drops a request close behind another page's.
 */
function pictureCleared(started: boolean): void {
    const at = performance.now();
    if (started) requestKeyframe(true);
    setTimeout((): void => {
        if (lastVideoOutputAt < at && !document.hidden) requestKeyframe();
    }, 600);
}

/**
 * Rebuilds every video decoder so a changed acceleration preference takes
 * hold, then resyncs from a fresh IDR. The main decoder is only fed in shared
 * mode; the stripe and worker decoders are rebuilt from the next keyframe by
 * the paths that own them, and a worker decoder disqualified by the same
 * broken path gets its turn back.
 */
function restartDecodersForAcceleration(): void {
    workerDecoderCodec = null; workerDecoderW = 0; workerDecoderH = 0;
    workerKeyframeCodec = null;
    workerDecodeFailed = false;
    if (videoWorker) {
        try { videoWorker.postMessage({ type: 'closeDecoder' }); } catch (_) {}
    }
    clearAllVncStripeDecoders();
    requestKeyframe(true);
}

/**
 * The decoder fallback ladder. A codec reclaimed by the browser is a soft
 * error left to the tab-focus re-init. A decoder that accepted its config and
 * then failed is the signature of a broken hardware path, so the first hard
 * error retries the same encoder on software decode; errors from the decoders
 * that switch replaced are absorbed for a settle period. A failure after that
 * forgets the preference, counts a crash, and reloads: a shared viewer just
 * resyncs, a controller resets its settings to safe defaults for its tab
 * (`holdCrashSafeSettings`), stepping the encoder down for the tab too
 * (`storeFallbackEncoder`) to h264enc and, at three crashes, to jpeg. What the
 * ladder stores outlives its reload in a browser without storage to give too
 * (`keepForReload`), or it would start over, and reload, for ever. jpeg mode runs no VideoDecoder, so an error there is
 * handover noise from a stream the server has yet to stop and never escalates.
 * @param error
 * @param context Which decoder failed.
 */
function initiateFallback(error: Error | DOMException, context: string): void {
    if (error.name === 'QuotaExceededError' || (error.message && error.message.includes('reclaimed'))) {
        console.warn(`[initiateFallback] Ignoring soft error (Context: ${context}): Codec reclaimed by browser. Waiting for tab focus to re-initialize.`);
        return;
    }
    if (!window.isFallingBack && answerTenBitDecodeError()) {
        console.warn(`[initiateFallback] Decoder error (Context: ${context}) on a 10-bit stream this browser shows no picture of; 10-bit goes off, the decoder stays.`);
        return;
    }
    if (!softwareDecodeAttempted && !window.isFallingBack &&
        currentEncoderMode !== 'jpeg') {
        softwareDecodeAttempted = true;
        softwareDecodeSwitchedAt = softwareDecodeSince = performance.now();
        console.warn(`[initiateFallback] Decoder error (Context: ${context}); retrying on software decode.`, error);
        rememberSoftwareDecode(true, `decoder error (${context}: ${(error && error.message) || error})`);
        restartDecodersForAcceleration();
        return;
    }
    if (performance.now() - softwareDecodeSwitchedAt < SOFTWARE_DECODE_SETTLE_MS) {
        console.warn(`[initiateFallback] Ignoring decoder error (Context: ${context}) from the decoders the software switch replaced.`);
        return;
    }
    // An engine that takes the configuration and refuses the stream at decode
    // (WebKit does for AV1): a codec with a rung below it steps the ladder the
    // way a refused configuration does, rather than reloading into the crash
    // count.
    const codec = codecOfEncoder(currentEncoderMode);
    if (!isSharedMode && isVideoEncoder(currentEncoderMode) && codec !== 'h264') {
        if (codecRefusalPending) return;
        answerRefusedCodec(`${codec} (refused at decode)`, codec);
        if (codecRefusalPending) {
            softwareDecodeAttempted = false;
            rememberSoftwareDecode(false);
            clearAllVncStripeDecoders();
            return;
        }
    }
    // Software decode that has put out no frame proves nothing against the
    // stream: the engine may have no software decoder for it at all (one can
    // take the config and then fail to start). Short of the crash ladder, the
    // decoder the engine picks gets the stream back, and the retry stays
    // spent, so its next failure reaches the ladder.
    if (preferSoftwareDecode && !window.isFallingBack && !(lastVideoOutputAt > softwareDecodeSince)) {
        console.warn(`[initiateFallback] Software decode put out no frame (Context: ${context}); leaving the choice of decoder to the browser.`, error);
        rememberSoftwareDecode(false);
        softwareDecodeSwitchedAt = performance.now();
        restartDecodersForAcceleration();
        return;
    }
    console.error(`FATAL DECODER ERROR (Context: ${context}).`, error);
    if (window.isFallingBack) return;
    window.isFallingBack = true;
    rememberSoftwareDecode(false);
    if (websocket && websocket.readyState === WebSocket.OPEN) {
        websocket.onclose = null;
        websocket.close();
        pagePings.closed();
    }
    if (metricsIntervalId) {
      clearInterval(metricsIntervalId);
      metricsIntervalId = null;
    }
    if (isSharedMode) {
        console.log("Shared client fallback: Reloading page to re-sync with the stream.");
        if (statusDisplayElement) {
            statusDisplayElement.textContent = 'A video error occurred. Reloading to re-sync with the stream...';
            statusDisplayElement.classList.remove('hidden');
        }
    } else {
        let crashCount = Number.parseInt(window.localStorage.getItem(CRASH_COUNT_KEY) || '0');
        crashCount++;
        keepForReload('localStorage', CRASH_COUNT_KEY, crashCount.toString());
        const why = `decoder crash ${crashCount} in this browser (${context}: ${(error && error.message) || error})`;
        let encoder = null;
        if (crashCount >= 3) {
            encoder = 'jpeg';
        } else if (currentEncoderMode !== 'jpeg') {
            encoder = 'h264enc';
        } else {
            // Un-escalating from jpeg would loop the ladder on builds whose
            // WebCodecs claims H.264 support but fails at decode().
            keepForReload('localStorage', CRASH_COUNT_KEY, '0');
        }
        if (encoder) storeFallbackEncoder(encoder, why);
        holdCrashSafeSettings(why);
        console.log(`Primary client fallback, ${why}: this tab reloads on safe defaults${encoder ? ` and the ${encoder} encoder` : ''}.`);
        if (statusDisplayElement) {
            statusDisplayElement.textContent = 'A critical video error occurred. Resetting to default settings and reloading...';
            statusDisplayElement.classList.remove('hidden');
        }
    }
    setTimeout((): void => {
        window.location.reload();
    }, 3000);
}

/**
 * Builds the UI and checks the engine: a secure context is required; without
 * WebCodecs the stream is pinned to the jpeg encoder, which decodes through
 * createImageBitmap, and a server-locked H.264 encoder is reported when it
 * arrives rather than decoded into a crash loop.
 * @returns False when the page cannot run.
 */
function runPreflightChecks(): boolean {
    initializeUI();
    if (!window.isSecureContext) {
        console.error("FATAL: Not in a secure context. WebCodecs require HTTPS.");
        if (statusDisplayElement) {
            statusDisplayElement.textContent = 'Error: This application requires a secure connection (HTTPS). Please check the URL.';
            statusDisplayElement.classList.remove('hidden');
        }
        if (playButtonElement) playButtonElement.classList.add('hidden');
        return false;
    }

    if (typeof window.VideoDecoder === 'undefined') {
        console.warn("VideoDecoder API unavailable: the stream is pinned to the jpeg encoder.");
        pinJpegEncoder();
    } else {
        console.log("Pre-flight checks passed: Secure context and VideoDecoder API are available.");
    }
    return true;
}

/** Pins the jpeg encoder, the fallback ladder's last rung. */
function pinJpegEncoder(): void {
    currentEncoderMode = 'jpeg';
    storeFallbackEncoder('jpeg', 'no WebCodecs VideoDecoder');
}

onPageLeave(cleanup, {
    peak: async (): Promise<number> => {
        // The metrics' last report is a second old or more in a hidden page.
        await new Promise<void>((resolve) => {
            peakReported = resolve;
            setTimeout(resolve, METRICS_INTERVAL_MS);
            audioWorkletProcessorPort?.postMessage({ type: 'getBufferSize' });
        });
        const peak = peakPlayed;
        peakPlayed = 0;
        return peak;
    },
    busy: (): boolean => isMicrophoneActive || fileUploader.busy(),
});
window.webrtcInput = null;
}
