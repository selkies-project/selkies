/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 *
 * This file incorporates work covered by the following copyright and
 * permission notice:
 *
 *   Copyright 2019 Google LLC
 *
 *   Licensed under the Apache License, Version 2.0 (the "License");
 *   you may not use this file except in compliance with the License.
 *   You may obtain a copy of the License at
 *
 *        http://www.apache.org/licenses/LICENSE-2.0
 *
 *   Unless required by applicable law or agreed to in writing, software
 *   distributed under the License is distributed on an "AS IS" BASIS,
 *   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 *   See the License for the specific language governing permissions and
 *   limitations under the License.
 */

/**
 * The WebRTC streaming core: one bundled peer connection carrying the video
 * and audio the server encodes, the webcam and microphone uplinks on sendonly
 * transceivers, and a data channel for everything else.
 *
 * Client to server on the data channel, as text: `SETTINGS,{json}` (the
 * persisted settings on connect and the passthrough settings later), `r,WxH`
 * (stream resolution), `s,DPI`, `vb,kbps`, `ab,bps`, `_arg_fps,N`, `_crf,N`,
 * `_rc,mode`, `_ebc,bool`, `cmd,command`, `kr` (release every key), `cr`
 * (cache-only clipboard fetch), `REQUEST_CLIPBOARD`, `START_VIDEO` /
 * `STOP_VIDEO` (this peer's feed), `REQUEST_KEYFRAME`, `SET_NATIVE_CURSOR_RENDERING,0|1`,
 * `vp,originX,originY,scaleX,scaleY` (this page's stream box on the user's
 * desktop, relayed to the other displays), the `midi,` verbs of
 * `lib/midi.ts`, the
 * `_f,fps` and `_l,ms` client metrics, `_stats_video,{json}` when the server
 * asked for raw reports, and the chunked clipboard transfer of
 * `lib/clipboard-worker-bridge.ts`. Server to client arrives through the
 * `WebRTCClient` callbacks: the settings payload, `clipboard-msg*` messages,
 * cursor and display-config updates, stats, and system actions (`reload`,
 * `mk_access,0|1`, `command_error,text`, the apps panel's `apps_job,{json}` and
 * `apps_state,{json}` (`lib/app-commands.ts`), `auth_success,{json}` /
 * `role_update,{json}`, `resolution,WxH`, `video_declined,mime`,
 * `capture_demand,<subject>,0|1`, `midi_unavailable` (`lib/midi.ts`),
 * `machine_no_agent` (`lib/machine-trouble.ts`), the `pointer,` echo trackpad mode asks
 * for with `_pointer_echo,0|1`, the `machine_pointer,` of another machine, and
 * the `caret,` a session reports to place the IME's composition, lib/input.ts).
 *
 * The page hash selects the role: none is the controller, `#shared` a strict
 * viewer, `#playerN` a viewer with gamepad slot N, and `#display2-<position>`
 * the secondary display page, which streams its own region of the extended
 * desktop and keeps its per-display settings under `_display2` keys.
 * Signaling scopes controller and slot uniqueness per display id, the server
 * runs one pipeline per display, and the position rides the connect metadata.
 *
 * Contract with the dashboards. Globals published on `window`: `selkiesLogs`
 * (capped log ring buffers), `fps`, `displayRefreshRate` (the display's
 * measured refresh, lib/display-refresh.ts; null until measured),
 * `stream_info`, `stream_client`, and
 * `stream_stats` (lib/stream-stats.ts), `currentAudioBufferSize`, `manualResolution`,
 * `enable_resize`, `streamResolutionDiverged`, `webrtcInput`, and every server
 * setting as `window[key]`. Window messages handled (same origin):
 * `setScaleLocally`, `resetResolutionToWindow`, `setManualResolution`,
 * `setUseCssScaling`, `settings`, `command`, `pipelineControl`, `requestKeyframe`,
 * `gamepadControl`, `clipboardUpdateFromUI`, `clipboardImageUpdate`,
 * `clipboardCopySecret`, `audioDeviceSelected`, `requestFullscreen`, `setSynth`,
 * `showVirtualKeyboard`, `setAntiAliasing`, `setUseBrowserCursors`, `setRawPointerMotion`,
 * `setMacCmdAsCtrl`, `setMacCtrlClickAsRightClick`, `setKeyboardKeysOnly`, `setImePreedit`, `setMacOptionAsAlt`, `setMediaKeys`, `setMediaArtwork`, `mediaControl` and `mediaPanelOpen` (lib/media-player.ts), `setMidi`, `setTrackpadSpeed`, `setTouchScroll`, `setGamepadRumble`, `touchinput:trackpad`, `touchinput:touch`, `statsOpen`,
 * `setColorScheme` (lib/color-scheme.ts, which takes it itself), `pagePing`, answered with
 * `pagePong` (lib/page-ping.ts), plus the `requestFileUpload` DOM
 * event. Window messages posted: `sidebarButtonStatusUpdate`,
 * `pipelineStatusUpdate`, `effectiveCursorState`, `scalingDpiFollowed`,
 * `screenScalingChanged` (lib/screen-scaling.ts),
 * `serverSettings`, `clipboardContentUpdate`, `fileUpload` warnings, `trackpadModeUpdate`,
 * `clientRoleUpdate`, `displayRefresh` (the same refresh), `toggleDashboard`
 * (with `keyboard` where the keyboard goes to the dashboard),
 * `toggleTouchGamepad`, `transportAdvice`. The frame rate asked for follows the display's refresh
 * where the stored choice is `display` or where there is none
 * (`requestedStreamFramerate`). Flags read:
 * `window.__selkiesModeSwitching` (a mode switch in progress suppresses the
 * recovery reconnects), `window.__selkiesAuthProbe` (re-presents the
 * login after an auth drop), `window.clipboard_enabled`.
 * @module
 */

import { WebRTCClient } from "./lib/webrtc.ts";
import { WebRTCSignaling } from "./lib/signaling.ts";
import { Input, slotList, slotPlayerIndex } from "./lib/input.ts";
import { publishViewerGrants } from "./lib/viewer-grants.ts";
import { streamDensity as streamDensityOf, autoScalingDpi, resolutionScalingDpi, publishedScale, capStreamSize, capCssForStream, floorStreamSize, streamFillsBox, autoStreamBox, centeredOffset, pinnedStreamBox, clearPinnedStreamFit, STREAM_FILL_TOLERANCE, STREAM_SIDE_CAP, H264_RTP_MACROBLOCKS } from "./lib/stream-density.ts";
import { createClipboardSync, createClipboardGestures, createDeferredClipboardWriter, createIncomingClipboard, createLocalClipboardSender, createTaggedClipboardFetch, clipboardPreviewMessage, reencodeBlobAsPng, localClipboardBlocker, digestedPayload, keepClipboardCrlf } from "./lib/clipboard-sync.ts";
import { createFileUploader } from "./lib/file-upload.ts";
import { ClipboardWorkerBridge, sendClipboardChunked } from './lib/clipboard-worker-bridge.ts';
import { detectKeyboardLayout } from './lib/keyboard-layout.ts';
import { currentColorScheme, onColorSchemeChange } from './lib/color-scheme.ts';
import { installAuthGuard } from './lib/auth-guard.ts';
import { getSessionToken, installSessionCookie, sessionAuthHeaders } from './lib/session-token.ts';
import { queryDisplayId, queryViewOnly, readUrlFragment, urlFragmentKeyword } from './lib/page-url.ts';
import { nameStream, titleFromSettings } from './lib/page-title.ts';
import { storageKeyForServerKey, resolveSpec, HIDPI_SPEC, clipboardDirectionOpen } from './lib/conditional-settings.ts';
import { createInputToggles } from './lib/input-toggles.ts';
import { TOUCH_SCROLL_KEY } from './lib/touch-controls.ts';
import { createMediaKeys } from './lib/media-keys.ts';
import { createMediaPlayer } from './lib/media-player.ts';
import { createAgents } from './lib/agents.ts';
import { createMidi } from './lib/midi.ts';
import { getRoutePrefix, getStorageAppName, canDecodeFullColor, canDecodeTenBit, tenBitFormat, canReceiveEncoder, isCaptureRefusal, isSkiaWebKit, displayLabel, entryPageTag, serverAnswers, videoPacketsReceived, rememberCcStart, forgetCcStart, selectedDisplayId, rememberSelectedDisplay, isDisplayId } from './lib/util.ts';
import { keyboardAssist, showVirtualKeyboard } from './lib/virtual-keyboard.ts';
import { codecOfEncoder, codecCarriesFullColor, codecCarriesTenBit } from './lib/wire-codecs.ts';
import { WEBCAM_ENCODER_PREFERENCES, webcamSizeOf } from './lib/webcam-capture.ts';
import { onPageLeave } from './lib/page-leave.ts';
import { createPagePings } from './lib/page-ping.ts';
import { createPrintJobs, printDocument } from './lib/print-jobs.ts';
import { offerCopiedFiles } from './lib/copied-files.ts';
import { createFileDialogs } from './lib/file-dialogs.ts';
import { forwardAppsEvent } from './lib/app-commands.ts';
import { StreamStats, DecodeCapability, webrtcDecoder, FIRST_SAMPLE_MS } from './lib/stream-stats.ts';
import { createPresentMeter, watchVideo } from './lib/present-meter.ts';
import { FRAMERATE_DISPLAY, requestedFramerate, watchDisplayRefresh } from './lib/display-refresh.ts';
import { operatorScalingDpi, screenScopedKey, watchScreen } from './lib/screen-scaling.ts';
import type { ScreenWatch } from './lib/screen-scaling.ts';
import { storeItem } from './lib/page-storage.ts';
import { flipStreamMode, streamModeSettled } from './lib/mode-switch.ts';
import { DISPLAY_SETTINGS, holdDisplaySettings, releaseHeldSettings, restoreHeldPicks, storedChoice, withoutHeldDerived } from './lib/held-settings.ts';
import type { ClipboardChannelMessage, CursorData, DisplayConfig, DisplaySettingsPayload, PrintDocument, SettingsPayload } from './lib/webrtc.ts';
import type { ClipboardDigest, ClipboardSkip } from './lib/clipboard-sync.ts';
import type { DisplayRefreshWatch } from './lib/display-refresh.ts';
import type { PrintJobs } from './lib/print-jobs.ts';
import type { StreamInfo, StreamSample } from './lib/stream-stats.ts';
import type { VideoWatch } from './lib/present-meter.ts';
import type { CandidateStats, CodecStats, ConnectionStats, PeerConfig } from './lib/webrtc.ts';
import { isPeerConfig } from './lib/webrtc.ts';
import type { DisplayLayouts, RoleVerdict } from './lib/input.ts';
import { isRoleVerdict } from './lib/input.ts';
import type { FramerateSpan } from './lib/display-refresh.ts';
import type { ServerSettingEntry } from './lib/conditional-settings.ts';
import { createResumedFrame } from './lib/resumed-frame.ts';
import { createPathSilence, packetsHeard, PATH_LOOK_MS } from './lib/path-silence.ts';
import { createStillOverlay } from './lib/still-overlay.ts';
import { machineTroubleOf, sayNoAgent, showMachineTrouble } from './lib/machine-trouble.ts';
import { errorName, messageOf, numberOr, stringOr } from './lib/narrow.ts';
import { installConsoleDiagnostics } from './lib/diagnostics.ts';

installAuthGuard();
installSessionCookie();
installConsoleDiagnostics();

/**
 * Local keyboard layout hint, resolved once at script init so it is ready by
 * the time signaling and ICE bring the data channel up; `null` is unknown and
 * omitted. This core sends its settings once per session, so a probe that
 * lands after that send follows on its own.
 */
let detectedKeyboardLayout: string | null = null;
let persistentSettingsSent = false;
/** The live WebRTCClient, mirrored here for module-scope consumers. */
let activeWebrtcClient: WebRTCClient | null = null;
void detectKeyboardLayout().then((layout: string | null): void => {
    detectedKeyboardLayout = layout;
    if (layout && persistentSettingsSent && activeWebrtcClient) {
        try {
            activeWebrtcClient.sendDataChannelMessage(`SETTINGS,${JSON.stringify({ keyboardLayout: layout })}`);
        } catch (e) { /* session may not be up yet */ }
    }
});

// The desktop follows the page's color scheme as it changes (lib/color-scheme.ts); this
// core sends its settings once per session, so a change after that send follows on its own.
onColorSchemeChange((scheme: string): void => {
    if (!persistentSettingsSent || !activeWebrtcClient) return;
    try {
        activeWebrtcClient.sendDataChannelMessage(`SETTINGS,${JSON.stringify({ color_scheme: scheme })}`);
    } catch (e) { /* session may not be up yet */ }
});

/** Per-transfer id, so concurrent multipart clipboard sends never interleave. */
let __clipboardTransferCounter = 0;
/** The server's `command_enabled`; true until a server advertises otherwise. */
let serverCommandEnabled = true;

/**
 * Injects the stylesheet for the video container, overlay, and status bar.
 * Resolution handlers size and center the video, including an exact-size box
 * larger than the viewport. The container clips it without clamping its size.
 */
function InitUI(): void {
	let style = document.createElement('style');
	style.textContent = `
	body {
		background-color: #000000;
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
	.video-container #overlayInput{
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

	.loading-text {
		margin-top: 1em;
	}

	.hidden {
		display: none !important;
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
	`;
  document.head.appendChild(style);
}

/**
 * Builds the WebRTC core.
 * @returns `initialize`
 *     builds the DOM, connects signaling, and opens the peer connection;
 *     `cleanup` tears the session down and resets every session-scoped value.
 */
export default function webrtc(): {initialize: () => void, cleanup: () => void} {
	let appName;
	let crf = 25;
	/** Video bitrate in kbps. */
	let videoBitRate = 8000;
	let videoFramerate = 60;
	/** The server's framerate setting (`min`, `max`, `default`, `overridden`), once its settings arrived. */
	let framerateSpan: FramerateSpan | null = null;
	/** The measurement of this page's display (lib/display-refresh.ts); null on a shared viewer. */
	let displayRefresh: DisplayRefreshWatch | null = null;
	/** The frame rate this peer last asked for, null where it named none. */
	let framerateAsked: number | null = null;
	/** Audio bitrate in bps. */
	let audioBitRate = 128000;
	let showStart = false;
	let showDrawer = false;
	/**
	 * Gaming mode is fullscreen holding the pointer and the keyboard; a transport
	 * switch rebuilds Input, so the mode it was in is carried over.
	 */
	let gamingModeActive = false;
	/** Cap of the `window.selkiesLogs` ring buffers; every entry also goes to the console. */
	const MAX_LOG_ENTRIES = 1000;
	const pushCapped = (arr: string[], v: string): void => { arr.push(v); if (arr.length > MAX_LOG_ENTRIES) arr.shift(); };
	let logEntries: string[] = [];
	let debugEntries: string[] = [];
	window.selkiesLogs = { log: logEntries, debug: debugEntries };
	window.selkiesCollectTransportDiagnostics = async (): Promise<Record<string, unknown>> => {
		const latest = window.stream_stats?.latest ?? null;
		const base: Record<string, unknown> = {
			transport: 'webrtc',
			status,
			encoder: encoder || null,
			rate_control_mode: rateControlMode,
			fps: window.fps ?? null,
			rtt_ms: latest?.rtt_ms ?? null,
		};
		if (activeWebrtcClient && activeWebrtcClient.peerConnection) {
			try {
				const stats = await activeWebrtcClient.getConnectionStats();
				const video = stats.reports.videoRTP;
				const audio = stats.reports.audioRTP;
				const pair = stats.reports.selectedCandidatePairId
					? stats.reports.candidatePairs[stats.reports.selectedCandidatePairId]
					: undefined;
				const localCandidate = pair?.localCandidateId
					? stats.reports.localCandidates[pair.localCandidateId]
					: undefined;
				const remoteCandidate = pair?.remoteCandidateId
					? stats.reports.remoteCandidates[pair.remoteCandidateId]
					: undefined;
				const videoCodec = video?.codecId
					? stats.reports.codecs[video.codecId]?.mimeType ?? null
					: (stats.video.codecName || null);
				const audioCodec = audio?.codecId
					? stats.reports.codecs[audio.codecId]?.mimeType ?? null
					: null;
				base.webrtc = {
					connection_state: activeWebrtcClient.peerConnection.connectionState,
					ice_connection_state: activeWebrtcClient.peerConnection.iceConnectionState,
					rtt_ms: typeof pair?.currentRoundTripTime === 'number'
						? Math.round(pair.currentRoundTripTime * 1000 * 10) / 10 : null,
					packets_lost: (video?.packetsLost ?? 0) + (audio?.packetsLost ?? 0),
					nack_count: video?.nackCount ?? 0,
					pli_count: video?.pliCount ?? 0,
					frames_dropped: video?.framesDropped ?? 0,
					freezes: video?.freezeCount ?? 0,
					jitter_buffer_ms: video?.jitterBufferEmittedCount
						? Math.round((1000 * (video.jitterBufferDelay ?? 0) / video.jitterBufferEmittedCount) * 100) / 100
						: null,
					video_codec: videoCodec,
					audio_codec: audioCodec,
					local_candidate_type: localCandidate?.candidateType ?? null,
					remote_candidate_type: remoteCandidate?.candidateType ?? null,
					protocol: remoteCandidate?.protocol ?? localCandidate?.protocol ?? null,
				};
			} catch {
				// Peer connection closed or unavailable during stats read.
			}
		}
		return base;
	};
	let status = 'connecting';
	let clipboardStatus = 'disabled';
	/** Server-synced direction gates: in is client to server, out is server to client. */
	let clipboard_in_enabled = true;
	let clipboard_out_enabled = true;
	/** Whether the clipboard follows every change on its own, or only when asked. */
	let clipboard_seamless = true;
	let windowResolution = [];
	let encoder = "";
	let rateControlMode = "cbr";
	let gamepad = {
			gamepadState: 'disconnected',
			gamepadName: 'none',
	};

	let connectionStat: Record<string, string | number> = {
		connectionStatType: "unknown",
		connectionLatency: 0,
		connectionVideoLatency: 0,
		connectionAudioLatency: 0,
		connectionAudioCodecName: "NA",
		connectionAudioBitrate: 0,
		connectionPacketsReceived: 0,
		connectionPacketsLost: 0,
		connectionBytesReceived: 0,
		connectionBytesSent: 0,
		connectionCodec: "unknown",
		connectionVideoDecoder: "unknown",
		connectionResolution: "",
		connectionFrameRate: 0,
		connectionVideoBitrate: 0,
		connectionAvailableBandwidth: 0
	};

	var videoElement: HTMLVideoElement | null = null;
	/**
	 * Set on a fatal server verdict (close 4000/4001): blocks every recovery
	 * reload, the peer connection's and the resume watchdog's, so a superseded
	 * page cannot re-enter the takeover loop.
	 */
	let fatalConnectionHalt = false;
	/** The entry page's validators when the first session connected (`entryPageTag`). */
	let entryPageBaseline: string | null = null;
	/**
	 * How long a peer connection may stay `failed` or `disconnected` before a
	 * new session replaces it: `failed` is final, and its short grace only lets
	 * a signaling drop arriving with it take the reconnect instead;
	 * `disconnected` heals by itself when the path comes back in time. Where
	 * the server answers a request meanwhile, the network is up: a path that
	 * came back with it heals within a second, and one that does not is gone.
	 */
	const PC_FAILED_GRACE_MS = 400;
	const PC_DISCONNECTED_GRACE_MS = 8000;
	const PC_HEALING_GRACE_MS = 1000;
	/**
	 * Sessions that ended `failed` in a row while the signaling socket stayed
	 * up, and whether one ever connected. A socket to this page's server that
	 * works beside a media path that does not is what WebSockets streams over,
	 * so the page's first session failing, or two in a row after one that
	 * connected, posts `transportAdvice` offering it; a connected session
	 * withdraws the offer.
	 */
	let failedSessions = 0;
	let sessionEverConnected = false;
	let transportAdvised = false;
	const ADVICE_FAILED_SESSIONS = 2;
	/** The displays are the host's monitors, which keep a mode of their own that need not fit the page. */
	let hostMonitors = false;
	/** Screen Wake Lock sentinel, null while not held. */
	let wakeLockSentinel: WakeLockSentinel | null = null;
	let preferredOutputDeviceId: string | null = null;
	let preferredInputDeviceId: string | null = null;
	let serverLatency = 0;
	let resizeRemote = false;
	let scaleLocal = false;
	let debug = false;
	let turnSwitch = false;
	let playButtonElement: HTMLButtonElement | null = null;
	let statusDisplayElement: HTMLDivElement | null = null;
	let rtime: Date | null = null;
	/** Resize debounce delay in milliseconds. */
	let rdelta = 500;
	let rtimeout = false;
	let manualWidth: number | null, manualHeight: number | null = 0;
	window.manualResolution = false;
	window.fps = 0;
	window.currentAudioBufferSize = 0;
	let enableWebrtcStatics = false;

	var videoConnected = "";
	var statWatchEnabled = false;
	var webrtc: WebRTCClient | null = null;
	const pagePings = createPagePings();
	/**
	 * Sends a page's ping on the input channel. A connection that `failed` does
	 * not come back, though its channel can still read open; one that is
	 * `disconnected` can, and its channel then carries the ping.
	 * @param key The ping's number.
	 * @returns Whether there was a connection to send it on.
	 */
	const sendPagePing = (key: number): boolean => {
		if (!webrtc?.dataChannelOpen() || videoConnected === 'failed') return false;
		webrtc.sendDataChannelMessage(`_sent,${key}`);
		return true;
	};
	/** The cumulative counters of the last stats tick, null until one ran with the stats open. */
	let statsBaseline: ({ pc: RTCPeerConnection; counts: Record<string, number>; opened: Record<string, number> } & Record<'at' | 'bytes' | 'framesDecoded' | 'totalDecodeTime' | 'jitterBufferDelay' | 'jitterBufferEmittedCount' | 'audioJitterBufferDelay' | 'audioJitterBufferEmittedCount' | 'micBytes' | 'webcamBytes', number>) | null = null;
	/** `MediaCapabilities` on the stream's configuration, asked once per configuration. */
	const decodeCapable = new DecodeCapability();
	/**
	 * What the received video decodes to (`readDecodedFrame`): the format of a
	 * frame read from the track or of the element's picture, undefined until
	 * one is read, and whether it was read since the stats last opened.
	 */
	let decodedFrame: { key: string; track: VideoPixelFormat | null | undefined; element: VideoPixelFormat | null | undefined; current: boolean; reading: boolean } = { key: '', track: undefined, element: undefined, current: false, reading: false };
	/**
	 * What reaches the screen, counted off the `<video>` from the stats'
	 * baseline tick until they shut (`lib/present-meter.ts`), each frame dated
	 * by the engine's own `receiveTime` where it has one.
	 */
	const presentMeter = createPresentMeter(null);
	let presentWatch: VideoWatch | null = null, videoNotShown = 0;
	const streamStats = new StreamStats({
		transport: 'webrtc',
		send: (message: string): void => {
			const channel = webrtc && webrtc._send_channel;
			if (!channel || channel.readyState !== 'open') throw new Error('not connected');
			webrtc!.sendDataChannelMessage(message);
		},
		isViewer: (): boolean => isSharedMode,
		onOpenChange: (open: boolean): void => {
			statsBaseline = null;
			if (presentWatch) presentWatch.stop();
			presentWatch = null;
			if (!open) return;
			decodedFrame.current = false;
			tickStatsNow();
		},
	});
	var input: Input | null = null;
	/** How often the stats loop reads the peer connection while the stats are shut, in ms. */
	const STATS_SHUT_MS = 5000;
	/**
	 * The stats loop's next tick and the tick itself, and the metrics loop's
	 * interval, cleared on cleanup so a reconnect never double-starts a loop.
	 */
	let statsTimer: number | null = null;
	let statsTick: (() => Promise<void>) | null = null;
	let metricsLoopId: number | null = null;
	/**
	 * CSS scaling on means dpr 1 everywhere; off, the resolution senders and the
	 * input math apply devicePixelRatio. Off by default so an auto-resolution
	 * HiDPI client renders a physical-resolution buffer.
	 */
	let useCssScaling = false;
	/**
	 * The desktop DPI slider value (96 is 100%), independent of the resolution
	 * and the HiDPI toggle; derived from devicePixelRatio unless a pick is stored.
	 */
	let scalingDPI = 96;
	let isVideoPipelineActive = true;
	let isAudioPipelineActive = true;
	/**
	 * Pipelines the user has toggled, kept over a reconnect in place. The
	 * session's start policy (the server's `*_on_start` settings) is applied
	 * once per connection, by `applyStartPolicy` on its first server_settings
	 * payload, and never over a choice already made here.
	 */
	let pipelinesToggledByUser = new Set();
	/** Whether this peer connection's first server_settings payload has been applied. */
	let startPolicyApplied = false;
	let isMicrophoneActive = false;
	let microphoneStarting = false;
	/** Which of the microphone's toggles and device switches is the latest; an older one changes nothing. */
	let microphoneAttempt = 0;
	let isWebcamActive = false;
	let webcamBusy = false;
	/** Set when a capture the server asked for was refused, so a session whose user said no is
	 * not asked again at every demand; the user's own toggle clears it. */
	let micDemandRefused = false;
	let webcamDemandRefused = false;
	let preferredWebcamDeviceId: string | null = null;
	/** `webcam_encoder`: the codec the camera sender is set to among the negotiated ones. */
	let webcamEncoderPreference = 'auto';
	/** `webcam_width` and `webcam_height`: the size the browser's camera is asked for. */
	let webcamSize = webcamSizeOf({});
	let isGamepadEnabled = true;

	/**
	 * Per-message budget on the data channel: the negotiated SCTP maximum
	 * message size (the minimum of both ends) where the browser exposes it,
	 * else the 256 KiB pre-negotiation standard, capped at 1 MiB to bound
	 * per-message buffering, less 512 bytes for the message prefix.
	 * @returns
	 */
	const dcMessageBudget = (): number => {
		const nego = (typeof webrtc !== 'undefined' && webrtc && webrtc.peerConnection &&
			webrtc.peerConnection.sctp && webrtc.peerConnection.sctp.maxMessageSize) || 0;
		const limit = nego > 0 ? Math.min(nego, 1024 * 1024) : 256 * 1024;
		return limit - 512;
	};
	/**
	 * Raw bytes per clipboard chunk, before base64 expansion, and the channel
	 * backlog a transfer waits below before queueing the next.
	 *
	 * Sized for latency, not capacity: input shares this ordered channel and
	 * the media streams share its bandwidth, so a transfer left to fill the
	 * channel puts both behind it. A multiple of 3, to concatenate as base64.
	 */
	const CLIPBOARD_CHUNK_SIZE = 16383;
	const CLIPBOARD_BACKLOG_BYTES = 64 * 1024;
	const CLIENT_CONTROLLER = "controller";
	const CLIENT_VIEWER = "viewer";

	let detectedSharedModeType = null;
	let playerInputTargetIndex: number | undefined = 0;
	let clientRole: string | null = null;
	let clientSlot: number | number[] | null = null;

	/** Render and input preferences, persisted under the keys the WebSocket core uses too. */
	let antiAliasingEnabled = true;
	let trackpadMode = false;
	/**
	 * Cursor-rendering preference in force: seeded from localStorage at
	 * connect, then updated by a dashboard pick (persisted) or a server-pushed
	 * value (not persisted, so a later server-side change stays re-pushable).
	 * The effective value adds the multi-monitor override.
	 */
	let useBrowserCursors = true;
	/**
	 * Whether a secondary display page is connected (server display-config
	 * broadcast). Multi-monitor forces browser-cursor rendering: the
	 * server-drawn cursor overlay tracks only one capture region.
	 */
	let isSecondaryDisplayConnected = false;
	/** Rounds resolutions to multiples of 16 (encoder macroblocks) instead of 2. */
	let force_aligned_resolution = false;

	let enable_binary_clipboard = true;
	let clipboardWorker: ClipboardWorkerBridge | null = new ClipboardWorkerBridge();
	/** Connect-time cache-only fetch tracking (`lib/clipboard-sync.ts`). */
	const taggedClipboardFetch = createTaggedClipboardFetch();
	const armTaggedClipboardReply = (): void => taggedClipboardFetch.arm();
	const consumeInitClipboardFetch = (): boolean => taggedClipboardFetch.consume();
	/** Server-clipboard cache, change-only sync and copy request queue; the send hook late-binds `webrtc`. */
	/**
	 * PNG-normalizes an image on the worker, which is where the decode and
	 * re-encode of a large one belong; the page's own canvas covers a worker
	 * that cannot do it.
	 */
	const reencodePngOffThread = (blob: Blob): Promise<Blob> => clipboardWorker!.reencodePng(blob)
		.then((r: { result: Blob; mimeType: string; byteLength: number; }): Blob => r.result)
		.catch((): Promise<Blob> => reencodeBlobAsPng(blob));
	/**
	 * Chromium-engine detection: userAgentData brands are authoritative and
	 * `window.chrome` a fallback for older engines that expose no brands; iOS,
	 * Firefox, and CriOS are excluded.
	 */
	const isChromium = ((): boolean => {
		const isIOS = /iPad|iPhone|iPod/.test(navigator.userAgent) ||
			(navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
		const isFirefox = /Firefox|FxiOS/.test(navigator.userAgent);
		const isCriOS = /CriOS/.test(navigator.userAgent);
		const brands = (navigator.userAgentData && navigator.userAgentData.brands) || [];
		const isChromiumBrand = brands.some((b: { brand: string; version: string; }): boolean => /Chromium|Google Chrome/.test(b.brand));
		return (isChromiumBrand || typeof window.chrome !== 'undefined') && !isIOS && !isFirefox && !isCriOS;
	})();
	/** The still screen's exact pixels over the stream's `<video>` (lib/still-overlay.ts). */
	const stillOverlay = createStillOverlay(() => [videoElement], isChromium, () => {
		try { webrtc?.sendDataChannelMessage('_still,lost'); } catch (_) {}
	});

	const clipboardSync = createClipboardSync({
		isChromium,
		canRead: (): boolean => !!clipboard_in_enabled,
		sendRequest: (): void => webrtc!.sendDataChannelMessage('REQUEST_CLIPBOARD'),
		digestBytes: async (buf: ArrayBuffer): Promise<ClipboardDigest> => {
			const { byteLength, hash } = await clipboardWorker!.hashBytes(buf);
			return digestedPayload(byteLength, hash);
		}
	});
	/**
	 * Retry queue for local clipboard writes of server pushes: a write the
	 * engine refuses (no focus, no user activation) waits for the next real
	 * gesture.
	 */
	const deferredClipboardWriter = createDeferredClipboardWriter();
	/** The server-to-client clipboard, shared with the WebSocket core (`lib/clipboard-sync.ts`). */
	const incomingClipboard = createIncomingClipboard({
		worker: clipboardWorker,
		clipboardSync,
		writer: deferredClipboardWriter,
		toPng: reencodePngOffThread,
		canWriteLocal: (): boolean => clipboard_seamless && clipboardStatus === 'enabled' && clipboard_out_enabled,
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

	const hash = urlFragmentKeyword();
	const hashSharedDisplay = /^#display(?:[1-9]\d+|[2-9])-shared$/.test(hash);
	const viewOnlyQuery = queryViewOnly();
	if (hash === '#shared' || hashSharedDisplay || viewOnlyQuery) {
        clientRole = CLIENT_VIEWER;
        clientSlot = -1;
        detectedSharedModeType = 'shared';
        playerInputTargetIndex = undefined;
    } else if (hash.startsWith('#player')) {
        clientRole = CLIENT_VIEWER;
        const playerNum = Number.parseInt(hash.substring(7), 10);
        clientSlot = playerNum || null;
        if (playerNum >= 2 && playerNum <= 4) {
            detectedSharedModeType = `player${playerNum}`;
            playerInputTargetIndex = playerNum - 1;
        }
    } else {
        clientRole = CLIENT_CONTROLLER;
        clientSlot = 1;
        playerInputTargetIndex = 0;
    }

	const isSharedMode = detectedSharedModeType !== null;
	const isStrictViewer = detectedSharedModeType === "shared";
	/** A token's verdict names the page's slots; without one, its keyword does. */
	const slotsFromVerdict = getSessionToken() !== '';
	publishViewerGrants({ pad: !slotsFromVerdict && clientRole === CLIENT_VIEWER && slotList(clientSlot) !== null, input: false });
	/** Whether the server's `mk_access` action granted this viewer the full input context. */
	let collabInputGranted = false;

	const storageAppName = getStorageAppName();
	/** The last server_settings payload, posted again when the display's settings change under the dashboards. */
	let lastServerSettings: Record<string, ServerSettingEntry> | null = null;

	/**
	 * Settings that get a `_display2` suffix on the second-display page, so the
	 * two displays' picks never share a key; must match the dashboards'
	 * `getPrefixedKey` and the WebSocket core.
	 */
	const hashDisplay = /^#display((?:[1-9]\d+|[2-9]))/.exec(hash);
	const queryDisplay = queryDisplayId();
	const storedDisplay = hash === '' ? selectedDisplayId() : null;
	const storageDisplayId = hashDisplay ? `display${hashDisplay[1]}`
		: queryDisplay ?? (storedDisplay && isDisplayId(storedDisplay) ? storedDisplay : 'primary');
	/** Display rectangles (+ per-page scale) from the last display-config update. */
	let latestDisplayLayouts: DisplayLayouts | null = null;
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
		return streamDensityOf({ useCssScaling, localScale: scalingDPI / 96, manual: window.manualResolution,
		                         displayId: storageDisplayId, layouts: latestDisplayLayouts, shared: isSharedMode,
		                         wayland: serverWayland });
	}
	/**
	 * The codec this page's display streams: what the server said of the stream
	 * last, or what was picked since; empty until either.
	 */
	let streamCodec = '';
	/** Runs from a pick of H.264 until the server names it: its word of another codec meanwhile is from before. */
	let h264Wait: number | undefined;
	/**
	 * How long that is at most. The pick's way up, the capture's restart and
	 * the second it settles for take a few seconds, and a slow link holds the
	 * messages ahead of the pick as well. A pick the server does not take costs
	 * the page some of its size for as long.
	 */
	const H264_WAIT_MS = 20_000;
	/** The codec the server named last. It names one as its stream changes and no more, so a word left aside does not come again. */
	let namedCodec = '';
	/** The size last asked for on this connection, `WxH`; empty before the first. */
	let requestedSize = '';
	/** The preset as it was picked: `manualWidth` and `manualHeight` follow what the server made of it. */
	let pickedPreset: [number, number] | null = null;
	/** The most macroblocks a request may hold: H.264 has a bound over RTP, the other codecs none (lib/stream-density.ts). */
	const streamMacroblocks = (): number =>
		(streamCodec || codecOfEncoder(encoder)) === 'h264' ? H264_RTP_MACROBLOCKS : Infinity;
	/** A window's CSS size, held to what a request at this page's density may ask for. */
	const streamCssSize = (width: number, height: number): [number, number] =>
		capCssForStream(width, height, streamDensity(), STREAM_SIDE_CAP, streamMacroblocks());
	/** The density the last request was built on; a change re-requests on a secondary. */
	let appliedStreamDensity = 0;
	/** The density the last SETTINGS reported as the display scale. */
	let reportedStreamDensity = 0;
	/**
	 * The operator's floor on the shorter side of an automatic request
	 * (`resize_min_short_side`); 0 for none. Stored as it arrives and read back on
	 * load, so a reload's first request is already floored rather than shrinking
	 * the live desktop until the settings come.
	 */
	let resizeMinShortSide = 0;
	/** The scale the last SETTINGS published, reconciled when the realized buffer settles. */
	let reportedDisplayScale = 0;
	/**
	 * Hands the density to the input layer and, on a secondary whose density
	 * moved (a HiDPI or UI-scaling change, or on X11 the primary's scale),
	 * requests the stream at it again.
	 */
	function followStreamDensity(): void {
		const density = streamDensity();
		if (input && input.setStreamDensity) input.setStreamDensity(density);
		const changed = appliedStreamDensity > 0 && Math.abs(density - appliedStreamDensity) > 1e-6;
		appliedStreamDensity = density;
		if (changed && storageDisplayId !== 'primary' && !window.manualResolution) {
			console.log(`Stream density changed: ${density}.`);
			handleResizeUI();
		}
	}
	const PER_DISPLAY_SETTINGS = [
		'framerate', 'video_crf', 'video_fullcolor', 'video_10bit',
		'video_streaming_mode', 'use_cpu', 'cpu_encode_threading',
		'video_paintover_crf', 'video_paintover_burst_frames', 'use_paint_over_quality', 'video_lossless_still',
		'manual_resolution', 'manual_width', 'manual_height',
		'encoder', 'scaleLocallyManual', 'use_browser_cursors', 'rate_control_mode',
		'video_bitrate', 'force_aligned_resolution', 'scaling_dpi'
	];
	/**
	 * The localStorage key a setting is stored under: the app prefix, a
	 * `_display2` suffix for keys in `PER_DISPLAY_SETTINGS` on the second
	 * display, and the screen for keys kept per screen (lib/screen-scaling.ts).
	 */
	const storageKeyFor = (key: string): string => {
		const prefixedKey = `${storageAppName}_${key}`;
		return screenScopedKey(key, (storageDisplayId !== 'primary' && PER_DISPLAY_SETTINGS.includes(key))
			? `${prefixedKey}_${storageDisplayId}` : prefixedKey);
	};
	// A tab that holds nothing gets its picks back (lib/held-settings.ts).
	restoreHeldPicks(storageKeyFor, storageAppName);

	const getIntParam = <D extends number | null>(key: string, default_value: D): number | D => {
		const prefixedKey = storageKeyFor(key);
		const value = window.localStorage.getItem(prefixedKey);
		return (value === null || value === undefined) ? default_value : Number.parseInt(value);
	};
	/** Like getIntParam but keeps fractions: range-bounded settings can be floats. */
	const getFloatParam = <D>(key: string, default_value: D): number | D => {
		const prefixedKey = storageKeyFor(key);
		const value = window.localStorage.getItem(prefixedKey);
		const parsed = Number.parseFloat(value ?? '');
		return (value === null || value === undefined || Number.isNaN(parsed)) ? default_value : parsed;
	};
	const setIntParam = (key: string, value: number | null): void => {
		const prefixedKey = storageKeyFor(key);
		if (value === null || value === undefined) {
				window.localStorage.removeItem(prefixedKey);
		} else {
				storeItem(prefixedKey, value.toString());
		}
	};
	const getBoolParam = <D>(key: string, default_value: D): boolean | D => {
		const prefixedKey = storageKeyFor(key);
		const v = window.localStorage.getItem(prefixedKey);
		if (v === null) {
				return default_value;
		}
		return v.toString().toLowerCase() === 'true';
	};
	const setBoolParam = (key: string, value: boolean | string | null | undefined): void => {
		const prefixedKey = storageKeyFor(key);
		if (value === null || value === undefined) {
				window.localStorage.removeItem(prefixedKey);
		} else {
				storeItem(prefixedKey, value.toString());
		}
	};
	const getStringParam = <D>(key: string, default_value: D): string | D => {
		const prefixedKey = storageKeyFor(key);
		const value = window.localStorage.getItem(prefixedKey);
		return (value === null || value === undefined) ? default_value : value;
	};
	const setStringParam = (key: string, value: string | number | null | undefined): void => {
		const prefixedKey = storageKeyFor(key);
		if (value === null || value === undefined) {
				window.localStorage.removeItem(prefixedKey);
		} else {
				storeItem(prefixedKey, value.toString());
		}
	};

	/** Prefixes a log line with the wall-clock time. */
	var applyTimestamp = (msg: string): string => {
		var now = new Date();
		var ts = now.getHours() + ":" + now.getMinutes() + ":" + now.getSeconds();
		return "[" + ts + "]" + " " + msg;
	}

	/** Rounds a dimension down to the encoder alignment: 2 (YUV 4:2:0 chroma), or 16 when forced. */
	const alignResolution = (num: number): number => {
		const alignment = force_aligned_resolution ? 16 : 2;
		return Math.floor(num / alignment) * alignment;
	};

	/**
	 * Applies the effective cursor-rendering setting: the user preference, or
	 * browser cursors forced on when this page is a secondary display or the
	 * primary while a secondary is connected, since the server-drawn overlay
	 * tracks only one capture region. The dashboard is told the value in
	 * force, so its toggle reflects the override.
	 */
	function applyEffectiveCursorSetting(): void {
		const userPreference = useBrowserCursors;
		const isDisplay2 = storageDisplayId !== 'primary';
		const isMultiMonitorActive = (isDisplay2 || isSecondaryDisplayConnected);
		const finalSetting = isMultiMonitorActive ? true : userPreference;
		if (input && typeof input.setUseBrowserCursors === 'function') {
			console.log(`Applying effective cursor setting. Multi-monitor: ${isMultiMonitorActive}, User Pref: ${userPreference}, Final: ${finalSetting}`);
			void input.setUseBrowserCursors(finalSetting);
		}
		try {
			window.postMessage({ type: 'effectiveCursorState', value: finalSetting }, window.location.origin);
		} catch (e) { /* postMessage unavailable */ }
	}

	/** How far the trackpad moves the pointer: the dashboards' pick, persisted here. */
	let trackpadSpeed = 1;
	/** Applies the trackpad speed to the input handler. */
	function applyTrackpadSpeed(): void {
		if (input && typeof input.setTrackpadSpeed === 'function') {
			input.setTrackpadSpeed(trackpadSpeed);
		}
	}

	/** Whether a one-finger drag in direct touch scrolls: the dashboards' toggle, persisted here. */
	let touchScroll = false;
	/** Whether pads play a game's rumble: the dashboards' toggle, persisted here. */
	let gamepadRumble = true;
	/** Applies the rumble toggle to the input handler. */
	function applyGamepadRumble(): void {
		if (input && typeof input.setGamepadRumble === 'function') {
			input.setGamepadRumble(gamepadRumble);
		}
	}

	/** Whether the client keeps its own chords rather than passing them on. */
	let keyboardShortcuts = true;
	let printJobs: PrintJobs | null = null;
	/** Applies the chord setting to the input handler. */
	function applyKeyboardShortcuts(): void {
		if (input && typeof input.setShortcutsEnabled === 'function') {
			input.setShortcutsEnabled(keyboardShortcuts);
		}
	}

	/** The input handler's on/off settings: raw pointer motion is seeded from its stored pick on connect. */
	const inputToggles = createInputToggles({
		handler: () => input,
		readStored: (key: string): string | null => getStringParam(key, null),
		store: (key: string, value: boolean | string): void => { if (typeof value === 'boolean') setBoolParam(key, value); else setStringParam(key, value); },
	});

	/** The client's media keys, held for the session's player (`lib/media-keys.ts`). */
	const mediaKeys = createMediaKeys({
		send: (message: string): void => { webrtc?.sendDataChannelMessage(message); },
		readStored: (key: string): string | null => getStringParam(key, null),
		store: setBoolParam,
		turned: (): void => { mediaPlayer.ask(); },
	});

	/** The session's media player, for the dashboards and the media keys (lib/media-player.ts). */
	/** The agents at work on the desktop, for the dashboards (lib/agents.ts). */
	const agents = createAgents((message: string): void => { webrtc?.sendDataChannelMessage(message); });
	const mediaPlayer = createMediaPlayer({
		send: (message: string): void => { webrtc?.sendDataChannelMessage(message); },
		readStored: (key: string): string | null => getStringParam(key, null),
		store: setBoolParam,
		changed: mediaKeys.follow,
		keysOn: mediaKeys.on,
	});

	/** Whether the server has said the page's role, which it does after its settings: a token's is not in the URL. */
	let roleTold = false;
	/** The client's MIDI devices, handed to the session (lib/midi.ts). */
	const midi = createMidi({
		plays: (): boolean => roleTold && storageDisplayId === 'primary' && !isSharedMode && clientRole !== CLIENT_VIEWER && !fatalConnectionHalt,
		send: (message: string): void => { webrtc?.sendDataChannelMessage(message); },
		readStored: (key: string): string | null => getStringParam(key, null),
		store: setBoolParam,
		changed: (): void => { window.postMessage({ type: 'pipelineStatusUpdate', midi: midi.held() }, window.location.origin); },
	});

	/**
	 * The `use_css_scaling` the deployment implies, off the shared ladder: a
	 * locked or operator value, else the client's explicit pick, else CSS
	 * scaling whenever a resolution is configured (the sanitized payload has
	 * just published the server's manual mode and width on `window`). Resolved
	 * here rather than left to a settings panel, which a dashboard may mount
	 * only when it is opened; until then the session would stream pixel-perfect
	 * against a configuration that says otherwise, on every load.
	 * @param serverSettings The `server_settings` payload.
	 * @returns
	 */
	function resolvedCssScaling(serverSettings: Record<string, ServerSettingEntry>): boolean {
		const key = storageKeyFor('useCssScaling');
		const explicit = window.localStorage.getItem(`${key}_explicit_choice`) === 'true';
		const hidpi = resolveSpec(HIDPI_SPEC, serverSettings,
			{ manualActive: !!window.manual_resolution || window.manual_width! > 0 },
			(): string | null => (explicit ? window.localStorage.getItem(key) : null));
		return HIDPI_SPEC.toServer(hidpi) === true;
	}

	/** Hides the play button, which gives the keyboard it had to the stream. */
	function hidePlayButton(): void {
		if (!playButtonElement) return;
		if (document.activeElement === playButtonElement) document.getElementById('overlayInput')?.focus({ preventScroll: true });
		playButtonElement.classList.add('hidden');
	}

	/**
	 * Starts playback after the user's gesture and takes the wake lock. A video
	 * with no picture yet asks for a key frame (`START_VIDEO`), since WebKit
	 * requests none for a player that starts mid-stream, and the resume
	 * watchdog, which stands down while the button waits, is armed again.
	 */
	function playStream(): void {
		showStart = false;
		hidePlayButton();
		webrtc!.playStream();
		if (videoElement && videoElement.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) {
			try { webrtc!.sendDataChannelMessage('START_VIDEO'); } catch (_) {}
		}
		armResumeWatchdog();
		void requestWakeLock();
	}

	/** Keeps the screen awake while streaming; a no-op when held or where the API is absent. */
	const requestWakeLock = async (): Promise<void> => {
		if (wakeLockSentinel !== null || fatalConnectionHalt) return;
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

	/** Releases the wake lock if held. */
	const releaseWakeLock = async (): Promise<void> => {
		if (wakeLockSentinel !== null) {
			await wakeLockSentinel.release();
			wakeLockSentinel = null;
		}
	};

	let hiddenVideoPauseTimer: number | null = null;
	let videoPausedForHiddenTab = false;
	/** The first frame after a hidden tab's pause (lib/resumed-frame.ts). */
	const resumedFrame = createResumedFrame();
	/** Whether the server asked this connection's page for its tab's visibility (`page_visibility`). */
	let pageVisibilityWanted = false;
	/**
	 * Tells the server whether this page's tab shows, once it asked: when its
	 * display's owner stays hidden, a visible page beside it owns the display.
	 * The hide goes at once too; the server waits out a reloading page's.
	 */
	const reportPageVisibility = (): void => {
		if (!pageVisibilityWanted || !webrtc) return;
		try { webrtc.sendDataChannelMessage(document.hidden ? 'PAGE_HIDDEN' : 'PAGE_SHOWN'); } catch (_) {}
	};
	/** Watches the connected path for a silence that means it died (lib/path-silence.ts). */
	let pathWatch: number | null = null;
	/** How soon the server answers a request while the network is up. */
	const PATH_ANSWER_MS = 1500;

	/** Ends the path's watch. */
	function clearPathWatch(): void {
		if (pathWatch !== null) clearInterval(pathWatch);
		pathWatch = null;
	}

	/**
	 * Replaces the session where its path falls silent while the server answers
	 * a request at once: the network is up and the path is not. Where the
	 * request takes long or fails, the network is cut as well and the path may
	 * come back with it, which `onconnectionstatechange` waits for.
	 */
	function watchPath(): void {
		clearPathWatch();
		const pc = webrtc?.peerConnection;
		if (!pc) return;
		const silence = createPathSilence();
		const heard = async (): Promise<number> => {
			try {
				return packetsHeard(await pc.getStats());
			} catch (_) {
				return Number.NaN;
			}
		};
		let busy = false;
		/** The count the network was found cut at, which is asked about once. */
		let cutAt = Number.NaN;
		const watch = setInterval(async (): Promise<void> => {
			if (busy) return;
			if (document.hidden) {
				silence.reset();
				return;
			}
			busy = true;
			const packets = await heard();
			if (silence.look(packets, performance.now()) && packets !== cutAt) {
				const asked = performance.now();
				const tag = await entryPageTag(sessionAuthHeaders());
				if (tag === null || performance.now() - asked > PATH_ANSWER_MS) cutAt = packets;
				else if (await heard() === packets && pathWatch === watch && webrtc?.peerConnection === pc
						&& webrtc.signaling.state === 'connected' && !fatalConnectionHalt && !window.__selkiesModeSwitching) {
					clearPathWatch();
					console.warn('[webrtc] the path fell silent while the server answers; reconnecting in place.');
					webrtc.signaling.reconnect();
				}
			}
			busy = false;
		}, PATH_LOOK_MS);
		pathWatch = watch;
	}

	let resumeWatchdogTimer: number | null = null;
	let resumeWatchdogAttempts = 0;
	const RESUME_WATCHDOG_MS = 3000;
	const RESUME_WATCHDOG_MAX_ATTEMPTS = 3;
	/**
	 * The watchdog's step on a connection that healed from `disconnected`, which
	 * gets one resend: what the server numbered while the path was cut can lie
	 * so far ahead that this browser never takes the video again, however many
	 * key frames follow, and only a new session brings the picture back. Video
	 * packets it does take after the resend are a key frame on a slow path,
	 * which keeps the usual steps.
	 */
	const HEALED_WATCHDOG_MS = 1500;
	/** The video packets the healed connection had taken as the resend went out. */
	let packetsAtResend: Promise<number> = Promise.resolve(Number.NaN);

	/** Cancels the resume watchdog. */
	function clearResumeWatchdog(): void {
		if (resumeWatchdogTimer !== null) {
			clearTimeout(resumeWatchdogTimer);
			resumeWatchdogTimer = null;
		}
		resumeWatchdogAttempts = 0;
	}

	/**
	 * Verifies that frames follow a START_VIDEO or a connect. The resume is one
	 * message on a data channel that can close at that very moment, and a lost
	 * one is answered with nothing: the peer would stay subscribed to a feed
	 * nobody encodes. A player can also miss a session's only key frame (WebKit's
	 * GStreamer player sometimes never prerolls on it), and a still screen sends
	 * no other: the resend's IDR is one. The element's playback clock is the
	 * signal WebRTC has, so the check is whether it advanced past the mark taken
	 * here with a picture to show: WebKit's player runs its clock with none.
	 * @param healed Whether the connection just healed (HEALED_WATCHDOG_MS).
	 */
	function armResumeWatchdog(healed = false): void {
		if (resumeWatchdogTimer !== null) clearTimeout(resumeWatchdogTimer);
		const mark = videoElement ? videoElement.currentTime : 0;
		resumeWatchdogTimer = setTimeout((): void => checkResumed(mark, healed), healed ? HEALED_WATCHDOG_MS : RESUME_WATCHDOG_MS);
	}

	/** The video packets the page's connection has taken so far, NaN where it cannot say. */
	async function videoPackets(): Promise<number> {
		try {
			return videoPacketsReceived(await webrtc!.peerConnection!.getStats());
		} catch (_) {
			return Number.NaN;
		}
	}

	/**
	 * Replaces a healed connection that took no video packet since the resend;
	 * one that did goes on with the watchdog's usual steps.
	 */
	async function replaceUnlessArriving(): Promise<void> {
		const pc = webrtc?.peerConnection;
		if (!pc) return;
		const arriving = await videoPackets() > await packetsAtResend;
		if (webrtc?.peerConnection !== pc || resumeWatchdogTimer !== null) return;
		if (arriving) {
			resumeWatchdogAttempts = 1;
			armResumeWatchdog();
		} else {
			replaceFrozenSession();
		}
	}

	/** Reconnects in place, unless a fatal verdict or a mode switch forbids it. */
	function replaceFrozenSession(): void {
		resumeWatchdogAttempts = 0;
		if (!webrtc || fatalConnectionHalt) return;
		if (typeof window !== 'undefined' && window.__selkiesModeSwitching) return;
		console.warn('[webrtc] no video after connecting or resuming; reconnecting in place.');
		webrtc.signaling.reconnect();
	}

	/**
	 * Watchdog tick: resends START_VIDEO while the playback clock has not moved
	 * past `mark`, up to RESUME_WATCHDOG_MAX_ATTEMPTS (once on a connection
	 * that healed and takes no video), then replaces the session. A tab
	 * hidden again stands the watchdog down, the visibility path owning that
	 * state, and so does a stream the server declined, which no resend brings
	 * back, a machine whose picture is away (`followMachineTrouble` arms it once
	 * that is back), a play button waiting on the user's gesture, or video the page
	 * has off (its `video_on_start` setting, or the user's toggle). Each attempt
	 * also replays the element, since one the browser paused while the tab was
	 * away plays nothing however much RTP arrives.
	 * @param mark Playback time when the watchdog was armed.
	 * @param healed Whether it was armed on a connection that healed.
	 */
	function checkResumed(mark: number, healed: boolean): void {
		resumeWatchdogTimer = null;
		if (document.hidden || !webrtc || videoDeclined || machineTrouble || showStart || !isVideoPipelineActive) {
			resumeWatchdogAttempts = 0;
			return;
		}
		if (videoElement && videoElement.currentTime > mark
				&& videoElement.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA) {
			resumeWatchdogAttempts = 0;
			return;
		}
		if (videoElement && videoElement.paused) videoElement.play().catch((): void => {});
		resumeWatchdogAttempts++;
		const maxAttempts = healed ? 1 : RESUME_WATCHDOG_MAX_ATTEMPTS;
		if (resumeWatchdogAttempts <= maxAttempts) {
			console.warn(`No video after connecting or resuming; resend attempt ${resumeWatchdogAttempts}/${maxAttempts}.`);
			try { webrtc.sendDataChannelMessage('START_VIDEO'); } catch (_) {}
			if (healed) packetsAtResend = videoPackets();
			armResumeWatchdog(healed);
			return;
		}
		if (healed) void replaceUnlessArriving();
		else replaceFrozenSession();
	}

	/**
	 * Pauses this peer's video feed for a hidden tab, whose show resumes it. A
	 * feed the user stopped from the dashboard is left alone, so that no show
	 * resurrects it. Also run for a session that starts while the tab is hidden
	 * (a reload or a reconnect in a background tab), which no visibilitychange
	 * reaches.
	 */
	const pauseVideoForHiddenTab = (): void => {
		if (!webrtc || !isVideoPipelineActive) return;
		videoPausedForHiddenTab = true;
		resumedFrame.paused();
		try { webrtc.sendDataChannelMessage('STOP_VIDEO'); } catch (_) {}
		console.log("Tab hidden: sent STOP_VIDEO to pause this peer's feed.");
	};

	/**
	 * Pauses this peer's video feed while the tab is hidden and resumes it on
	 * show, re-acquiring the wake lock the browser dropped.
	 *
	 * A hidden tab's rendering is throttled anyway, so its encode and bandwidth
	 * are waste. STOP_VIDEO and START_VIDEO gate only this peer's RTP sender,
	 * and the shared capture stops once every consumer is paused, so viewer
	 * pages send them too. The pause is deferred because a navigating document
	 * reports hidden just before it unloads and timers never fire in an
	 * unloading document, so only a genuine tab-hide sends it. Recovery on
	 * resume is the server's IDR (plus PLI); the client sends no keyframe
	 * requests, and the resume watchdog verifies frames follow.
	 */
	async function handleVisibilityChange(): Promise<void> {
		reportPageVisibility();
		if (document.hidden) {
			clearResumeWatchdog();
			if (hiddenVideoPauseTimer === null) {
				hiddenVideoPauseTimer = setTimeout((): void => {
					hiddenVideoPauseTimer = null;
					if (document.hidden && !videoPausedForHiddenTab) pauseVideoForHiddenTab();
				}, 250);
			}
			return;
		}
		if (hiddenVideoPauseTimer !== null) {
			clearTimeout(hiddenVideoPauseTimer);
			hiddenVideoPauseTimer = null;
		}
		if (videoPausedForHiddenTab) {
			videoPausedForHiddenTab = false;
			resumedFrame.resumed();
			resumedFrame.watch(videoElement);
			if (webrtc) {
				try { webrtc.sendDataChannelMessage('START_VIDEO'); } catch (_) {}
			}
			console.log("Tab visible: sent START_VIDEO to resume this peer's feed.");
			armResumeWatchdog();
		} else if (videoElement && videoElement.paused) {
			// The browser can have paused the element itself while the tab was away.
			videoElement.play().catch((): void => {});
		}
		if (wakeLockSentinel === null) {
			await requestWakeLock();
		}
	}

	/** The most recent output routing attempt. */
	let outputDeviceAttempt = 0;

	/**
	 * Routes audio to the preferred output device: the `video` element carries
	 * the bundled audio track, so `setSinkId` on it moves the audio sink. A
	 * switch can finish after a newer choice, which is applied again then.
	 */
	async function applyOutputDevice(): Promise<void> {
		const attempt = ++outputDeviceAttempt;
		const device = preferredOutputDeviceId;
		const video = videoElement;
		if (!device || !video) return;
		if (!('setSinkId' in HTMLMediaElement.prototype) || typeof video.setSinkId !== 'function') {
			console.warn('setSinkId not supported; cannot select audio output device.');
			return;
		}
		try {
			await video.setSinkId(device === 'default' ? '' : device);
			if (videoElement === video && preferredOutputDeviceId && preferredOutputDeviceId !== device) await applyOutputDevice();
			else if (videoElement === video && preferredOutputDeviceId === device && attempt === outputDeviceAttempt) console.log(`Playback output set to device: ${device}`);
		} catch (err) {
			if (videoElement === video && preferredOutputDeviceId === device && attempt === outputDeviceAttempt) console.error(`Failed to set audio output device: ${String(errorName(err))}, ${String(messageOf(err))}`);
		}
	}

	/** The codec this page's answer declined, of which the server then sends it no video; the notice stays over later statuses. */
	let videoDeclined: string | null = null;
	/** What keeps the picture of the machine this session shows away (`machineTroubleOf`). */
	let machineTrouble: string | null = null;
	/** Whether the server takes this page's input, which `mk_access` says in secure mode. */
	let inputTaken = true;

	/** Asks for another connection to a machine that refused; the settings that follow say how it went. */
	function connectMachineAgain(): void {
		webrtc?.sendDataChannelMessage('vnc');
	}

	/**
	 * Takes what a settings payload says of the machine, over its last picture too.
	 * @param trouble What `machineTroubleOf` read.
	 */
	function followMachineTrouble(trouble: string | null): void {
		const was = machineTrouble;
		machineTrouble = trouble;
		if (trouble || was) updateStatusDisplay();
		if (was && !trouble) armResumeWatchdog();
	}

	/**
	 * Shows the sentence-cased status (the internal value stays lower-case for
	 * comparisons); once connected, hides it and shows the play button if
	 * playback still needs a gesture, unless a machine's picture is away or the
	 * page was told its video is declined, whose notices stay. The button takes
	 * the keyboard from the stream, which has no picture yet, as Tab does not
	 * reach it from there.
	 */
	function updateStatusDisplay(): void {
		if (statusDisplayElement && machineTrouble && status == 'connected') {
			const mayAsk = inputTaken && !isSharedMode && clientRole !== CLIENT_VIEWER;
			showMachineTrouble(statusDisplayElement, machineTrouble, mayAsk ? connectMachineAgain : null);
		} else if (statusDisplayElement && videoDeclined) {
			statusDisplayElement.textContent = `Error: This session streams ${displayLabel(videoDeclined)} video, which this browser cannot decode.`;
			statusDisplayElement.classList.remove('hidden');
		} else if (statusDisplayElement) {
			statusDisplayElement.textContent = status ? status.charAt(0).toUpperCase() + status.slice(1) : status;
			if (status == 'connected') {
				statusDisplayElement.classList.add("hidden");
				if (playButtonElement && showStart) {
					playButtonElement.classList.remove('hidden');
					const active = document.activeElement;
					if (!active || active === document.body || active.id === 'overlayInput') playButtonElement.focus({ preventScroll: true });
				}
			}
		}
	}

	/**
	 * Picks the video's `image-rendering`: pixelated with anti-aliasing off or
	 * when the video is genuinely 1:1 with its box in device pixels (within
	 * 0.5 px, matching `streamFillsBox`), `auto` (smoothed) when scaled.
	 * Allowing a larger tolerance here causes Chromium's nearest-neighbor
	 * scaling to duplicate or drop rows/columns across a few-pixel alignment
	 * gap. Only Chromium takes it: its compositor resamples a smoothed video
	 * every frame, which costs a software compositor a frame of latency, while
	 * Firefox's draws a nearest-sampled video slower than a smoothed one.
	 */
	function updateVideoImageRendering(): void{
		if (!videoElement) return;

		if (!antiAliasingEnabled) {
			if (videoElement.style.imageRendering !== 'pixelated') {
				videoElement.style.imageRendering = 'pixelated';
			}
			return;
		}
		const dpr = window.devicePixelRatio || 1;
		const box = videoElement.getBoundingClientRect();
		const isOneToOne = isChromium
			&& streamFillsBox(videoElement.videoWidth, videoElement.videoHeight, box.width, box.height, dpr);
		if (isOneToOne) {
			if (videoElement.style.imageRendering !== 'pixelated') {
				console.log("Setting video rendering to 'pixelated' for sharp display.");
				videoElement.style.imageRendering = 'pixelated';
			}
		} else {
			if (videoElement.style.imageRendering !== 'auto') {
				console.log("Setting video rendering to 'auto' for smooth upscaling.");
				videoElement.style.imageRendering = 'auto';
			}
		}
	};

	/**
	 * Applies the server's settings payload to the runtime and reconciles the
	 * user's stored overrides against it.
	 *
	 * Every value is applied to `window[key]`; only a genuine user override is
	 * persisted. A server value with no stored override is not written to
	 * localStorage, so a later server-side change can still be re-pushed, and a
	 * locked value is never written into the user's key, where it would
	 * masquerade as their pick after an unlock. The override is read under the
	 * key the dashboard writes (HiDPI stores as `useCssScaling`), or an
	 * unlocked operator value would win forever. An unlocked operator override
	 * with no stored pick is reported back as a change, so it is applied for
	 * real: window state alone leaves runtime consumers on their defaults.
	 * Ranged settings are parsed as floats: `"0.5"` read as an int is 0, out of
	 * range, and wiped on every connect. Plain values (`audio_channels`)
	 * configure pipelines rather than preferences and stay runtime-only.
	 * @param serverSettings The payload's per-key specs.
	 * @returns Corrections the server has to be told about.
	 */
	function sanitizeAndStoreSettings(serverSettings: Record<string, ServerSettingEntry>): Record<string, unknown> {
		console.log("Sanitizing and storing settings based on server payload.");
		const changes: Record<string, unknown> = {};

		for (const key in serverSettings) {
			if (!Object.prototype.hasOwnProperty.call(serverSettings, key)) continue;
			const setting = serverSettings[key];
			const storeKey = storageKeyForServerKey(key);
			const finalKey = storageKeyFor(storeKey);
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

	/** Whether this engine's RTP receiver takes VP9 profile 1, the 4:4:4 profile. */
	function receiverTakesVp9FullColor(): boolean {
		try {
			return RTCRtpReceiver.getCapabilities('video')!.codecs.some((c: RTCRtpCodec): boolean =>
				/^video\/vp9$/i.test(c.mimeType) && /(^|;)profile-id=1(;|$)/.test(c.sdpFmtpLine || ''));
		} catch (e) {
			return false;
		}
	}

	/**
	 * Turns full color off where this engine cannot decode the codec's 4:4:4
	 * profile over RTP.
	 *
	 * Where the decoder has no 4:4:4 profile a full-color stream is not a
	 * heavier picture but no picture, so the setting is dropped rather than
	 * asked for. The receiver's own capabilities answer for VP9 (profile 1);
	 * the decoder probe answers for H.264 and H.265. Written to storage, which
	 * is what every payload and the dashboard read, so the toggle shows what
	 * the stream is.
	 */
	async function settleFullColorSupport(): Promise<void> {
		const codec = codecOfEncoder(encoder);
		if (!codecCarriesFullColor(codec) || await fullColorDecodable(codec)) return;
		if (!getBoolParam('video_fullcolor', false)) return;
		console.warn(`[Selkies] full color (4:4:4) is off: this browser decodes ${codec} 4:2:0 only over WebRTC.`);
		setBoolParam('video_fullcolor', false);
	}

	/**
	 * Whether this engine decodes the codec's 4:4:4 over WebRTC: the receiver's
	 * capabilities for VP9 (profile 1), the decoder probe for H.264 and H.265.
	 * @param codec A codec name.
	 * @returns
	 */
	async function fullColorDecodable(codec: string): Promise<boolean> {
		return codec === 'vp9' ? receiverTakesVp9FullColor() : await canDecodeFullColor(codec);
	}

	/** Whether the server holds full color: a locked `video_fullcolor`. */
	let fullColorLocked = false;

	/**
	 * Turns a full color the server announced off again where this engine
	 * cannot decode the codec's 4:4:4 over WebRTC, so the stream comes back
	 * 4:2:0 on the same codec instead of arriving as one this browser paints
	 * nothing of. A locked setting cannot be turned off and is reported once.
	 */
	async function declineUndecodableFullColor(): Promise<void> {
		if (!window.video_fullcolor || isSharedMode) return;
		const codec = codecOfEncoder(encoder);
		if (!codecCarriesFullColor(codec) || await fullColorDecodable(codec)) return;
		if (!window.video_fullcolor) return;
		if (fullColorLocked) {
			console.error(`This session streams ${codec} 4:4:4, which this browser cannot decode over WebRTC.`);
			return;
		}
		console.warn(`[Selkies] full color (4:4:4) is off: this browser decodes ${codec} 4:2:0 only over WebRTC.`);
		window.video_fullcolor = false;
		setBoolParam('video_fullcolor', false);
		handleSettingsMessage({ video_fullcolor: false }, false);
	}

	/**
	 * Whether this engine's RTP receiver lists `codec` at an SDP `profile-id`.
	 * @param codec A codec name.
	 * @param profile The profile id.
	 * @returns
	 */
	function receiverTakesProfile(codec: string, profile: number): boolean {
		const mime = new RegExp(`^video/${codec}$`, 'i');
		const fmtp = new RegExp(`(^|;)profile-id=${profile}(;|$)`);
		try {
			return RTCRtpReceiver.getCapabilities('video')!.codecs.some((c: RTCRtpCodec): boolean =>
				mime.test(c.mimeType) && fmtp.test(c.sdpFmtpLine || ''));
		} catch (e) {
			return false;
		}
	}

	/**
	 * Whether this engine decodes the codec at 10 bits over WebRTC: the
	 * receiver's capabilities where the profile is one RTP negotiates (VP9
	 * profile 2, or 3 at 4:4:4, H.265 Main 10, and H.264 High 10), the decode of
	 * a 10-bit key frame for AV1, whose main profile carries both depths, and
	 * for H.264 and H.265 4:4:4, which full color is answered the same way for.
	 * Chromium decodes WebRTC AV1 in libwebrtc's dav1d wrapper, which drops every
	 * picture deeper than 8 bits ("unhandled bit depth") whatever WebCodecs
	 * decodes, so a stream opening at 10 bits never showed a frame there.
	 * @param codec A codec name.
	 * @param fullcolor Whether the stream is 4:4:4.
	 * @returns
	 */
	async function tenBitDecodable(codec: string, fullcolor: boolean): Promise<boolean> {
		if (codec === 'av1' && isChromium) return false;
		if (codec === 'vp9') return receiverTakesProfile('vp9', fullcolor ? 3 : 2);
		if (codec === 'h265' && !fullcolor) return receiverTakesProfile('h265', 2);
		if (codec === 'h264' && !fullcolor) {
			try {
				return RTCRtpReceiver.getCapabilities('video')!.codecs.some((c: RTCRtpCodec): boolean =>
					/^video\/h264$/i.test(c.mimeType) && /profile-level-id=6e/i.test(c.sdpFmtpLine || ''));
			} catch (e) {
				return false;
			}
		}
		return await canDecodeTenBit(codec, fullcolor);
	}

	/** Whether the stream on `codec` is 4:4:4 as far as this page asked for it. */
	const streamsFullColor = (codec: string): boolean => !!window.video_fullcolor && codecCarriesFullColor(codec);

	/**
	 * Turns 10-bit off in storage where this engine cannot decode the codec at
	 * 10 bits over RTP, before the first SETTINGS payload, as
	 * `settleFullColorSupport` does for full color.
	 */
	async function settleTenBitSupport(): Promise<void> {
		const codec = codecOfEncoder(encoder);
		if (!codecCarriesTenBit(codec) || !getBoolParam('video_10bit', false)) return;
		if (await tenBitDecodable(codec, getBoolParam('video_fullcolor', false) && codecCarriesFullColor(codec))) return;
		console.warn(`[Selkies] 10-bit is off: this browser decodes ${codec} at 8 bits only over WebRTC.`);
		setBoolParam('video_10bit', false);
	}

	/** Whether the server holds 10-bit: a locked `video_10bit`. */
	let tenBitLocked = false;

	/**
	 * Turns a 10-bit the server announced off again where this engine cannot
	 * decode it over WebRTC, so the stream comes back at 8 bits on the same
	 * codec. A locked setting cannot be turned off and is reported once.
	 */
	async function declineUndecodableTenBit(): Promise<void> {
		if (!window.video_10bit || isSharedMode) return;
		const codec = codecOfEncoder(encoder);
		if (!codecCarriesTenBit(codec) || await tenBitDecodable(codec, streamsFullColor(codec))) return;
		if (!window.video_10bit) return;
		if (tenBitLocked) {
			console.error(`This session streams 10-bit ${codec}, which this browser cannot decode over WebRTC.`);
			return;
		}
		console.warn(`[Selkies] 10-bit is off: this browser decodes ${codec} at 8 bits only over WebRTC.`);
		window.video_10bit = false;
		setBoolParam('video_10bit', false);
		handleSettingsMessage({ video_10bit: false }, false);
	}

	/**
	 * This page's remote pixels per CSS pixel: its decoded buffer over the box
	 * drawing it, the ratio a neighbor scales a cross-display drag by
	 * (lib/stream-density.ts). The requested density stands in until the
	 * realized buffer catches up with it.
	 */
	function measuredDisplayScale(): number {
		const box = videoElement ? videoElement.getBoundingClientRect() : null;
		const realized = (latestDisplayLayouts || {})[storageDisplayId];
		return publishedScale({
			stream: videoElement && videoElement.videoWidth > 0
				? [videoElement.videoWidth, videoElement.videoHeight] : null,
			css: box && box.width > 0 ? [box.width, box.height] : null,
			realized: realized ? [realized.w, realized.h] : null,
			density: streamDensity(),
		});
	}

	/**
	 * The frame rate this page asks the server for: the stored choice, or the
	 * display's own refresh where that is chosen or nothing is
	 * (lib/display-refresh.ts); null asks for nothing.
	 * @returns
	 */
	function requestedStreamFramerate(): number | null {
		return requestedFramerate(window.localStorage.getItem(storageKeyFor('framerate')),
			displayRefresh ? displayRefresh.rate() : null, framerateSpan);
	}

	/**
	 * Asks the server for the rate `requestedStreamFramerate` names where it
	 * moved: the display measured or remeasured, or the server's span arrived.
	 */
	function followDisplayFramerate(): void {
		const rate = requestedStreamFramerate();
		if (rate === null || rate === framerateAsked || !persistentSettingsSent) return;
		videoFramerate = framerateAsked = rate;
		webrtc!.sendDataChannelMessage(`_arg_fps,${rate}`);
	}

	/**
	 * Sends the persisted settings as the session's initial SETTINGS payload.
	 *
	 * Every display page sends its own: the server applies a payload to the
	 * display whose channel delivered it, so a secondary configures only its
	 * stream, its resolution still riding the resize message. Per-display keys
	 * carry a `_display2` suffix and each display reads only its own variant.
	 * Manual dimensions are exact physical pixels and go raw, as on the resize
	 * path. `scaling_dpi` is always the DPI the desktop is asked for
	 * (`effectiveScalingDpi`), the value a live change sends: 96 under CSS
	 * scaling with an automatic resolution, where the stored pick divides the
	 * requested resolution instead and sent as it stands would scale the
	 * desktop a second time, else the stored pick or the DPR-derived default.
	 * It rides this first payload because without it the desktop comes up at
	 * the default DPI and the dashboard's correction a second later forces a
	 * second capture restart on every HiDPI connect.
	 */
	function sendClientPersistedSettings(): void {
		if (isSharedMode) {
			console.log("Skipping sending client persisted settings in shared mode.");
			return;
		}
		const settingsPrefix = `${storageAppName}_`;
		const settingsToSend: Record<string, unknown> = {};
		const dpr = streamDensity();
		reportedStreamDensity = dpr;

		const knownSettings = [
			'encoder', 'manual_resolution',
			'audio_bitrate', 'video_bitrate', 'enable_binary_clipboard',
			'rate_control_mode', 'video_crf', 'use_cpu', 'cpu_encode_threading', 'force_aligned_resolution',
			'video_fullcolor', 'video_10bit', 'video_streaming_mode', 'use_paint_over_quality',
			'video_lossless_still', 'video_paintover_crf', 'video_paintover_burst_frames'
		];
		const booleanSettingKeys = [
			'manual_resolution', 'enable_binary_clipboard', 'use_cpu', 'cpu_encode_threading',
			'video_fullcolor', 'video_10bit', 'video_streaming_mode', 'use_paint_over_quality',
			'video_lossless_still', 'force_aligned_resolution'
		];
		const integerSettingKeys = [
			'audio_bitrate', 'video_crf',
			'video_paintover_crf', 'video_paintover_burst_frames', 'video_bitrate'
		];

		for (const key in localStorage) {
			if (Object.hasOwnProperty.call(localStorage, key) && key.startsWith(settingsPrefix)) {
				const unprefixedKey = key.substring(settingsPrefix.length);
				let baseKey = unprefixedKey;
				const displaySuffix = /^(.*)_(display(?:[1-9]\d+|[2-9]))$/.exec(unprefixedKey);
				if (displaySuffix) {
					if (storageDisplayId !== displaySuffix[2]) continue;
					baseKey = displaySuffix[1];
				} else if (storageDisplayId !== 'primary' && PER_DISPLAY_SETTINGS.includes(unprefixedKey)) {
					continue;
				}
				if (knownSettings.includes(baseKey)) {
					// Sent only where it is a choice: the core stores every value it
					// applies, so another paint-over may be the echo of the off an older
					// dashboard derived under Turbo, and another cpu_encode_threading
					// the server's default for the encoder it ran.
					if ((baseKey === 'use_paint_over_quality' || baseKey === 'cpu_encode_threading')
						&& storedChoice(storageKeyFor, baseKey) === null) {
						continue;
					}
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

		// A stored encoder this stack cannot receive is one a previous WebSocket
		// session left: asking for it again would undo the fallback the server
		// settled when the answer declined that codec, and the page would hold a
		// stream it paints nothing of. The value stays stored for that transport.
		if (settingsToSend['encoder'] !== undefined && !canReceiveEncoder(String(settingsToSend['encoder']))) {
			console.log(`Not asking for ${settingsToSend['encoder']}: this browser receives no such WebRTC codec.`);
			delete settingsToSend['encoder'];
		}

		if (window.manualResolution && manualWidth != null && manualHeight != null) {
			settingsToSend['manual_resolution'] = true;
			settingsToSend['manual_width'] = alignResolution(manualWidth);
			settingsToSend['manual_height'] = alignResolution(manualHeight);
		}
		settingsToSend['scaling_dpi'] = effectiveScalingDpi();
		framerateAsked = requestedStreamFramerate();
		if (framerateAsked !== null) settingsToSend['framerate'] = framerateAsked;
		if (detectedKeyboardLayout) {
			settingsToSend['keyboardLayout'] = detectedKeyboardLayout;
		}
		settingsToSend['color_scheme'] = currentColorScheme();
		settingsToSend['useCssScaling'] = useCssScaling;
		settingsToSend['displayScale'] = reportedDisplayScale = measuredDisplayScale();

		try {
			const settingsJson = JSON.stringify(settingsToSend);
			// A stored H.264 may switch the display: its size first, as for a pick.
			if (settingsToSend['encoder'] !== undefined && codecOfEncoder(String(settingsToSend['encoder'])) === 'h264') followStreamCodec('h264', true);
			webrtc!.sendDataChannelMessage(`SETTINGS,${settingsJson}`);
			persistentSettingsSent = true;
			console.log('Sent initial settings to server:', settingsToSend);
		} catch (e) {
			console.error('Error constructing or sending initial settings:', e);
		}
	}

	/**
	 * Sizes and centers the video element for a manual resolution; the exact
	 * size is centered too, or a larger viewport would pin the box top-left.
	 * Exact is one stream pixel per device pixel, independent of the HiDPI
	 * flag, which a manual resolution does not read.
	 * @param targetWidth Stream width in pixels.
	 * @param targetHeight Stream height in pixels.
	 * @param scaleToFit Letterbox into the container instead of showing the exact size.
	 */
	function applyManualStyle(targetWidth: number, targetHeight: number, scaleToFit: boolean): void {
		if (targetWidth <=0 || targetHeight <=0) {
			console.log("Invalid target height or width")
			return;
		}

		const dpr = window.manualResolution ? 1 : streamDensity();
		const logicalWidth = alignResolution(targetWidth * dpr);
		const logicalHeight = alignResolution(targetHeight * dpr);
		if (logicalWidth <= 0 || logicalHeight <= 0) {
			console.log(`Aligned target dimensions ${logicalWidth}x${logicalHeight} are invalid for ${targetWidth}x${targetHeight}`);
			return;
		}
		console.log(`applyManualStyle logicalWidth: ${logicalWidth} logicalHeight: ${logicalHeight}`)
		if (videoElement!.width !== logicalWidth || videoElement!.height !== logicalHeight) {
			videoElement!.width = logicalWidth;
			videoElement!.height = logicalHeight;
			console.log(`Video Element set to: ${logicalWidth}x${logicalHeight}`);
		}
		const container = videoElement!.parentElement;
		const containerWidth = container!.clientWidth;
		const containerHeight = container!.clientHeight;
		if (scaleToFit) {
			const targetAspectRatio = logicalWidth / logicalHeight;
			const containerAspectRatio = containerWidth / containerHeight;
			let cssWidth, cssHeight;
			if (targetAspectRatio > containerAspectRatio) {
				cssWidth = containerWidth;
				cssHeight = containerWidth / targetAspectRatio;
			} else {
				cssHeight = containerHeight;
				cssWidth = containerHeight * targetAspectRatio;
			}
			const topOffset = (containerHeight - cssHeight) / 2;
			const leftOffset = (containerWidth - cssWidth) / 2;
			videoElement!.style.position = 'absolute';
			videoElement!.style.width = `${cssWidth}px`;
			videoElement!.style.height = `${cssHeight}px`;
			videoElement!.style.top = `${topOffset}px`;
			videoElement!.style.left = `${leftOffset}px`;
			videoElement!.style.objectFit = 'contain';
			console.log(`Applied manual style (Scaled): CSS ${cssWidth}x${cssHeight}, Pos ${leftOffset},${topOffset}`);
		} else {
			const pixelsPerCss = window.devicePixelRatio || 1;
			const cssWidth = logicalWidth / pixelsPerCss;
			const cssHeight = logicalHeight / pixelsPerCss;
			const topOffset = centeredOffset(containerHeight, cssHeight, pixelsPerCss);
			const leftOffset = centeredOffset(containerWidth, cssWidth, pixelsPerCss);
			videoElement!.style.position = 'absolute';
			videoElement!.style.width = `${cssWidth}px`;
			videoElement!.style.height = `${cssHeight}px`;
			videoElement!.style.top = `${topOffset}px`;
			videoElement!.style.left = `${leftOffset}px`;
			// 'fill' ignores the aspect ratio; the stream already matches the box.
			videoElement!.style.objectFit = 'fill';
			console.log(`Applied manual style (Exact): CSS ${cssWidth}x${cssHeight}, Pos ${leftOffset},${topOffset}`);
		}
		updateVideoImageRendering();
	}

	/**
	 * Publishes `streamResolutionDiverged`: whether the decoded track, whose
	 * intrinsic size is the resolution the server realized, is off the element's
	 * CSS box times the density, be it by the request's own alignment or by a
	 * mode the server chose instead. A pinned desktop always maps input through
	 * the video box so scrolling the page also moves the input origin.
	 */
	function updateStreamDivergence(): void {
		if (!videoElement) return;
		const { videoWidth, videoHeight } = videoElement;
		const box = videoElement.getBoundingClientRect();
		if (!(videoWidth > 0 && videoHeight > 0 && box.width > 0 && box.height > 0)) return;
		const dpr = window.devicePixelRatio || 1;
		const container = videoElement.parentElement?.getBoundingClientRect() ?? box;
		const margin = Math.max(container.width - box.width, container.height - box.height) * dpr;
		window.streamResolutionDiverged =
			(window.enable_resize === false && storageDisplayId === 'primary' && !isSharedMode && !window.manualResolution) ||
			margin > STREAM_FILL_TOLERANCE || !streamFillsBox(videoWidth, videoHeight, box.width, box.height, streamDensity());
	}

	/**
	 * Applies CSS box geometry for the auto-resolution `<video>` element.
	 * When a decoded frame fits within the alignment margin (0..16 device px
	 * under the container, allowing -0.5 px for fractional-DPR rounding), sizes
	 * the box to exact 1:1 physical pixels (`videoWidth / dpr` x `videoHeight / dpr`,
	 * snapped to whole device pixels and centered) rather than stretching with
	 * `object-fit: fill`, eliminating nearest-neighbor column/row duplication
	 * while keeping sharp 1:1 rendering. Frames larger than the container fall
	 * back to filling the target box (smoothed via `image-rendering: auto`)
	 * rather than overflowing and clipping edges.
	 */
	function applyAutoVideoStyle(targetWidth: number, targetHeight: number): void {
		if (!videoElement) return;
		const dpr = window.devicePixelRatio || 1;
		const container = videoElement.parentElement;
		const containerRect = container?.getBoundingClientRect();
		const containerW = containerRect && containerRect.width > 0 ? containerRect.width : targetWidth;
		const containerH = containerRect && containerRect.height > 0 ? containerRect.height : targetHeight;
		const { videoWidth, videoHeight } = videoElement;
		const auto = !isSharedMode && !window.manualResolution;
		const allowExact = auto && Math.abs(streamDensity() - dpr) <= 1e-6;
		const box = auto && (hostMonitors || (window.enable_resize === false && storageDisplayId === 'primary'))
			&& container?.parentElement && videoWidth > 0 && videoHeight > 0
			? pinnedStreamBox(container, videoWidth, videoHeight, allowExact)
			: autoStreamBox({
				streamWidth: videoWidth, streamHeight: videoHeight,
				containerWidth: containerW, containerHeight: containerH,
				targetWidth, targetHeight, dpr, allowExact,
			});
		videoElement.style.position = 'absolute';
		videoElement.style.width = `${box.width}px`;
		videoElement.style.height = `${box.height}px`;
		videoElement.style.top = `${box.top}px`;
		videoElement.style.left = `${box.left}px`;
		videoElement.style.objectFit = 'fill';
	}

	/**
	 * Sizes the video element to the window: the buffer hint in physical
	 * pixels, the on-screen box in CSS pixels (styling it with physical pixels
	 * overflows the viewport by dpr squared on HiDPI displays), and its
	 * `image-rendering` for the density. The stream the server realizes can
	 * be a few pixels off the box (a mode's cell alignment), so the browser
	 * scales every frame, a resample Chromium's software compositor pays a
	 * frame of latency for when it is smoothed.
	 * @param targetWidth Window width in CSS pixels.
	 * @param targetHeight Window height in CSS pixels.
	 */
	function resetToWindowResolution(targetWidth: number, targetHeight: number): void {
		if (!videoElement) return;

		const dpr = streamDensity();
		const logicalWidth = alignResolution(targetWidth * dpr);
		const logicalHeight = alignResolution(targetHeight * dpr);
		console.log(`resetToWinRes logicalWidth: ${logicalWidth} logicalHeight: ${logicalHeight}`)
		if (videoElement.width !== logicalWidth || videoElement.height !== logicalHeight) {
			videoElement.width = logicalWidth;
			videoElement.height = logicalHeight;
			console.log(`Video Element set to: ${logicalWidth}x${logicalHeight}`);
		}

		applyAutoVideoStyle(targetWidth, targetHeight);
		updateStreamDivergence();
		updateVideoImageRendering();
		console.log(`Resized to window resolution: ${logicalWidth}x${logicalHeight} (css ${targetWidth}x${targetHeight})`);
	}

	/**
	 * Derives the default `scaling_dpi` (lib/stream-density.ts): from the local
	 * display scaling, so remote fonts match local ones, or from a manual
	 * resolution, which is a framebuffer of its own that the local screen says
	 * nothing about. A stored pick overrides either.
	 * @returns
	 */
	function autoDeriveDpi(): number {
		return window.manualResolution
			? resolutionScalingDpi(manualWidth!, manualHeight!)
			: autoScalingDpi();
	}

	/**
	 * The DPI the desktop is asked for: 96 under CSS scaling, where the pick
	 * divides the requested resolution instead (lib/stream-density.ts).
	 *
	 * A manual resolution is the exact framebuffer either way -- a HiDPI
	 * toggle must not swing the size the operator asked for -- so there is
	 * nothing for the pick to divide there and it governs the desktop, HiDPI
	 * or not. Applying it once is not the double scaling that CSS scaling
	 * had: the request it would have divided is fixed.
	 * @returns
	 */
	function effectiveScalingDpi(): number {
		return (useCssScaling && !window.manualResolution) ? 96 : scalingDPI;
	}

	/** Sends the desktop the DPI in force. */
	function pushScalingDpi(): void {
		try { webrtc!.sendDataChannelMessage(`s,${effectiveScalingDpi()}`); } catch (_) { /* reconnect reseeds */ }
	}

	/**
	 * Re-derives `scaling_dpi` while it sits on its automatic default; a stored
	 * value is the dashboard's explicit pick and is left alone. The new value
	 * is posted as `scalingDpiFollowed` so the dashboards show it.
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
	 * matches the display the window is on. Called from the resize handler
	 * and the density watcher: an OS scaling change can surface as either,
	 * and an emulated one as neither, which only the watcher's poll sees.
	 * The video's rendering follows too, since the same stream now meets the
	 * box at another scale.
	 */
	function maybeFollowDpr(): void {
		const dpr = window.devicePixelRatio || 1;
		if (dpr === lastFollowedDpr) return;
		lastFollowedDpr = dpr;
		if (followDerivedDpi('devicePixelRatio changed')) pushScalingDpi();
		if (!isSharedMode) updateVideoImageRendering();
	}

	/**
	 * Applies the scaling picks of the screen the window moved to: the
	 * operator's `scaling_dpi`, else its stored UI-scaling pick, else the
	 * derived default, and its HiDPI choice off the shared ladder
	 * (lib/screen-scaling.ts keys both per screen). A HiDPI change goes
	 * through `setUseCssScaling`, which re-requests the stream and pushes the
	 * new DPI; a DPI change alone is pushed here. Neither is stored, since the
	 * keys now name the new screen and hold its own picks. The values in force
	 * are posted as `screenScalingChanged` for the dashboards. Viewers change
	 * nothing.
	 * @param screenId The screen the window is on now.
	 * @param previous The screen it was on.
	 */
	function followScreenScaling(screenId: string, previous: string): void {
		if (isSharedMode || clientRole === CLIENT_VIEWER) return;
		const dpr = window.devicePixelRatio || 1;
		if (dpr !== lastFollowedDpr) clearPinnedStreamFit(videoElement?.parentElement);
		const dpi = operatorScalingDpi(lastServerSettings)
			?? (getStringParam('scaling_dpi', null) !== null ? getIntParam('scaling_dpi', 96) : autoDeriveDpi());
		const css = lastServerSettings ? resolvedCssScaling(lastServerSettings) : getBoolParam('useCssScaling', false);
		lastFollowedDpr = dpr;
		console.log(`Screen changed from ${previous} to ${screenId}: scaling_dpi ${dpi}, HiDPI ${css ? 'off' : 'on'}.`);
		const dpiChanged = dpi !== scalingDPI;
		scalingDPI = dpi;
		window.postMessage({ type: 'screenScalingChanged', scaling_dpi: dpi, use_css_scaling: css }, window.location.origin);
		if (css !== useCssScaling) {
			window.postMessage({ type: 'setUseCssScaling', value: css, persist: false }, window.location.origin);
		} else if (dpiChanged) {
			followStreamDensity();
			pushScalingDpi();
			if (useCssScaling && !window.manualResolution && input) handleResizeUI();
		}
	}
	// Every path that may mean another screen asks the watch first, so the new
	// screen's scaling is in force before the stream is sized for it. Started
	// by initialize and stopped by cleanup.
	let screenWatch: ScreenWatch | null = null;

	/**
	 * The stream resolution `sendResolutionToServer` asks for `width` x `height`,
	 * with the density it multiplied them by; an automatic one is raised to the
	 * operator's floor (`floorStreamSize`).
	 * @param width
	 * @param height
	 * @returns The width, the height, and the density.
	 */
	function streamResolution(width: number, height: number): number[] {
		const dpr = window.manualResolution ? 1 : streamDensity();
		const cap = (w: number, h: number): number[] => capStreamSize(w, h, STREAM_SIDE_CAP, streamMacroblocks()).map(alignResolution);
		let [w, h] = cap(Math.floor(width * dpr + 1e-9), Math.floor(height * dpr + 1e-9));
		if (!window.manualResolution) [w, h] = cap(...floorStreamSize(w, h, resizeMinShortSide, force_aligned_resolution ? 16 : 2));
		return [w, h, dpr];
	}

	/**
	 * Takes the codec the display streams now, and requests its size again
	 * where the new codec's bound makes it another one than was asked for: a
	 * switch to H.264 shrinks a picture past its bound, a switch away gives it
	 * back. A desktop that keeps its size was never asked for one. A pick of
	 * H.264 stands until the server names it, and gives way to the codec named
	 * last where that takes longer than `H264_WAIT_MS`.
	 * @param codec A codec name.
	 * @param [picked] Whether it was picked, here or by a page beside this one, and is not the server's word of the stream.
	 */
	function followStreamCodec(codec: string, picked = false): void {
		if (!codec) return;
		if (!picked) {
			namedCodec = codec;
			if (h264Wait !== undefined && codec !== 'h264') return;
		}
		if (!picked || codec !== 'h264') {
			clearTimeout(h264Wait);
			h264Wait = undefined;
		}
		if (codec === streamCodec) return;
		if (picked && codec === 'h264') {
			h264Wait = setTimeout((): void => {
				h264Wait = undefined;
				followStreamCodec(namedCodec);
			}, H264_WAIT_MS);
		}
		streamCodec = codec;
		if (isSharedMode || !input || !requestedSize) return;
		const [width, height] = window.manualResolution
			? pickedPreset ?? [manualWidth!, manualHeight!] : input.getWindowResolution();
		if (streamResolution(width, height).slice(0, 2).join('x') === requestedSize) return;
		if (!window.manualResolution) {
			handleResizeUI();
			return;
		}
		setIntParam('manual_width', manualWidth = width);
		setIntParam('manual_height', manualHeight = height);
		sendResolutionToServer(width, height);
		applyManualStyle(width, height, scaleLocal);
	}

	/**
	 * Requests a stream resolution with the `r,WxH` message.
	 *
	 * A manual resolution is the exact framebuffer and is not multiplied by the
	 * device pixel ratio, or a HiDPI toggle would swing it between 1x and 2x;
	 * an auto resolution is CSS pixels times dpr unless CSS scaling is on. Both
	 * scaled down, both sides together, until neither exceeds STREAM_SIDE_CAP
	 * (4080), so a dpr-2 4K fullscreen never asks for a 7680-wide framebuffer
	 * and keeps its aspect ratio, and until an H.264 picture is within what a
	 * browser takes over RTP (`streamMacroblocks`); an auto resolution whose shorter side is under
	 * the operator's floor is scaled up to it the same way.
	 * @param width
	 * @param height
	 */
	function sendResolutionToServer(width: number, height: number): void {
		if (isSharedMode) {
			console.log("Skipping sending resolution in shared mode.");
			return;
		}
		const [realWidth, realHeight, dpr] = streamResolution(width, height);
		if (!window.manualResolution) {
			appliedStreamDensity = dpr;
			// A request at a density the last SETTINGS did not report: the layout
			// carries the reported scale to the other pages, so it is sent again.
			if (reportedStreamDensity > 0 && Math.abs(dpr - reportedStreamDensity) > 1e-6) {
				setTimeout((): void => sendClientPersistedSettings(), 0);
			}
		}
		const resString = requestedSize = `${realWidth}x${realHeight}`;
		console.log(`Sending resolution to server: ${resString}, Pixel Ratio Used: ${dpr}, useCssScaling: ${useCssScaling}`);
		webrtc!.sendDataChannelMessage(`r,${resString}`);
	}

	/** Follows window resizes with stream resolution requests. */
	function enableAutoResize(): void {
		window.addEventListener("resize", resizeStart);
	}

	/** Stops following window resizes. */
	function disableAutoResize(): void {
		window.removeEventListener("resize", resizeStart);
	}

	/**
	 * Manual mode detaches the auto-resize listener, but the manual style's
	 * centering offsets still depend on the container size, so they are
	 * recomputed on every window geometry change (fullscreen, resize), and on
	 * a change of the pixel ratio alone, which an exact box is sized by. It
	 * gates itself and is registered once.
	 */
	const restyleManual = (): void => {
		if (window.manualResolution && !isSharedMode
			&& manualWidth! > 0 && manualHeight! > 0 && videoElement && videoElement.parentElement) {
			applyManualStyle(manualWidth!, manualHeight!, scaleLocal);
		}
	};
	window.addEventListener('resize', restyleManual);

	/** Debounces window resizes into handleResizeUI. */
	function resizeStart(): void {
		screenWatch?.check();
		maybeFollowDpr();
		rtime = new Date();
		if (rtimeout === false) {
			rtimeout = true;
			setTimeout((): void => { resizeEnd() }, rdelta);
		}
	}

	/** Runs handleResizeUI once the resize has been quiet for `rdelta`. */
	function resizeEnd(): void {
		if (+new Date() - +rtime! < rdelta) {
			setTimeout((): void => { resizeEnd() }, rdelta);
		} else {
			rtimeout = false;
			handleResizeUI();
		}
	}

	/**
	 * Auto-mode resize: requests the window's CSS-pixel size from the server
	 * (sendResolutionToServer applies the device pixel ratio) and restyles the
	 * element onto it; shared by the debounced resize tail and the
	 * reset-to-window path.
	 *
	 * A manual preset applied while a debounce is pending is not overwritten
	 * when it fires. With `enable_resize=false`, the primary fits the decoded
	 * video locally and keeps its server resolution. Secondary displays still
	 * request their size. Requests scale both sides together to stay within
	 * the 4080 cap and the codec's bound.
	 */
	function handleResizeUI(): void {
		if (window.manualResolution) {
			return;
		}
		if (window.enable_resize === false && storageDisplayId === 'primary') {
			if (input && !isSharedMode) {
				const [width, height] = input.getWindowResolution();
				applyAutoVideoStyle(width, height);
				updateStreamDivergence();
				updateVideoImageRendering();
			}
			return;
		}
		windowResolution = input!.getWindowResolution();
		const dpr = streamDensity();
		appliedStreamDensity = dpr;
		if (input && input.setStreamDensity) input.setStreamDensity(dpr);
		windowResolution = streamCssSize(windowResolution[0], windowResolution[1]);
		sendResolutionToServer(windowResolution[0], windowResolution[1]);
		resetToWindowResolution(windowResolution[0], windowResolution[1]);
	}

	/**
	 * Re-runs the auto-resize path when the device pixel ratio changes: a
	 * window dragged to a monitor of another density, or an OS scaling change,
	 * fires no resize event, and the stream would stay at the old density
	 * until the next one. While `scaling_dpi` sits on its automatic default
	 * it is re-derived and pushed too, so the remote UI density follows the
	 * display the window is on. A matchMedia resolution query is one-shot at
	 * a given dppx, so it is re-armed after each change.
	 */
	const watchDevicePixelRatio = (): void => {
		let mql: MediaQueryList | null = null;
		// What the poll compares against: the screen watch moves lastFollowedDpr on its own.
		let seenDpr = window.devicePixelRatio || 1;
		const onDprChange = (): void => {
			seenDpr = window.devicePixelRatio || 1;
			screenWatch?.check();
			maybeFollowDpr();
			restyleManual();
			if (!window.manualResolution && !isSharedMode) { resizeStart(); }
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

	/**
	 * Restores the last session's resolution and desktop DPI on connect.
	 *
	 * The DPI goes through the server's idempotent `set_dpi` path, the same one
	 * the initial SETTINGS seed takes, so whichever lands first wins. Persisted
	 * trackpad mode asks the new channel for the pointer echo it draws from.
	 * A manual-mode secondary display reports its size on connect because a
	 * secondary lays out from what it reports; a pinned primary
	 * (`enable_resize` false) is styled to the window but keeps the server's
	 * resolution.
	 */
	function loadLastSessionSettings(): void {
		if (isSharedMode) {
			console.log("Skipping loading last session settings in shared mode.");
			return;
		}
		if (webrtc) pushScalingDpi();
		if (input) {
			input.resumePointerEcho();
			input.resumePointerLock();
		}
		if (window.manualResolution && manualWidth && manualHeight) {
			console.log(`Applying manual resolution: ${manualWidth}x${manualHeight}`);
			applyManualStyle(manualWidth, manualHeight, scaleLocal);
			// The primary has it already, but from a page of another transport it may
			// be larger than this one's codec takes.
			const [width, height] = streamResolution(manualWidth, manualHeight);
			const over = width < alignResolution(manualWidth) || height < alignResolution(manualHeight);
			if (storageDisplayId !== 'primary' || (over && window.enable_resize !== false)) {
				sendResolutionToServer(manualWidth, manualHeight);
			}
		} else {
			console.log("Applying window resolution");
			const currentWindowRes = input!.getWindowResolution();
			if (window.enable_resize !== false || storageDisplayId !== 'primary') {
				const [autoWidth, autoHeight] = streamCssSize(currentWindowRes[0], currentWindowRes[1]);
				resetToWindowResolution(autoWidth, autoHeight);
				sendResolutionToServer(autoWidth, autoHeight);
			} else {
				resetToWindowResolution(currentWindowRes[0], currentWindowRes[1]);
			}
			enableAutoResize();
		}
	}

	/** Posts `sidebarButtonStatusUpdate` with the state of every pipeline toggle. */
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
	 * Starts or stops the microphone uplink and reports the outcome to the sidebar.
	 *
	 * @param on The state asked for.
	 * @param [askedByServer] The session asked rather than the user, so a refusal latches.
	 */
	function setMicrophone(on: boolean, askedByServer: boolean = false): void {
		if (on && microphoneStarting) return;
		microphoneStarting = on;
		const attempt = ++microphoneAttempt;
		if (!on) isMicrophoneActive = false;
		webrtc!.setMicrophone(on, preferredInputDeviceId).then((started: boolean | null | undefined): void => {
			if (attempt !== microphoneAttempt) return;
			microphoneStarting = false;
			isMicrophoneActive = on && started === true;
			postSidebarButtonUpdate();
		}).catch((e: unknown): void => {
			if (attempt !== microphoneAttempt) return;
			microphoneStarting = false;
			console.error('Microphone toggle failed:', e);
			isMicrophoneActive = false;
			if (on && askedByServer && isCaptureRefusal(e)) micDemandRefused = true;
			postSidebarButtonUpdate();
		});
	}

	/**
	 * Starts the webcam uplink: the camera track rides the sendonly video
	 * transceiver the server reserved in the bundled SDP (the mirror of the
	 * microphone), so the browser's own encoder produces the H.264, VP8, VP9, H.265, or AV1 the
	 * server's virtual camera decodes, with RTP congestion control and no
	 * data-channel framing.
	 *
	 * @param [askedByServer] The session asked rather than the user, so a refusal
	 *   latches and the next demand does not ask again.
	 */
	async function startWebcamCapture(askedByServer: boolean = false): Promise<void> {
		if (isSharedMode || !webrtc || isWebcamActive || webcamBusy) {
			return;
		}
		webcamBusy = true;
		try {
			const ok = await webrtc.setWebcam(true, preferredWebcamDeviceId, { codec: webcamEncoderPreference, ...webcamSize });
			if (ok) {
				const track = webrtc.webcamTrack;
				if (track) {
					track.addEventListener('ended', (): void => {
						if (isWebcamActive) stopWebcamCapture();
					});
				}
				isWebcamActive = true;
			} else {
				isWebcamActive = false;
				// False is an engine with no getUserMedia at all; null, a stop
				// that withdrew this start, is no refusal.
				if (ok === false && askedByServer) webcamDemandRefused = true;
			}
		} catch (error) {
			console.error('Webcam capture error:', error);
			isWebcamActive = false;
			if (askedByServer && isCaptureRefusal(error)) webcamDemandRefused = true;
		} finally {
			webcamBusy = false;
		}
		postSidebarButtonUpdate();
	}

	/** Stops the webcam uplink and reports the toggle state. */
	function stopWebcamCapture(): void {
		if (webrtc) {
			webrtc.setWebcam(false).catch((): void => {});
		}
		if (isWebcamActive) {
			isWebcamActive = false;
			postSidebarButtonUpdate();
		}
	}

	/** Whether the pads' motion goes to the session: where it takes it, while this page polls gamepads. */
	function gamepadMotionWanted(): boolean {
		return serverGamepadMotion && (isSharedMode || isGamepadEnabled);
	}

	/**
	 * Applies the gamepad toggle to the manager and to motion; a shared page always polls.
	 * @returns Whether polling is on.
	 */
	function toggleGamepadConnection(): boolean {
		if (input) input.setGamepadMotion(gamepadMotionWanted());
		if (input && input.gamepadManager) {
			if (isSharedMode) {
				input.gamepadManager.enable();
				console.log("Shared mode: Gamepad control message received, ensuring its GamepadManager remains active for polling.");
				return true;
			} else {
				if (isGamepadEnabled) {
					input.gamepadManager.enable();
					console.log("Primary mode: Gamepad toggle ON. Enabling GamepadManager polling.");
					return true;
				} else {
					input.gamepadManager.disable();
					console.log("Primary mode: Gamepad toggle OFF. Disabling GamepadManager polling.");
				}
			}
		} else {
			console.warn("Client: input.gamepadManager not found in 'gamepadControl' message handler");
		}
		return false;
	}

	/**
	 * Handles a same-origin dashboard window message; the module docblock
	 * lists the types. A shared page ignores the resolution, command, and
	 * clipboard cases: a viewer never drives resolution policy, never reaches
	 * the server's command execution path, and never writes its clipboard. A
	 * primary whose size the server keeps (`enable_resize` false) ignores a
	 * manual resolution, which the server would refuse.
	 * @param event
	 */
	function handleMessage(event: Pick<MessageEvent<DashboardMessage>, 'origin' | 'data'> & Partial<Pick<MessageEvent, 'source'>>): void {
		if (event.origin !== window.location.origin) {
			console.warn("Received message from unexpected origin");
			return;
		}
		let message = event.data;
		if (inputToggles.pick(message.type, message.value) || mediaKeys.pick(message.type, message.value)
			|| mediaPlayer.pick(message.type, message.value) || mediaPlayer.control(message)
			|| agents.control(message)
			|| midi.pick(message.type, message.value)) return;
		switch(message.type) {
			case "machineButton":
				webrtc?.sendDataChannelMessage(`vm,${String(message.value)}`);
				break;
			case "switchDisplay": {
				if (isSharedMode || clientRole === 'viewer') { break; }
				const target = message.displayId;
				if (typeof target !== 'string' || !isDisplayId(target) || target === storageDisplayId) { break; }
				if (target !== 'primary' && lastServerSettings?.second_screen?.value === false) { break; }
				rememberSelectedDisplay(target);
				try {
					const url = new URL(window.location.href);
					url.searchParams.delete('display');
					if (/^#display\d+/.test(urlFragmentKeyword())) {
						const { token } = readUrlFragment();
						url.hash = token ? `token=${encodeURIComponent(token)}` : '';
					}
					window.history.replaceState(window.history.state, '', url.href);
				} catch (e) { /* history unavailable */ }
				window.location.reload();
				break;
			}
			case "statsOpen":
				streamStats.setOpen(message.open!);
				break;
			case "pagePing":
				pagePings.ask(message.id, event.source, sendPagePing);
				break;
			case "setScaleLocally":
				if (isSharedMode) { break; }
				if (typeof message.value === 'boolean') {
					scaleLocal = message.value;
					setBoolParam("scaleLocallyManual", scaleLocal);
					console.log(`Set scaleLocallyManual to ${scaleLocal} and persisted.`);
					if (window.manualResolution && manualWidth && manualHeight) {
						applyManualStyle(manualWidth, manualHeight, scaleLocal);
					}
				} else {
					console.warn("Invalid value received for setScaleLocally:", message.value);
				}
				break;
			case "resetResolutionToWindow":
				if (isSharedMode) { break; }
				console.log("Resetting to window size");
				// The flag drops first so the re-send takes the auto path (window size times dpr).
				window.manualResolution = false;
				manualHeight = manualWidth = 0;
				pickedPreset = null;
				setIntParam('manual_width', null);
				setIntParam('manual_height', null);
				setBoolParam('manual_resolution', false);
				// Before the auto path resumes: it builds its request from the
				// pick, so a re-derivation behind it would leave the stream at
				// the old one.
				followDerivedDpi('manual resolution cleared');
				enableAutoResize();
				handleResizeUI();
				pushScalingDpi();
				break;
			case "setManualResolution": {
				if (isSharedMode) { break; }
				if (window.enable_resize === false && storageDisplayId === 'primary') {
					console.log("setManualResolution ignored: the server keeps this display's size (enable_resize=false).");
					break;
				}
				const width = Number.parseInt(String(message.width), 10);
				const height = Number.parseInt(String(message.height), 10);
				if (Number.isNaN(width) || width <= 0 || Number.isNaN(height) || height <= 0) {
					console.error('Received invalid width/height for setManualResolution:', message);
					break;
				}
				console.log(`Setting manual resolution: ${width}x${height}`);
				// The flag rises before the send: a preset is exact framebuffer pixels, which the
				// auto path would multiply by dpr.
				window.manualResolution = true;
				pickedPreset = [width, height];
				manualWidth = width;
				manualHeight = height;
				setIntParam('manual_width', manualWidth);
				setIntParam('manual_height', manualHeight);
				setBoolParam('manual_resolution', true);
				disableAutoResize();
				followDerivedDpi('manual resolution set');
				sendResolutionToServer(manualWidth, manualHeight);
				// The DPI the desktop is asked for turns on whether the resolution is
				// manual and, on its automatic default, on the resolution itself, so
				// the flip carries the new answer.
				pushScalingDpi();
				applyManualStyle(manualWidth, manualHeight, scaleLocal);
				break;
			}
			case "setUseCssScaling":
				if (isSharedMode) { break; }
				if (typeof message.value === 'boolean') {
					const changed = useCssScaling !== message.value;
					useCssScaling = message.value;
					// persist === false is a server-authored value: applied, but the user's own key
					// is left alone.
					if (message.persist !== false) {
						setBoolParam('useCssScaling', useCssScaling);
					}
					console.log(`Set useCssScaling to ${useCssScaling}${message.persist === false ? '.' : ' and persisted.'}`);
					if (input && typeof input.updateCssScaling === 'function') {
						input.updateCssScaling(useCssScaling);
					}
					if (changed) {
						updateVideoImageRendering();
						if (window.manualResolution && manualWidth != null && manualHeight != null) {
							sendResolutionToServer(manualWidth, manualHeight);
							applyManualStyle(manualWidth, manualHeight, scaleLocal);
						} else if (!isSharedMode && input &&
							(window.enable_resize !== false || storageDisplayId !== 'primary')) {
							// A pinned primary keeps its resolution; secondaries stay allowed.
							const currentWindowRes = input.getWindowResolution();
							const [autoWidth, autoHeight] = streamCssSize(currentWindowRes[0], currentWindowRes[1]);
							sendResolutionToServer(autoWidth, autoHeight);
							resetToWindowResolution(autoWidth, autoHeight);
						}
						pushScalingDpi();
					}
				} else {
					console.warn("Invalid value received for setUseCssScaling:", message.value);
				}
				break;
			case "settings":
				console.log("Received settings msg from dashboard:", message.settings);
				handleSettingsMessage(withoutHeldDerived(storageKeyFor, message.settings!, message.derived ?? []), false, message.derived);
				break;
			case "command":
				if (isSharedMode) { break; }
				if (!serverCommandEnabled) {
					console.log("Command sending suppressed: server has command_enabled=false; not sending 'cmd,'.");
					break;
				}
				// A real value only, never the string "null" or "undefined".
				if (message.value !== null && message.value !== undefined) {
					const commandString = message.value;
					console.log(`Received 'command' message with value: "${commandString}"`);
					webrtc!.sendDataChannelMessage(`cmd,${commandString}`);
				} else {
					console.warn(`Received invalid command from dashboard: ${message.value}`)
				}
				break;
			case "apps":
				// The apps panel's request (`lib/app-commands.ts`), held to the same permission as a command.
				if (isSharedMode || !serverCommandEnabled) { break; }
				if (message.value && typeof message.value === 'object') {
					webrtc!.sendDataChannelMessage(`apps,${JSON.stringify(message.value)}`);
				}
				break;
			case 'pipelineControl':
				if (message.pipeline === 'microphone' && isSharedMode) {
					console.log("Shared mode: Microphone control blocked.");
					break;
				}
				if (message.pipeline === 'microphone' && webrtc && typeof webrtc.setMicrophone === 'function') {
					pipelinesToggledByUser.add('microphone');
					micDemandRefused = false;
					setMicrophone(!!message.enabled);
				} else if (message.pipeline === 'video' && isSharedMode) {
					console.log("Shared mode: Video pipelineControl blocked.");
					break;
				} else if (message.pipeline === 'video' && webrtc) {
					pipelinesToggledByUser.add('video');
					const videoOn = !!message.enabled;
					try {
						webrtc.sendDataChannelMessage(videoOn ? 'START_VIDEO' : 'STOP_VIDEO');
						isVideoPipelineActive = videoOn;
						window.postMessage({ type: 'pipelineStatusUpdate', video: videoOn }, window.location.origin);
						postSidebarButtonUpdate();
					} catch (e) {
						console.error('Video toggle failed:', e);
					}
				} else if (message.pipeline === 'audio') {
					// Audio stays negotiated: the element carrying it is muted at once,
					// and the server pauses this peer's audio sender, stopping the
					// capture once no peer receives it.
					pipelinesToggledByUser.add('audio');
					if (!videoElement) break;
					const audioOn = !!message.enabled;
					videoElement.muted = !audioOn;
					isAudioPipelineActive = audioOn;
					if (webrtc) {
						try { webrtc.sendDataChannelMessage(audioOn ? 'START_AUDIO' : 'STOP_AUDIO'); } catch (e) {
							console.error('Audio toggle failed:', e);
						}
					}
					window.postMessage({ type: 'pipelineStatusUpdate', audio: audioOn }, window.location.origin);
					postSidebarButtonUpdate();
				} else if (message.pipeline === 'webcam') {
					if (isSharedMode) {
						console.log("Shared mode: Webcam control blocked.");
						break;
					}
					pipelinesToggledByUser.add('webcam');
					webcamDemandRefused = false;
					if (message.enabled) {
						void startWebcamCapture();
					} else {
						stopWebcamCapture();
					}
				}
				break;
			case 'requestKeyframe':
				if (!isSharedMode && !isVideoPipelineActive) break;
				webrtc?.sendDataChannelMessage('REQUEST_KEYFRAME');
				break;
			case 'gamepadControl': {
				console.log(`Received gamepad control message: enabled=${message.enabled}`);
				const newGamepadState = message.enabled!;
				pipelinesToggledByUser.add('gamepad');
				if (isGamepadEnabled !== newGamepadState) {
					isGamepadEnabled = newGamepadState;
					setBoolParam('isGamepadEnabled', isGamepadEnabled);
					postSidebarButtonUpdate();
					toggleGamepadConnection()
				}
				break;
			}
			case 'clipboardUpdateFromUI':
				console.log('Received clipboardUpdateFromUI message.');
				if (isSharedMode) {
					console.log("Shared mode: Clipboard write to server blocked.");
					break;
				}
				void localClipboardSender.sendExplicit(message.text!);
				break;
			case 'printRequest':
				printDocument(message.url!);
				break;
			case 'clipboardCopySecret':
				void incomingClipboard.copySecret();
				break;
			case 'clipboardImageUpdate': {
				// Every skip surfaces a notification: a dead click reads as a bug.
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
				localClipboardSender.sendExplicit(
					message.imageBlob, message.imageBlob.type || 'image/png', notifyClipboardImageSkip
				).catch((e: Error): void => {
					console.warn('Failed to send uploaded clipboard image:', e);
					notifyClipboardImageSkip('send failed: ' + e.message, 'clipboardSkipSendFailed');
				});
				break;
			}
			case 'audioDeviceSelected':
				if (message.context === 'output' && message.deviceId) {
					preferredOutputDeviceId = message.deviceId;
					void applyOutputDevice();
				} else if (message.context === 'input' && message.deviceId) {
					preferredInputDeviceId = message.deviceId;
					if (isMicrophoneActive && webrtc && typeof webrtc.setMicrophone === 'function') {
						const attempt = ++microphoneAttempt;
						webrtc.setMicrophone(false).then((): Promise<boolean | null | undefined> | undefined => {
							if (attempt !== microphoneAttempt) return undefined;
							return webrtc!.setMicrophone(true, preferredInputDeviceId);
						}).catch((e: unknown): void => {
							if (attempt !== microphoneAttempt) return;
							console.error('Microphone device switch failed:', e);
							isMicrophoneActive = false;
							postSidebarButtonUpdate();
						});
					}
				}
				break;
			case 'requestFullscreen':
			case 'requestGamingMode': {
				// Plain fullscreen leaves the pointer and the keyboard to the browser; gaming mode
				// holds both.
				const gaming = message.type === 'requestGamingMode';
				gamingModeActive = gaming;
				if (input && gaming && typeof input.enterGamingMode === 'function') {
					input.enterGamingMode();
				} else if (input) {
					input.enterFullscreen();
				} else if (document.fullscreenElement === null) {
					// Gaming mode before the input handler exists: the browser's
					// own keyboard lock, where it has one, is all that can be asked for.
					document.documentElement.requestFullscreen(gaming ? { keyboardLock: 'browser' } : undefined)
						.catch((): void => {});
				}
				break;
			}
			case 'setSynth':
				if (input && typeof input.setSynth === 'function') {
					input.setSynth(message.value === true);
				}
				break;
			case 'showVirtualKeyboard': {
				// The stream's next touch lowers it again (lib/virtual-keyboard.ts).
				if (isSharedMode) { break; }
				showVirtualKeyboard(document.getElementById('overlayInput'));
				break;
			}
			case 'setAntiAliasing':
				if (typeof message.value === 'boolean') {
					antiAliasingEnabled = message.value;
					setBoolParam('antiAliasingEnabled', antiAliasingEnabled);
					updateVideoImageRendering();
				} else {
					console.warn("Invalid value received for setAntiAliasing:", message.value);
				}
				break;
			case 'setUseBrowserCursors':
				if (typeof message.value === 'boolean') {
					useBrowserCursors = message.value;
					setBoolParam('use_browser_cursors', message.value);
					applyEffectiveCursorSetting();
				} else {
					console.warn("Invalid value received for setUseBrowserCursors:", message.value);
				}
				break;
			case 'setTrackpadSpeed':
				if (typeof message.value === 'number' && Number.isFinite(message.value)) {
					trackpadSpeed = message.value;
					setStringParam('trackpad_speed', String(message.value));
					applyTrackpadSpeed();
				} else {
					console.warn("Invalid value received for setTrackpadSpeed:", message.value);
				}
				break;
			case 'setTouchScroll':
				if (typeof message.value === 'boolean') {
					touchScroll = message.value;
					setBoolParam(TOUCH_SCROLL_KEY, touchScroll);
					input?.setTouchScrollMode(touchScroll);
				}
				break;
			case 'setGamepadRumble':
				if (typeof message.value === 'boolean') {
					gamepadRumble = message.value;
					setBoolParam('gamepad_rumble', message.value);
					applyGamepadRumble();
				} else {
					console.warn("Invalid value received for setGamepadRumble:", message.value);
				}
				break;
			case 'touchinput:trackpad':
				if (input && typeof input.setTrackpadMode === 'function') {
					trackpadMode = true;
					setBoolParam('trackpadMode', true);
					input.setTrackpadMode(true);
				}
				break;
			case 'touchinput:touch':
				if (input && typeof input.setTrackpadMode === 'function') {
					trackpadMode = false;
					setBoolParam('trackpadMode', false);
					input.setTrackpadMode(false);
				}
				break;
			default:
				break;
		}
	}

	/**
	 * Applies a settings payload from the dashboard or the server.
	 *
	 * A server-authored payload (the locked and overridden values replayed on
	 * every connect) is applied to the runtime but never written to the user's
	 * own keys, where it would outlive the lock and masquerade as their pick;
	 * only a dashboard-authored payload persists. Settings with no dedicated
	 * data-channel opcode ride a SETTINGS passthrough the server applies through
	 * `handle_update_settings`; `displayPosition` among them moves a secondary
	 * page to another side of the primary, and the primary ignores it.
	 * @param settings Keys named as the server names them.
	 * @param [fromServer] Whether the server authored the payload.
	 * @param [derived] The names no user picked, which leave a display shared with its owner as it is.
	 */
	function handleSettingsMessage(settings: Record<string, unknown>, fromServer?: boolean, derived: readonly string[] = []): void {
		const storeInt = fromServer ? (): void => {} : setIntParam;
		const storeBool = fromServer ? (): void => {} : setBoolParam;
		const storeString = fromServer ? (): void => {} : setStringParam;
		if (!fromServer) releaseHeldSettings(storageKeyFor, Object.keys(settings));
		if (settings.webcam_encoder !== undefined) {
			const preference = String(settings.webcam_encoder);
			if (WEBCAM_ENCODER_PREFERENCES.includes(preference) && preference !== webcamEncoderPreference) {
				webcamEncoderPreference = preference;
				storeString('webcam_encoder', preference);
				if (webrtc && isWebcamActive) webrtc.setWebcamCodec(preference).catch((): void => {});
			}
		}
		if (settings.debug !== undefined) {
			debug = settings.debug === true;
			// Persisted even from the server: the reload only settles once the flag is in storage.
			setBoolParam('debug', debug);
			console.log(`Applied debug setting: ${debug}. Reloading...`);
			setTimeout((): void => { window.location.reload(); }, 700);
			return;
		}
		const passthrough: Record<string, unknown> = {};
		if (settings.video_fullcolor !== undefined) passthrough.video_fullcolor = !!settings.video_fullcolor;
		if (settings.video_10bit !== undefined) passthrough.video_10bit = !!settings.video_10bit;
		if (settings.video_streaming_mode !== undefined) passthrough.video_streaming_mode = !!settings.video_streaming_mode;
		if (settings.use_paint_over_quality !== undefined) passthrough.use_paint_over_quality = !!settings.use_paint_over_quality;
		if (settings.video_lossless_still !== undefined) passthrough.video_lossless_still = !!settings.video_lossless_still;
		if (settings.video_paintover_crf !== undefined) passthrough.video_paintover_crf = Number.parseInt(String(settings.video_paintover_crf), 10);
		if (settings.video_paintover_burst_frames !== undefined) passthrough.video_paintover_burst_frames = Number.parseInt(String(settings.video_paintover_burst_frames), 10);
		if (settings.force_aligned_resolution !== undefined) passthrough.force_aligned_resolution = !!settings.force_aligned_resolution;
		if (settings.use_cpu !== undefined) passthrough.use_cpu = !!settings.use_cpu;
		if (settings.cpu_encode_threading !== undefined) passthrough.cpu_encode_threading = !!settings.cpu_encode_threading;
		if (settings.encoder !== undefined) passthrough.encoder = settings.encoder;
	if (settings.displayPosition !== undefined) passthrough.displayPosition = settings.displayPosition;
		if (settings.video_bitrate !== undefined) {
			videoBitRate = Number.parseInt(String(settings.video_bitrate), 10);
			webrtc!.sendDataChannelMessage(`vb,${videoBitRate}`);
			storeInt('video_bitrate', videoBitRate);
			if (!fromServer) forgetCcStart(storageDisplayId);
		}
		if (settings.framerate !== undefined) {
			const followsDisplay = settings.framerate === FRAMERATE_DISPLAY;
			storeString('framerate', followsDisplay ? FRAMERATE_DISPLAY : String(Number.parseFloat(String(settings.framerate))));
			const rate = followsDisplay ? requestedStreamFramerate() : Number.parseFloat(String(settings.framerate));
			if (typeof rate === 'number' && Number.isFinite(rate)) {
				videoFramerate = framerateAsked = rate;
				webrtc!.sendDataChannelMessage(`_arg_fps,${rate}`);
			}
		}
		if (settings.audio_bitrate !== undefined) {
			audioBitRate = Number.parseInt(String(settings.audio_bitrate));
			webrtc!.sendDataChannelMessage(`ab,${audioBitRate}`);
			storeInt('audio_bitrate', audioBitRate);
		}
		if (settings.encoder !== undefined) {
			// The pipeline restart rides the passthrough; tracked here for the decode path.
			encoder = String(settings.encoder);
			storeString('encoder', encoder);
			console.log("Encoder switched to:", encoder);
		}
		if (settings.scaling_dpi !== undefined) {
			const dpi = Number.parseInt(String(settings.scaling_dpi), 10);
			if (!Number.isNaN(dpi) && dpi > 0) {
				// Not persisted: the pin belongs to the dashboard's explicit slider pick; pinning
				// every post would freeze the DPI across displays of different devicePixelRatio.
				scalingDPI = dpi;
				pushScalingDpi();
				if (useCssScaling && !window.manualResolution && !isSharedMode) {
					handleResizeUI();
				}
			}
		}
		if (settings.enable_binary_clipboard !== undefined) {
			enable_binary_clipboard = !!settings.enable_binary_clipboard;
			webrtc!.sendDataChannelMessage(`_ebc,${enable_binary_clipboard}`);
			storeBool('enable_binary_clipboard', enable_binary_clipboard);
			console.log(`Binary clipboard support ${enable_binary_clipboard ? 'enabled' : 'disabled'}`);
		}
		if (settings.keyboard_shortcuts !== undefined) {
			keyboardShortcuts = !!settings.keyboard_shortcuts;
			storeBool('keyboard_shortcuts', keyboardShortcuts);
			applyKeyboardShortcuts();
		}
		if (settings.print_auto !== undefined && printJobs) {
			printJobs.setAutomatic(settings.print_auto === true);
			storeBool('print_auto', !!settings.print_auto);
		}
		if (settings.clipboard_seamless !== undefined) {
			clipboard_seamless = !!settings.clipboard_seamless;
			storeBool('clipboard_seamless', clipboard_seamless);
		}
		if (settings.clipboard_in_enabled !== undefined) {
			storeBool('clipboard_in_enabled', !!settings.clipboard_in_enabled);
			clipboard_in_enabled = clipboardDirectionOpen(lastServerSettings, 'in', String(!!settings.clipboard_in_enabled));
		}
		if (settings.clipboard_out_enabled !== undefined) {
			storeBool('clipboard_out_enabled', !!settings.clipboard_out_enabled);
			clipboard_out_enabled = clipboardDirectionOpen(lastServerSettings, 'out', String(!!settings.clipboard_out_enabled));
		}
		if (settings.use_css_scaling !== undefined) {
			// Routed through the dashboard toggle's flow so the value reaches every layer.
			handleMessage({
				origin: window.location.origin,
				data: { type: 'setUseCssScaling', value: !!settings.use_css_scaling, persist: !fromServer },
			});
		}
		if (settings.use_browser_cursors !== undefined) {
			// Never persisted: only the setUseBrowserCursors message persists.
			useBrowserCursors = !!settings.use_browser_cursors;
			applyEffectiveCursorSetting();
		}
		// Never persisted: only a dashboard pick persists a toggle.
		inputToggles.push(settings);
		mediaKeys.push(settings);
		mediaPlayer.push(settings);
		midi.push(settings);
		if (settings.rate_control_mode !== undefined) {
			rateControlMode = String(settings.rate_control_mode);
			webrtc!.sendDataChannelMessage(`_rc,${rateControlMode}`);
			sendRespectiveRCvalue(rateControlMode);
			storeString('rate_control_mode', rateControlMode);
			console.log(`Rate control mode set to ${rateControlMode}`);
		}
		if (settings.video_crf !== undefined) {
			crf = Number.parseInt(String(settings.video_crf), 10);
			webrtc!.sendDataChannelMessage(`_crf,${crf}`);
			storeInt('video_crf', crf);
			console.log(`Video CRF set to ${crf}`);
		}
		if (settings.force_aligned_resolution !== undefined) {
			force_aligned_resolution = !!settings.force_aligned_resolution;
			storeBool('force_aligned_resolution', force_aligned_resolution);
		}
		// A pick also rides the SETTINGS, the live verbs' values with it, marked
		// as the user's: a page beside the display's owner changes it by that.
		if (!fromServer) {
			const picked = Object.keys(settings).filter((key: string): boolean => DISPLAY_SETTINGS.includes(key) && !derived.includes(key));
			const live: Record<string, unknown> = { framerate: videoFramerate, video_bitrate: videoBitRate, audio_bitrate: audioBitRate,
				video_crf: crf, rate_control_mode: rateControlMode };
			for (const key of picked) {
				if (passthrough[key] === undefined && live[key] !== undefined) passthrough[key] = live[key];
			}
			if (picked.length > 0) passthrough.picked = picked;
		}
		// The server takes the two in turn, and restarts the capture for the encoder:
		// the size H.264 may have goes ahead of it, the whole one of another behind.
		const codec = settings.encoder !== undefined ? codecOfEncoder(encoder) : '';
		if (codec === 'h264') followStreamCodec(codec, true);
		if (Object.keys(passthrough).length > 0) {
			webrtc!.sendDataChannelMessage(`SETTINGS,${JSON.stringify(passthrough)}`);
		}
		if (codec && codec !== 'h264') followStreamCodec(codec, true);
		if (settings.force_aligned_resolution !== undefined && !isSharedMode) {
			// Sent after SETTINGS updates the server's alignment flag, so turning
			// 16-pixel alignment off does not get snapped back to 16 by the old flag.
			if (window.manualResolution && manualWidth != null && manualHeight != null) {
				sendResolutionToServer(manualWidth, manualHeight);
				applyManualStyle(manualWidth, manualHeight, scaleLocal);
			} else if (input && (window.enable_resize !== false || storageDisplayId !== 'primary')) {
				const currentWindowRes = input.getWindowResolution();
				const [autoWidth, autoHeight] = streamCssSize(currentWindowRes[0], currentWindowRes[1]);
				sendResolutionToServer(autoWidth, autoHeight);
				resetToWindowResolution(autoWidth, autoHeight);
			}
		}
	}

	/**
	 * Takes what this page's display streams with (`display_settings`), which
	 * the server sends a page joining a display beside its owner, and the pages
	 * of a display another one's pick changed: held for the tab, taken as what
	 * this page asks for, and shown in the dashboards.
	 * @param values
	 */
	function followDisplaySettings(values: Record<string, unknown>): void {
		if (isSharedMode) return;
		const changed = holdDisplaySettings(storageKeyFor, storageAppName, values,
			`${new Date().toISOString()} the settings of a display it shares`);
		if (Object.keys(changed).length === 0) return;
		console.log('[display] Streaming with what the display does:', changed);
		for (const [name, value] of Object.entries(changed)) window[name] = value;
		if (changed.encoder !== undefined) {
			encoder = String(changed.encoder);
			followStreamCodec(codecOfEncoder(encoder), true);
		}
		if (changed.video_crf !== undefined) crf = Number.parseInt(String(changed.video_crf), 10);
		if (changed.video_bitrate !== undefined) videoBitRate = Number.parseInt(String(changed.video_bitrate), 10);
		if (changed.audio_bitrate !== undefined) audioBitRate = Number.parseInt(String(changed.audio_bitrate), 10);
		if (changed.rate_control_mode !== undefined) rateControlMode = String(changed.rate_control_mode);
		const rate = Number.parseFloat(String(changed.framerate));
		if (Number.isFinite(rate)) videoFramerate = framerateAsked = rate;
		if (lastServerSettings) {
			window.postMessage({ type: 'serverSettings', payload: { ...lastServerSettings } }, window.location.origin);
		}
	}

	/** Re-sends the parameter the new rate-control mode reads: the bitrate for CBR, the CRF for CRF. */
	function sendRespectiveRCvalue(newMode: string): void {
		if (newMode === "cbr") {
			webrtc!.sendDataChannelMessage(`vb,${videoBitRate}`);
		} else if (newMode === "crf") {
			webrtc!.sendDataChannelMessage(`_crf,${crf}`);
		}
	};

	/** HTTP uploads and the drag-drop and file-picker plumbing (`lib/file-upload.ts`); shared sessions never upload. */
	const fileUploader = createFileUploader({ canUpload: (): boolean => !isSharedMode });
	const handleRequestFileUpload = fileUploader.handleRequestFileUpload;
	const handleFileInputChange = fileUploader.handleFileInputChange;
	const handleDragOver = fileUploader.handleDragOver;
	const handleDrop = fileUploader.handleDrop;
	/** The session's file dialogs answered from this page (`lib/file-dialogs.ts`). */
	const fileDialogs = createFileDialogs({ uploader: fileUploader });

	/**
	 * Reads the pixel format the received video decodes to (`webrtcDecoder`):
	 * a `VideoFrame` of the element's current picture at once, and where the
	 * page has `MediaStreamTrackProcessor`, one frame of a clone of the track,
	 * the decoder's own. Once per configuration and again at each opening of
	 * the stats, since a decoder can fall back mid-stream; a still screen
	 * delivers no frame to the track, so its read is bounded and retried on the
	 * next tick.
	 * @param key The configuration, `codec:WxH`.
	 */
	function readDecodedFrame(key: string): void {
		if (decodedFrame.reading || (decodedFrame.current && decodedFrame.key === key)) return;
		const element = webrtc && webrtc.element;
		const track = element && element.srcObject instanceof MediaStream ? element.srcObject.getVideoTracks()[0] : undefined;
		if (!element || !track || track.readyState !== 'live') return;
		if (key !== decodedFrame.key) decodedFrame = { key, track: undefined, element: undefined, current: false, reading: false };
		try {
			const frame = new VideoFrame(element);
			decodedFrame.element = frame.format;
			frame.close();
		} catch (_) { /* no picture yet, or no WebCodecs */ }
		if (typeof MediaStreamTrackProcessor !== 'function') {
			decodedFrame.current = decodedFrame.element !== undefined;
			return;
		}
		const clone = track.clone();
		const reader = new MediaStreamTrackProcessor({ track: clone }).readable.getReader();
		decodedFrame.reading = true;
		Promise.race([reader.read(), new Promise((resolve: (value: undefined) => void): number => setTimeout(resolve, 2000))]).then((got: ReadableStreamReadResult<VideoFrame> | undefined): void => {
			const frame = got && got.value;
			if (!frame) return;
			if (decodedFrame.key === key) {
				decodedFrame.track = frame.format;
				decodedFrame.current = true;
			}
			frame.close();
		}).catch((): void => {}).finally((): void => {
			decodedFrame.reading = false;
			reader.cancel().catch((): void => {});
			clone.stop();
		});
	}

	/**
	 * This page's half of the stream (`window.stream_client`) from one
	 * `getStats()` snapshot. It moves only with the stream and costs a few
	 * reads, so every tick keeps it current, shut stats included, and a
	 * dashboard opening them draws it at once. The path is the pair's kind,
	 * `relay` where either end relays and else the server's candidate type,
	 * with the protocol this page reaches its peer or its relay over. The
	 * engine is asked about the stream as negotiated, its fmtp line included:
	 * its answer for the codec's default profile says nothing of a 4:4:4
	 * profile, which no hardware decoder takes.
	 * @param stats `WebRTCClient.getConnectionStats`'s result.
	 */
	function describeClient(stats: ConnectionStats): void {
		const video: Partial<RTCInboundRtpStreamStats> = stats.reports.videoRTP || {};
		const pair: Partial<RTCIceCandidatePairStats> = stats.reports.candidatePairs[stats.reports.selectedCandidatePairId!] || {};
		const local: Partial<CandidateStats> = stats.reports.localCandidates[pair.localCandidateId!] || {};
		const remote: Partial<CandidateStats> = stats.reports.remoteCandidates[pair.remoteCandidateId!] || {};
		const codec = stats.video.codecName === 'NA' ? '' : stats.video.codecName;
		const width = stats.video.frameWidth, height = stats.video.frameHeight;
		const fmtp = (((stats.reports.codecs[video.codecId!] || {}) as Partial<CodecStats>).sdpFmtpLine || '').replace(/\s/g, '');
		const contentType = `video/${codec}${fmtp ? `;${fmtp}` : ''}`;
		const key = `${contentType}:${width}x${height}`;
		if (codec && width > 0) {
			const fps = stats.video.framesPerSecond;
			decodeCapable.ask({ type: 'webrtc', video: { contentType, width, height,
				bitrate: 8000000, framerate: fps > 0 ? fps : 60 } }, key);
			readDecodedFrame(key);
		}
		const read: Partial<typeof decodedFrame> = decodedFrame.key === key ? decodedFrame : {};
		const kind = local.candidateType === 'relay' || remote.candidateType === 'relay' ? 'relay' : remote.candidateType;
		streamStats.setClient(Object.assign({
			// The engine decodes the remote track and composites the element itself;
			// there is no sink ladder here, which is the WebSockets path's own.
			sink: '<video> element',
			codec,
			resolution: width > 0 ? `${width}x${height}` : '',
			path: kind ? `${kind} ${local.relayProtocol || local.protocol || ''}`.trim() : '',
		}, webrtcDecoder({
			implementation: video.decoderImplementation,
			powerEfficient: video.powerEfficientDecoder,
			trackFormat: read.track,
			elementFormat: read.element,
			capable: decodeCapable.efficient,
		})));
	}

	/**
	 * One sample of this page's figures for lib/stream-stats.ts, from the same
	 * `getStats()` snapshot the stat watch took: a rate is the change in a
	 * cumulative counter since the last sample, a count is counted from the
	 * opening, and the first tick after an opening only takes the baseline. A
	 * reconnect that replaced the peer connection starts its counters again
	 * from zero, so what the old one counted since the opening is carried
	 * into the baseline and its first tick only takes the rates' baseline.
	 * @param stats `WebRTCClient.getConnectionStats`'s result.
	 * @param rtt Round trip in ms.
	 * @param pc The peer connection `stats` was read from.
	 */
	function sampleStreamStats(stats: ConnectionStats, rtt: number, pc: RTCPeerConnection): void {
		const video: Partial<RTCInboundRtpStreamStats> = stats.reports.videoRTP || {};
		const audio: Partial<RTCInboundRtpStreamStats> = stats.reports.audioRTP || {};
		const now = {
			at: performance.now(),
			bytes: (video.bytesReceived || 0) + (audio.bytesReceived || 0),
			framesDecoded: video.framesDecoded || 0,
			totalDecodeTime: video.totalDecodeTime || 0,
			jitterBufferDelay: video.jitterBufferDelay || 0,
			jitterBufferEmittedCount: video.jitterBufferEmittedCount || 0,
			audioJitterBufferDelay: audio.jitterBufferDelay || 0,
			audioJitterBufferEmittedCount: audio.jitterBufferEmittedCount || 0,
			micBytes: (stats.reports.outbound.audio || {}).bytesSent || 0,
			webcamBytes: (stats.reports.outbound.video || {}).bytesSent || 0,
		};
		const counts = {
			framesDropped: video.framesDropped || 0,
			nack: video.nackCount || 0,
			pli: video.pliCount || 0,
			freezes: video.freezeCount || 0,
			received: (video.packetsReceived || 0) + (audio.packetsReceived || 0),
			lost: (video.packetsLost || 0) + (audio.packetsLost || 0),
		};
		const last = statsBaseline;
		const replaced = !!last && last.pc !== pc;
		const opened = !last ? counts : !replaced ? last.opened
			: Object.fromEntries(Object.keys(counts).map((key: string): [string, number] => [key, last.opened[key] - last.counts[key]]));
		statsBaseline = Object.assign({ pc, counts, opened }, now);
		if (!last) {
			if (!presentWatch && videoElement) {
				presentMeter.reset();
				videoNotShown = 0;
				presentWatch = watchVideo(videoElement, presentMeter,
					(frame: VideoFrameCallbackMetadata): number => (typeof frame.receiveTime === 'number' ? frame.presentationTime - frame.receiveTime : Number.NaN));
			}
			return;
		}
		streamStats.noteBytes(replaced ? now.bytes : Math.max(0, now.bytes - last.bytes));
		if (replaced) {
			presentMeter.take();
			if (presentWatch) videoNotShown += presentWatch.read().dropped;
			return;
		}
		const seconds = (now.at - last.at) / 1000;
		const per = (total: number, count: number): number => (count > 0 ? Math.round((1000 * total / count) * 100) / 100 : 0);
		const share = (part: number, whole: number): number => (whole > 0 ? Math.round((100 * part / whole) * 100) / 100 : 0);
		const kbps = (bytes: number): number => (seconds > 0 ? Math.round(bytes * 8 / 1000 / seconds) : 0);
		const lost = counts.lost - opened.lost;
		const shown = presentMeter.take();
		const onScreen = presentWatch ? presentWatch.read() : { shown: 0, dropped: 0 };
		videoNotShown += onScreen.dropped;
		const figures: StreamSample = {
			fps: presentWatch && presentWatch.reported() && seconds > 0
				? Math.round(onScreen.shown / seconds * 10) / 10 : stats.video.framesPerSecond || 0,
			rtt_ms: Math.round(rtt * 10) / 10,
			decode_ms: per(now.totalDecodeTime - last.totalDecodeTime, now.framesDecoded - last.framesDecoded),
			jitter_buffer_ms: per(now.jitterBufferDelay - last.jitterBufferDelay, now.jitterBufferEmittedCount - last.jitterBufferEmittedCount),
			audio_buffer_ms: per(now.audioJitterBufferDelay - last.audioJitterBufferDelay, now.audioJitterBufferEmittedCount - last.audioJitterBufferEmittedCount),
			packet_loss_percent: share(lost, counts.received - opened.received + lost),
			frames_dropped: counts.framesDropped - opened.framesDropped,
			frames_not_shown: videoNotShown,
			nacks: counts.nack - opened.nack,
			keyframe_requests: counts.pli - opened.pli,
			freezes: counts.freezes - opened.freezes,
		};
		if (shown.delays > 0) figures.present_ms = Math.round(shown.delaySum / shown.delays * 100) / 100;
		const mic = stats.reports.outbound.audio;
		if (mic && now.micBytes > last.micBytes) figures.mic = `Opus, ${kbps(now.micBytes - last.micBytes)} kbps`;
		const webcam = stats.reports.outbound.video;
		if (webcam && now.webcamBytes > last.webcamBytes) {
			const limited = webcam.qualityLimitationReason && webcam.qualityLimitationReason !== 'none'
				? `, limited by ${webcam.qualityLimitationReason}` : '';
			figures.webcam = `${webcam.frameWidth || 0}x${webcam.frameHeight || 0} at ${Math.round(webcam.framesPerSecond || 0)} fps, `
				+ `${kbps(now.webcamBytes - last.webcamBytes)} kbps${limited}`;
		}
		streamStats.clientSample(figures);
	}

	/**
	 * Starts the stats loop, which reads the peer connection once a second
	 * while a dashboard has its stats open or `enableWebrtcStatics` streams the
	 * raw reports to the server as `_stats_video`, and every `STATS_SHUT_MS`
	 * otherwise, for what it keeps without them: `window.fps` and
	 * `currentAudioBufferSize`, the figures the metrics loop reports (`_f`,
	 * `_l`), and `window.stream_client` (`describeClient`). An opening is read
	 * at once (`tickStatsNow`) for the baseline, and its first sample follows
	 * `FIRST_SAMPLE_MS` later (`sampleStreamStats`).
	 *
	 * Each tick schedules the next when it ends, so ticks never overlap and
	 * double-update the byte baselines; the time window is re-anchored only on
	 * success, alongside those baselines, so both cover the same interval. The
	 * bandwidth reported is the received throughput (video plus audio),
	 * matching the WebSocket server's stat: `availableReceiveBandwidth` is only
	 * the congestion-control estimate and reads far below the real rate on a
	 * relay. The audio-buffer gauge is a proxy: the de-jitter depth over the
	 * 20 ms Opus frame approximates the frames buffered ahead of playout, since
	 * browser-managed audio exposes no frame count. The audio concealment
	 * counters (NetEQ) are the RED acceptance metric.
	 */
	function enableStatWatch(): void {
		if (isSharedMode) {
			console.log("Shared mode detected, skipping stats watch setup.");
			return;
		}
		var videoBytesReceivedStart = 0;
		var audioBytesReceivedStart = 0;
		var previousVideoJitterBufferDelay = 0.0;
		var previousVideoJitterBufferEmittedCount = 0;
		var previousAudioJitterBufferDelay = 0.0;
		var previousAudioJitterBufferEmittedCount = 0;
		var statsStart = new Date().getTime() / 1000;
		if (statsTick !== null) return;
		statWatchEnabled = true;
		let busy = false;
		const tick = async (): Promise<void> => {
			statsTimer = null;
			if (busy) return;
			busy = true;
			let tookBaseline = false;
			var now = new Date().getTime() / 1000;
			try {
				const pc = webrtc!.peerConnection;
				const stats = await webrtc!.getConnectionStats();
				connectionStat = {};

				const rtt = (stats.general.currentRoundTripTime !== null) ? (stats.general.currentRoundTripTime * 1000.0) : (serverLatency)

				connectionStat.connectionPacketsReceived = stats.general.packetsReceived!;
				connectionStat.connectionPacketsLost = stats.general.packetsLost!;
				connectionStat.connectionStatType = stats.general.connectionType
				connectionStat.connectionBytesReceived = (stats.general.bytesReceived * 1e-6).toFixed(2) + " MBytes";
				connectionStat.connectionBytesSent = (stats.general.bytesSent * 1e-6).toFixed(2) + " MBytes";
				connectionStat.connectionAvailableBandwidth = (Number.parseInt(String(stats.general.availableReceiveBandwidth)) / 1e+6).toFixed(2) + " mbps";

				connectionStat.connectionCodec = stats.video.codecName;
				connectionStat.connectionVideoDecoder = stats.video.decoder;
				connectionStat.connectionResolution = stats.video.frameWidth + "x" + stats.video.frameHeight;
				connectionStat.connectionFrameRate = stats.video.framesPerSecond;
				connectionStat.connectionVideoBitrate = (((stats.video.bytesReceived - videoBytesReceivedStart) / (now - statsStart)) * 8 / 1e+6).toFixed(2);
				videoBytesReceivedStart = stats.video.bytesReceived;

				connectionStat.connectionAudioCodecName = stats.audio.codecName;
				connectionStat.connectionAudioBitrate = (((stats.audio.bytesReceived - audioBytesReceivedStart) / (now - statsStart)) * 8 / 1e+3).toFixed(2);
				audioBytesReceivedStart = stats.audio.bytesReceived;
				connectionStat.connectionAudioConcealedSamples = stats.audio.concealedSamples;
				connectionStat.connectionAudioConcealmentEvents = stats.audio.concealmentEvents;
				connectionStat.connectionAudioTotalSamplesReceived = stats.audio.totalSamplesReceived;
				connectionStat.connectionAudioPacketsDiscarded = stats.audio.packetsDiscarded;
				statsStart = now;

				connectionStat.connectionVideoLatency = Number.parseInt(String(Math.round(rtt + (1000.0 * (stats.video.jitterBufferDelay - previousVideoJitterBufferDelay) / (stats.video.jitterBufferEmittedCount - previousVideoJitterBufferEmittedCount) || 0))));
				previousVideoJitterBufferDelay = stats.video.jitterBufferDelay;
				previousVideoJitterBufferEmittedCount = stats.video.jitterBufferEmittedCount;
				connectionStat.connectionAudioLatency = Number.parseInt(String(Math.round(rtt + (1000.0 * (stats.audio.jitterBufferDelay - previousAudioJitterBufferDelay) / (stats.audio.jitterBufferEmittedCount - previousAudioJitterBufferEmittedCount) || 0))));
				const _audioJitterMs = 1000.0 * (stats.audio.jitterBufferDelay - previousAudioJitterBufferDelay) / (stats.audio.jitterBufferEmittedCount - previousAudioJitterBufferEmittedCount) || 0;
				window.currentAudioBufferSize = Math.max(0, Math.round(_audioJitterMs / 20));
				previousAudioJitterBufferDelay = stats.audio.jitterBufferDelay;
				previousAudioJitterBufferEmittedCount = stats.audio.jitterBufferEmittedCount;

				connectionStat.connectionLatency =  Math.max(connectionStat.connectionVideoLatency, connectionStat.connectionAudioLatency);

				window.fps = connectionStat.connectionFrameRate;
				describeClient(stats);
				if (streamStats.open) {
					tookBaseline = statsBaseline === null;
					sampleStreamStats(stats, rtt, pc!);
				}
				if (enableWebrtcStatics) webrtc!.sendDataChannelMessage(`_stats_video,${JSON.stringify(stats.allReports)}`);
			} catch (e) {
				if (webrtc !== null) console.warn("Error collecting connection stats:", e);
			} finally {
				busy = false;
				if (statsTick === tick && statsTimer === null) {
					let next = enableWebrtcStatics ? 1000 : STATS_SHUT_MS;
					if (streamStats.open) next = statsBaseline === null ? 0 : tookBaseline ? FIRST_SAMPLE_MS : 1000;
					statsTimer = setTimeout(tick, next);
				}
			}
		};
		statsTick = tick;
		statsTimer = setTimeout(tick, 1000);
	}

	/** The received sound's energy and length when `peakPlayed` last read them. */
	let soundRead = { energy: 0, seconds: 0 };

	/**
	 * The peak of the sound played since the last call, for `onPageLeave`, as
	 * the root mean square of its moments' peaks: the receiver sums their squares
	 * over time, so no sound between two calls is missed. A connection replaced
	 * meanwhile counts from zero again and gives its first figure at the next call.
	 * @returns The peak, 1 being full scale; 0 while the video element that carries the sound is paused or muted.
	 */
	async function peakPlayed(): Promise<number> {
		const stats = await webrtc?.getConnectionStats().catch((): null => null);
		const { totalAudioEnergy: energy = 0, totalSamplesDuration: seconds = 0 } = stats?.reports.audioRTP ?? {};
		const last = soundRead;
		soundRead = { energy, seconds };
		if (!videoElement || videoElement.paused || videoElement.muted || seconds <= last.seconds) return 0;
		return Math.sqrt((energy - last.energy) / (seconds - last.seconds));
	}

	/** Reads the peer connection now, for a dashboard that just opened its stats. */
	function tickStatsNow(): void {
		if (statsTick === null) return;
		if (statsTimer !== null) {
			clearTimeout(statsTimer);
			statsTimer = null;
		}
		void statsTick();
	}

	/**
	 * Focus and gesture local-to-server clipboard sync (`lib/clipboard-sync.ts`),
	 * sending only what changed locally. Every read is gated on the server's
	 * clipboard policy as well as browser capability, so a clipboard-disabled
	 * server never arms the focus read or its permission prompt.
	 */
	const localClipboardSender = createLocalClipboardSender({
		isChromium,
		getDeferredWriteInFlight: (): Promise<boolean> | null => deferredClipboardWriter.getInFlight(),
		isSharedMode: (): boolean => isSharedMode,
		canSync: (): boolean => clipboardStatus === "enabled" && !!window.clipboard_enabled && clipboard_seamless,
		canRead: (): boolean => !!clipboard_in_enabled,
		binaryEnabled: (): boolean => !!enable_binary_clipboard,
		sendClipboardData: (data: string | ArrayBuffer, mime: string | undefined, onSkip: ClipboardSkip | null | undefined): Promise<void> => sendClipboardData(data, mime, onSkip),
		clipboardSync,
	});
	const readLocalClipboardAndSend = (): Promise<void> => localClipboardSender.readAndSend();
	const maybeSendInitialClipboard = (): Promise<void> => localClipboardSender.maybeInitial();

	/** Paste-ordering hold and non-Chromium copy/paste gestures (`lib/clipboard-sync.ts`), wired with the session. */
	const clipboardGestures = createClipboardGestures({
		isChromium,
		clipboardSync,
		sendClipboardData: (data: string | ArrayBuffer, mime: string | undefined, onSkip: ClipboardSkip | null | undefined): Promise<void> => sendClipboardData(data, mime, onSkip),
		canSync: (): boolean => !isSharedMode && clipboardStatus === "enabled" && !!window.clipboard_enabled && clipboard_seamless,
		canRead: (): boolean => !!clipboard_in_enabled,
		canWrite: (): boolean => !!clipboard_out_enabled,
		binaryEnabled: (): boolean => !!enable_binary_clipboard,
		getSendInFlight: (): Promise<void> | null => localClipboardSender.getSendInFlight(),
		getDeferredWriteLanding: (): Promise<boolean> | null => deferredClipboardWriter.getLanding(),
		hasPendingServerWrite: (): boolean => deferredClipboardWriter.hasPending(),
		writer: deferredClipboardWriter,
		readLocalClipboard: readLocalClipboardAndSend,
	});

	/**
	 * Releases every key server-side and, on Chromium, reads the local
	 * clipboard: Firefox and WebKit raise a paste prompt on every focus read,
	 * so there the read is driven only by the paste gesture handlers.
	 */
	async function handleWindowFocus(): Promise<void> {
		webrtc!.sendDataChannelMessage("kr");
		if (isChromium) {
			void readLocalClipboardAndSend();
		}
	}


	/** Releases every key server-side so none sticks across the blur. */
	function handleWindowBlur(): void {
		webrtc!.sendDataChannelMessage("kr");
	}

	/**
	 * Tells the dashboard why a clipboard-image upload was skipped, in the
	 * `fileUpload` warning channel transfer warnings use.
	 * @param reason Human-readable reason.
	 * @param code Machine-readable code the dashboard translates.
	 */
	function notifyClipboardImageSkip(reason: string, code: string): void {
		console.warn('Clipboard image upload skipped: ' + reason);
		window.postMessage({
			type: 'fileUpload',
			payload: { status: 'warning', fileName: 'clipboard-image', message: reason, code },
		}, window.location.origin);
	}

	/**
	 * Tells the dashboard that a server image never reached the local
	 * clipboard. The panel shows nothing of an inbound image but this notice,
	 * so a write the browser refuses would otherwise read as the feature not
	 * working at all.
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
	 * Sends clipboard content to the server in chunks.
	 *
	 * Uses the chunked transfer of `lib/clipboard-worker-bridge.ts`, the same
	 * wire protocol as the WebSocket core, over the data channel with a drain
	 * gate: a multi-MB burst overflows the SCTP send buffer and Chromium closes
	 * the channel, taking the session with it. Raw chunks are sized so their
	 * base64 fits the data-channel message budget. Only a completed transfer
	 * marks the content synced, so a failure leaves it re-sendable. A newer
	 * send ends one still under way (`startSend`).
	 * @param data Text or binary content.
	 * @param [mimeType] Content type; text is always `text/plain`.
	 * @param [onSkip] Called with reason and
	 *     code when nothing is sent.
	 */
	async function sendClipboardData(data: string | ArrayBuffer | Uint8Array, mimeType: string = 'text/plain', onSkip: ClipboardSkip | null = null): Promise<void> {
		const skip = (reason: string, code: string): void => { if (onSkip) onSkip(reason, code); };
		if (data == null) {
			skip('nothing to send', 'clipboardSkipNoImage');
			return;
		}
		if (clipboardStatus !== "enabled" || window.clipboard_enabled === undefined) {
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
		if (!webrtc || !webrtc.dataChannelOpen()) {
			skip('not connected', 'clipboardSkipNotConnected');
			return;
		}
		const isBinary = data instanceof ArrayBuffer || data instanceof Uint8Array;
		let dataBytes;
		if (isBinary) {
			dataBytes = data instanceof Uint8Array ? data : new Uint8Array(data);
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
				const { byteLength, hash } = await clipboardWorker!.hashBytes(dataBytes.slice().buffer);
				subject = digestedPayload(byteLength, hash);
			} catch (_) { /* the worker is gone; the page's own hash still decides */ }
		}
		if (!clipboardSync.shouldSend(subject, mimeType)) {
			skip('already the current clipboard', 'clipboardSkipUnchanged');
			return;
		}
		const onSameChannel = webrtc.holdDataChannel();
		try {
			await sendClipboardChunked(dataBytes, mimeType, {
				worker: clipboardWorker!,
				send: (m: string): void => webrtc!.sendDataChannelMessage(m),
				waitDrain: async (): Promise<boolean> => {
					if (typeof webrtc!.waitForDataChannelDrain === 'function') {
						await webrtc!.waitForDataChannelDrain(CLIPBOARD_BACKLOG_BYTES);
					}
					return onSameChannel() && isNewest();
				},
				chunkRawBytes: Math.min(CLIPBOARD_CHUNK_SIZE,
					Math.max(1, Math.floor(dcMessageBudget() * 3 / 4))),
				nextTid: (): number => ++__clipboardTransferCounter,
			});
			if (!isNewest()) {
				skip('replaced by a newer copy', 'clipboardSkipSendFailed');
				return;
			}
			// A closed channel drops sends quietly, so a mid-transfer death throws nothing.
			if (!onSameChannel()) {
				skip('connection lost during send', 'clipboardSkipSendFailed');
				return;
			}
			clipboardSync.markSynced(subject, mimeType);
		} catch (err) {
			console.error("Error sending clipboard data:", err);
			skip('send failed: ' + (messageOf(err) || String(err)),
				'clipboardSkipSendFailed');
		}
	}

	return {
		/**
		 * Builds the DOM, reads the persisted settings, connects signaling, and
		 * opens the peer connection. Settings are read with fallbacks and never
		 * written back, so a fresh profile keeps every key unset and
		 * server-pushed defaults stay re-pushable.
		 */
		initialize(): void {
			InitUI();
			const appDiv = document.getElementById('app');
			let videoContainer = document.createElement("div");
			videoContainer.className = "video-container";

			playButtonElement = document.createElement('button');
			playButtonElement.id = 'playButton';
			playButtonElement.textContent = 'Play Stream';
			// Its keys are its own: the input core leaves them alone under this class.
			playButtonElement.classList.add('hidden', 'allow-native-input');
			playButtonElement.addEventListener("click", playStream);

			statusDisplayElement = document.createElement('div');
			statusDisplayElement.id = 'status-display';
			statusDisplayElement.className = 'status-bar';
			statusDisplayElement.setAttribute('role', 'status');
			statusDisplayElement.textContent = 'Connecting...';

			// Editable: the overlay hosts IME composition, and no browser activates an IME on a
			// read-only input.
			let overlayInput = document.createElement('input');
			overlayInput.type = 'search';
			overlayInput.readOnly = false;
			overlayInput.autocomplete = 'off';
			// Keeps a mobile soft keyboard off the taps this overlay collects for
			// the stream; #keyboard-input-assist is what deliberately opens one.
			overlayInput.inputMode = 'none';
			overlayInput.virtualKeyboardPolicy = 'manual';
			overlayInput.setAttribute('autocorrect', 'off');
			overlayInput.setAttribute('autocapitalize', 'off');
			overlayInput.setAttribute('spellcheck', 'false');
			overlayInput.id = 'overlayInput';
			nameStream(overlayInput);

			videoElement = document.createElement('video');
			videoElement.id = 'stream';
			videoElement.className = 'video';
			videoElement.autoplay = true;
			videoElement.playsInline = true;
			// Firefox shows its picture-in-picture button over a video the pointer is on, also through the input
			// overlay, and the click made there never reaches the page. Set before the video has a duration, which
			// is when Firefox decides; the button in its address bar stays.
			if (/Firefox/.test(navigator.userAgent)) videoElement.disablePictureInPicture = true;
			// WebKit can refuse the track's play() and start the video by itself
			// moments later; the button its refusal showed then has nothing to start.
			// The page asks for the dashboard on the event (lib/core-first.ts).
			videoElement.addEventListener('playing', (): void => {
				window.dispatchEvent(new Event('selkiesStreamShown'));
				if (!showStart || videoElement!.paused) return;
				showStart = false;
				hidePlayButton();
				armResumeWatchdog();
			});
			// Safari pauses a video it let start once the stream's audio arrives, with
			// no play() left to refuse; a hidden tab's pause is replayed when it shows.
			videoElement.addEventListener('pause', (): void => {
				if (document.hidden || !webrtc || !(videoElement!.srcObject instanceof MediaStream)) return;
				showStart = true;
				updateStatusDisplay();
			});
			videoElement.addEventListener('resize', (): void => {
				if (!isSharedMode && !window.manualResolution && input) {
					const raw = input.getWindowResolution();
					const capped = streamCssSize(raw[0], raw[1]);
					applyAutoVideoStyle(capped[0], capped[1]);
				}
				updateStreamDivergence();
				if (!isSharedMode) updateVideoImageRendering();
				// The realized buffer just settled. A resize that did not change the
				// requested density (a window dragged to a screen of another density)
				// left the last SETTINGS a scale measured off the old buffer, so the
				// scale it now draws at is republished once it moves.
				if (persistentSettingsSent && !isSharedMode && reportedDisplayScale > 0
						&& Math.abs(measuredDisplayScale() - reportedDisplayScale) > 1e-6) {
					sendClientPersistedSettings();
				}
			});

			const hiddenFileInput = document.createElement('input');
			hiddenFileInput.type = 'file';
			hiddenFileInput.id = 'globalFileInput';
			hiddenFileInput.multiple = true;
			hiddenFileInput.style.display = 'none';
			document.body.appendChild(hiddenFileInput);
			hiddenFileInput.addEventListener('change', handleFileInputChange);

			videoContainer.appendChild(videoElement);
			videoContainer.appendChild(playButtonElement);
			videoContainer.appendChild(statusDisplayElement);
			videoContainer.appendChild(overlayInput);
			appDiv!.appendChild(videoContainer);

			keyboardAssist();
			appName = "webrtc"
			debug = getBoolParam('debug', false);
			turnSwitch = getBoolParam('turn_switch', false);
			resizeRemote = getBoolParam('resize_remote', resizeRemote);
			scaleLocal = getBoolParam('scaleLocallyManual', !resizeRemote);
			videoBitRate = getIntParam('video_bitrate', videoBitRate);
			videoFramerate = getFloatParam('framerate', videoFramerate);
			audioBitRate = getIntParam('audio_bitrate', audioBitRate);
			screenWatch?.stop();
			screenWatch = watchScreen(followScreenScaling);
			if (!isSharedMode && !displayRefresh) {
				window.displayRefreshRate = null;
				displayRefresh = watchDisplayRefresh((rate: number): void => {
					window.displayRefreshRate = rate;
					window.postMessage({ type: 'displayRefresh', rate }, window.location.origin);
					followDisplayFramerate();
				});
			}
			window.manualResolution = getBoolParam('manual_resolution', false);
			isGamepadEnabled = getBoolParam('isGamepadEnabled', true);
			manualWidth = getIntParam('manual_width', null);
			manualHeight = getIntParam('manual_height', null);
			encoder = getStringParam('encoder', 'h264enc');
			rateControlMode = getStringParam('rate_control_mode', 'cbr');
			useCssScaling = getBoolParam('useCssScaling', false);
			scalingDPI = (getStringParam('scaling_dpi', null) !== null) ? getIntParam('scaling_dpi', 96) : autoDeriveDpi();
			enable_binary_clipboard = getBoolParam('enable_binary_clipboard', enable_binary_clipboard);
			clipboard_in_enabled = getBoolParam('clipboard_in_enabled', clipboard_in_enabled);
			clipboard_out_enabled = getBoolParam('clipboard_out_enabled', clipboard_out_enabled);
			clipboard_seamless = getBoolParam('clipboard_seamless', clipboard_seamless);
			keyboardShortcuts = getBoolParam('keyboard_shortcuts', keyboardShortcuts);
			printJobs = createPrintJobs({ automatic: getBoolParam('print_auto', true) });
			crf = getIntParam('video_crf', crf);
			antiAliasingEnabled = getBoolParam('antiAliasingEnabled', true);
			trackpadMode = getBoolParam('trackpadMode', false);
			useBrowserCursors = getBoolParam('use_browser_cursors', true);
			inputToggles.seed('raw_pointer_motion', getBoolParam('raw_pointer_motion', Input.rawPointerMotion));
			trackpadSpeed = getFloatParam('trackpad_speed', 1);
			gamepadRumble = getBoolParam('gamepad_rumble', true);
			touchScroll = getBoolParam(TOUCH_SCROLL_KEY, false);
			resizeMinShortSide = getIntParam('resize_min_short_side', 0);
			force_aligned_resolution = getBoolParam('force_aligned_resolution', false);

			if (!isSharedMode) {
				window.addEventListener("message", handleMessage);
				window.addEventListener('requestFileUpload', handleRequestFileUpload);
				overlayInput.addEventListener('dragover', handleDragOver);
				overlayInput.addEventListener('drop', handleDrop);
			}
			// Applies to every page, viewers included.
			document.addEventListener('visibilitychange', handleVisibilityChange);

			const displayId = storageDisplayId;
			let displayPosition = 'right';
			if (displayId !== 'primary') {
				const posMatch = hash.match(/^#display\d+-(right|left|up|down|duplicate)/);
				if (posMatch) displayPosition = posMatch[1];
			}
			latestDisplayLayouts = null;

			var pathname = getRoutePrefix() + "/";
			var protocol = (location.protocol == "http:" ? "ws://" : "wss://");
			var url = new URL(protocol + window.location.host + pathname + "api/" + appName + "/signaling/");
			// Secure-mode token, matched against the active mk token to grant collaboration.
			var authToken = getSessionToken() || undefined;
			fatalConnectionHalt = false;
			let pcRecoveryTimer: number | null = null;
			var signaling = new WebRTCSignaling(url, clientRole, clientSlot, isStrictViewer, authToken, displayId, displayPosition);
			// The hello names the 4:4:4 this engine decodes, so the first offer already fits it.
			signaling.capabilities = async (): Promise<string[]> => {
				const codecs = [];
				for (const codec of ['h264', 'h265', 'vp9']) {
					if (await fullColorDecodable(codec)) codecs.push(codec);
				}
				return codecs;
			};
			// And the size its first resize will ask for, which a primary's capture starts at
			// (`loadLastSessionSettings`); none where that resize is not sent.
			signaling.pageSize = (): [number, number] | null => {
				if (isSharedMode || window.manualResolution || storageDisplayId !== 'primary' || !input) return null;
				const windowRes = input.getWindowResolution();
				const [width, height] = streamResolution(windowRes[0], windowRes[1]);
				return [width, height];
			};
			// And the 10 bits it decodes, by format.
			signaling.tenBitCapabilities = async (): Promise<string[]> => {
				const formats = [];
				for (const codec of ['h264', 'h265', 'vp9', 'av1']) {
					for (const fullcolor of [false, true]) {
						if (fullcolor && !codecCarriesFullColor(codec)) continue;
						if (await tenBitDecodable(codec, fullcolor)) formats.push(tenBitFormat(codec, fullcolor));
					}
				}
				return formats;
			};
			/**
			 * After repeated connect failures the signaling endpoint is probed with
			 * a plain GET before the page reloads. No answer (`serverAnswers`) is a
			 * server stopping or starting, and a reload would land on the browser's
			 * error page with nothing left to retry, so the retries go on instead.
			 * A 409 means the server is serving WebSockets, and the stored mode
			 * converges on it rather than reload-looping.
			 */
			signaling.onfatalretry = async (): Promise<void> => {
				const probeURL = new URL(url.href);
				probeURL.protocol = (location.protocol === 'http:' ? 'http:' : 'https:');
				const res = await serverAnswers(probeURL.href, sessionAuthHeaders());
				if (!res) {
					signaling.retry();
					return;
				}
				if (res.status === 409 && flipStreamMode('websockets')) {
					console.warn('[signaling] Server is serving WebSockets (endpoint 409); switching stored mode.');
				}
				location.reload();
			};
			webrtc = new WebRTCClient(signaling, videoElement, 1);
			onPageLeave((): void => {
				// The recovery timers stand down on it.
				fatalConnectionHalt = true;
				clearResumeWatchdog();
				if (pcRecoveryTimer !== null) clearTimeout(pcRecoveryTimer);
				stopWebcamCapture();
				fileUploader.leave();
				mediaPlayer.disconnected();
				agents.disconnected();
				void releaseWakeLock();
				webrtc?.close();
			}, { peak: peakPlayed, busy: (): boolean => isMicrophoneActive || fileUploader.busy() });
			// WebKit's Linux ports ask for no still tiles over WebRTC: a refresh's draws there hold a change's clear back.
			if (!isSkiaWebKit(navigator.userAgent, navigator.platform)) webrtc.onstill = (data: ArrayBuffer): void => stillOverlay.receive(data);
			webrtc.ondatachannelclose = (): void => {
				stillOverlay.reset();
				pagePings.closed();
			};
			webrtc.onsentecho = (key: number): void => pagePings.answered(key);
			pageVisibilityWanted = false;
			activeWebrtcClient = webrtc;
			/** Strict viewers send nothing until collaboration is granted. */
			const send = (data: string | ArrayBuffer): void => {
				if (isSharedMode && isStrictViewer && !collabInputGranted) return;
				webrtc!.sendDataChannelMessage(data);
			}
			input = new Input(overlayInput, send, isSharedMode, playerInputTargetIndex, useCssScaling);
			input.displayId = displayId;
			input.setFingerScroll(serverFingerScroll);
			input.setPen(serverPen);
			input.setTouch(serverTouch);
			input.setGamepadMotion(gamepadMotionWanted());
			input.sendMotion = (data: string): void => {
				if (isSharedMode && isStrictViewer && !collabInputGranted) return;
				webrtc!.sendMotionMessage(data);
			};
			input.motionBacklog = (): number => webrtc!.motionBufferedAmount();
			input.setShortcutsEnabled(keyboardShortcuts);
			input.setDisplayLayouts(latestDisplayLayouts, displayId);
			/**
			 * Assigned before attach(), so the pad resync inside it and a pad
			 * pressed before the channel opens go through the persisted toggle
			 * like any later connect. A disconnect only updates the reported
			 * state: the manager polls every slot, so the other pads keep working.
			 */
			input.ongamepadconnected = (gamepad_id: string): void => {
				const connected = toggleGamepadConnection();
				if (connected) {
					gamepad.gamepadState = "connected";
					gamepad.gamepadName = gamepad_id;
					webrtc!._setStatus('Gamepad connected: ' + gamepad_id);
				}
			};
			input.ongamepaddisconnected = (): void => {
				gamepad.gamepadState = "disconnected";
				gamepad.gamepadName = "none";
				webrtc!._setStatus('Gamepad disconnected');
			};
			if (!isSharedMode) {
				window.addEventListener('focus', handleWindowFocus);
				window.addEventListener('blur', handleWindowBlur);
				// Registered before input attaches (both capture on window), so the paste-ordering
				// hold sees a Ctrl+V first.
				clipboardGestures.wire();
			}
			// Bound before negotiation ends: the overlay hosts IME composition from the start, and
			// sends into a closed channel drop quietly.
			input.attach();
			/**
			 * Window size in CSS pixels: the library default multiplies by
			 * devicePixelRatio, and every caller here applies the dpr itself, so
			 * HiDPI sessions would otherwise double-multiply.
			 */
			input.getWindowResolution = (): number[] => {
				const container = videoElement && videoElement.parentElement;
				if (!container) return [window.innerWidth, window.innerHeight];
				const rect = container.getBoundingClientRect();
				return [rect.width, rect.height];
			};
			window.webrtcInput = input;

			if (trackpadMode) input.setTrackpadMode(true);
			applyEffectiveCursorSetting();
			inputToggles.applyAll();
			applyTrackpadSpeed();
			input.setTouchScrollMode(touchScroll);
			applyGamepadRumble();
			window.postMessage({ type: 'trackpadModeUpdate', enabled: trackpadMode }, window.location.origin);
			window.postMessage({ type: 'clientRoleUpdate', role: clientRole }, window.location.origin);

			signaling.onstatus = (message: string): void => {
				pushCapped(logEntries, applyTimestamp("[signaling] " + message));
				console.log("[signaling] " + message);
			};
			signaling.onerror = (message: string): void => {
				pushCapped(logEntries, applyTimestamp("[signaling] [ERROR] " + message))
				console.log("[signaling ERROR] " + message);
			};

			signaling.ondisconnect = (reconnect: boolean): void => {
				if (pcRecoveryTimer !== null) {
					clearTimeout(pcRecoveryTimer);
					pcRecoveryTimer = null;
				}
				videoElement!.style.cursor = "auto";
				incomingClipboard.reset();
				void releaseWakeLock();
				mediaPlayer.disconnected();
				agents.disconnected();
				midi.disconnected();
				// No renewal will come; a rumble playing stops now rather than at its lease.
				if (input) input.stopRumble();
				if (window.__selkiesAuthProbe) window.__selkiesAuthProbe();
				if (reconnect) {
					status = 'connecting';
					// The server registers the new peer by the start policy; its
					// first server_settings payload applies it here again, and what
					// the user chose instead goes to the peer then.
					startPolicyApplied = false;
					if (!pipelinesToggledByUser.has('video')) isVideoPipelineActive = true;
					if (!pipelinesToggledByUser.has('audio')) isAudioPipelineActive = true;
					videoElement!.muted = !isAudioPipelineActive;
					pagePings.closed();
					webrtc!.reset();
				} else {
					status = 'disconnected';
				}
				updateStatusDisplay();
			};

			/**
			 * The media path needs no signaling once connected, so a cut of the
			 * signaling socket alone resumes the session over a new one, and the
			 * picture, playback, and input run on through it. A path that failed
			 * meanwhile, whose recovery waited for signaling, starts a new session.
			 */
			signaling.resumable = (): boolean => !fatalConnectionHalt && !window.__selkiesModeSwitching
				&& !!webrtc!.peerConnection && webrtc!.peerConnection.connectionState === 'connected';
			signaling.onresumed = (): void => {
				if (webrtc!.peerConnection!.connectionState !== 'connected') signaling.reconnect();
			};

			/**
			 * A fatal server verdict (invalid slot, superseded takeover): stay
			 * down. The peer connection goes `failed` shortly after, and the
			 * recovery timer must not reload into an eviction ping-pong. A
			 * server going away, a mode switch included, is no verdict: it
			 * closes as 1001 and takes the reconnect path. The microphone, the
			 * webcam, the MIDI devices, and the wake lock are let go before the
			 * alert, which holds the page until it is answered. A verdict on a
			 * display the tab went to, which the host may have no more, has its
			 * next load open the primary.
			 */
			signaling.onshowalert = (msg: string, verdict: boolean): void => {
				fatalConnectionHalt = true;
				if (verdict && storedDisplay !== null && storageDisplayId === storedDisplay && !queryDisplay) rememberSelectedDisplay('primary');
				setMicrophone(false);
				stopWebcamCapture();
				midi.close();
				void releaseWakeLock();
				// What the alert said stays on the page once it is closed.
				if (statusDisplayElement) {
					statusDisplayElement.textContent = `Connection Terminated: ${msg}`;
					statusDisplayElement.classList.remove('hidden');
				}
				alert("Disconnected: " + msg + " Please try again.");
			}

			webrtc.onstatus = (message: string): void => {
				pushCapped(logEntries, applyTimestamp("[webrtc] " + message));
				console.log("[webrtc] " + message);
			};
			webrtc.onerror = (message: string): void => {
				pushCapped(logEntries, applyTimestamp("[webrtc] [ERROR] " + message));
				console.log("[webrtc] [ERROR] " + message);
			};

			if (debug) {
				signaling.ondebug = (message: string): void => { pushCapped(debugEntries, "[signaling] " + message); };
				webrtc.ondebug = (message: string): void => { pushCapped(debugEntries, applyTimestamp("[webrtc] " + message)) };
			}

			webrtc.onstreaminfo = (info: StreamInfo): void => {
				streamStats.setInfo(info);
				followStreamCodec(info.codec);
			};
			webrtc.onstreamstats = (stats: StreamSample): void => streamStats.serverSample(stats);
			webrtc.onconnection = (poor: boolean): void => streamStats.setConnection(poor);

			/**
			 * Once the server tears the pipeline down only a fresh SDP exchange
			 * brings the picture back, so `failed` and `disconnected` start a new
			 * session in place (`WebRTCSignaling.reconnect`) after a grace:
			 * `disconnected` can self-heal and gets the longer one, `failed` is
			 * final. A signaling socket that dropped reconnects on its own. The
			 * page reloads only when a session reconnected to a server whose
			 * entry page changed (`entryPageTag`): a new build these scripts may
			 * not speak.
			 */
			webrtc.onconnectionstatechange = (state: string): void => {
				const healed = videoConnected === "disconnected" && state === "connected";
				videoConnected = state;
				if (videoConnected === "connected") {
					status = state;
					failedSessions = 0;
					sessionEverConnected = true;
					if (transportAdvised) {
						transportAdvised = false;
						window.postMessage({ type: 'transportAdvice', offer: null }, window.location.origin);
					}
					streamModeSettled();
					void entryPageTag(sessionAuthHeaders()).then((tag: string | null): void => {
						if (tag === null) return;
						if (entryPageBaseline === null) entryPageBaseline = tag;
						else if (tag !== entryPageBaseline) location.reload();
					});
					if (pcRecoveryTimer !== null) {
						clearTimeout(pcRecoveryTimer);
						pcRecoveryTimer = null;
					}
					if (!statWatchEnabled) {
						enableStatWatch();
					}
					void requestWakeLock();
					void applyOutputDevice();
					armResumeWatchdog(healed);
					watchPath();
				} else if (state === "failed" || state === "disconnected") {
					if (state === "failed") pagePings.closed();
					if (input) input.stopRumble();
					if (state === "failed" && !fatalConnectionHalt && signaling.state === 'connected'
							&& !window.__selkiesModeSwitching) {
						failedSessions++;
						if (!transportAdvised
								&& failedSessions >= (sessionEverConnected ? ADVICE_FAILED_SESSIONS : 1)) {
							transportAdvised = true;
							console.warn(`[webrtc] ${failedSessions} session(s) failed with signaling up; offering WebSockets.`);
							window.postMessage({ type: 'transportAdvice', offer: 'websockets' }, window.location.origin);
						}
					}
					if (!fatalConnectionHalt && pcRecoveryTimer === null) {
						const graceMs = state === "failed" ? PC_FAILED_GRACE_MS : PC_DISCONNECTED_GRACE_MS;
						const replaceSession = (): void => {
							pcRecoveryTimer = null;
							const st = webrtc!.peerConnection && webrtc!.peerConnection.connectionState;
							if (st === "connected" || fatalConnectionHalt) return;
							if (typeof window !== 'undefined' && window.__selkiesModeSwitching) return;
							if (signaling.state !== 'connected') return;
							console.warn(`[webrtc] connection ${st}; reconnecting in place.`);
							signaling.reconnect();
						};
						const timer = setTimeout(replaceSession, graceMs);
						pcRecoveryTimer = timer;
						if (state === "disconnected") {
							void entryPageTag(sessionAuthHeaders()).then((tag: string | null): void => {
								if (tag === null || pcRecoveryTimer !== timer || window.__selkiesModeSwitching) return;
								clearTimeout(timer);
								pcRecoveryTimer = setTimeout(replaceSession, PC_HEALING_GRACE_MS);
							});
						}
					}
				}
				updateStatusDisplay();
			};

			/**
			 * Pulls the server clipboard once on connect (cache-only; the server
			 * drops a viewer's `cr`), then restores the session settings and
			 * starts the client metrics loop. Input is bound for the page
			 * lifetime, so a reopened channel needs no rebind. The first message
			 * from the server starts this once per input channel.
			 */
			webrtc.ondatachannelopen = (): void => {
				console.log("Data channel opened");
				streamStats.subscribe();
				try {
					taggedClipboardFetch.armLegacyWindow(5000);
					webrtc!.sendDataChannelMessage('cr');
				} catch (e) {
					console.warn('Failed to send initial clipboard request (cr):', e);
				}
				// Input attaches before negotiation ends, so the pad announcement
				// it made went into a channel that was not open yet. Every role
				// re-announces: a #playerN link carries a gamepad and nothing else.
				if (input) input.resyncGamepads();

				if (isSharedMode) {
					console.log('Shared mode: skipping loading of last session settings and sending persisted settings to server');
					return;
				}

				loadLastSessionSettings();
				void settleFullColorSupport().then(settleTenBitSupport).then(sendClientPersistedSettings);

				// A new channel replaces the previous metrics loop.
				if (metricsLoopId !== null) clearInterval(metricsLoopId);
				metricsLoopId = setInterval(async (): Promise<void> => {
					if (connectionStat.connectionFrameRate === Number.parseInt(String(connectionStat.connectionFrameRate), 10)) {
						webrtc!.sendDataChannelMessage(`_f,${connectionStat.connectionFrameRate}`);
					}
					if (connectionStat.connectionLatency === Number.parseInt(String(connectionStat.connectionLatency), 10)) {
						webrtc!.sendDataChannelMessage(`_l,${connectionStat.connectionLatency}`);
					}
				}, 5000)
			}

			/** The core owns the hotkey chords; dashboards react to the posted messages. */
			input.onmenuhotkey = (keyboard: boolean): void => {
				showDrawer = !showDrawer;
				window.postMessage({ type: 'toggleDashboard', keyboard }, window.location.origin);
			}
			input.ongamepadhotkey = (): void => {
				window.postMessage({ type: 'toggleTouchGamepad' }, window.location.origin);
			}
			input.onkeysreleased = (): void => {
				window.postMessage({ type: 'keysReleased' }, window.location.origin);
			}
			input.gamingMode = gamingModeActive;
			input.ongamingmode = (active: boolean): void => {
				gamingModeActive = active;
				window.postMessage({ type: 'gamingModeUpdate', active }, window.location.origin);
			}
			input.onnotice = (code: string, message: string): void => {
				window.postMessage({
					type: 'fileUpload',
					payload: { status: 'warning', fileName: code, message, code },
				}, window.location.origin);
			}

			// Chromium refuses the track's autoplay before the connection is up, and
			// the status turning connected shows the button; Safari refuses it once
			// media flows, after that, so the refusal shows it as well
			webrtc.onplaystreamrequired = (): void => {
				showStart = true;
				updateStatusDisplay();
			}

			/**
			 * Hands server clipboard messages to the shared receive path
			 * (`createIncomingClipboard`), which caches them, previews them,
			 * and writes them locally when policy allows. A tagging server
			 * marks the payload answering this client's own `cr` with
			 * `reply_to`, which retires the timed heuristic for the session;
			 * it is armed before the shared-mode return so the state is
			 * consistent either way. The fetch flag is consumed once per
			 * payload, at its first message, so arrival order decides which
			 * payload settles the init fetch.
			 */
			webrtc.onclipboardcontent = (msg: ClipboardChannelMessage): void => {
				if (!msg.data) {
					console.warn("Received clipboard message with null data");
					return;
				}
				if (msg.data.reply_to === 'cr') armTaggedClipboardReply();
				if (isSharedMode) {
					return;
				}
				if (msg.data.copied === true) incomingClipboard.markCopied();
				switch (msg.type) {
					case 'clipboard-msg':
						incomingClipboard.single(msg.data.mime_type || 'text/plain', msg.data.content!,
							consumeInitClipboardFetch(), msg.data.secret === true);
						break;
					case 'clipboard-msg-start':
						incomingClipboard.begin(msg.data.mime_type!, msg.data.total_size!,
							consumeInitClipboardFetch(), msg.data.secret === true);
						break;
					case 'clipboard-msg-data':
						incomingClipboard.push(msg.data.content!);
						break;
					case 'clipboard-msg-end':
						incomingClipboard.finish();
						break;
					default:
						console.warn("Unknown clipboard cmd received");
				}
			}

			webrtc.oncursorchange = (cursorData: CursorData): void => {
				void input!.updateServerCursor(cursorData);
			}

			/** A secondary joining or leaving flips the multi-monitor cursor override. */
			webrtc.ondisplayconfig = (config: DisplayConfig): void => {
				const displays = (config && config.displays) || [];
				latestDisplayLayouts = (config && config.layouts) || null;
				window.postMessage({ type: 'displaysUpdate', displays }, window.location.origin);
				serverWayland = !!(config && config.wayland);
				serverFingerScroll = !!(config && config.finger_scroll);
				if (input && input.setFingerScroll) input.setFingerScroll(serverFingerScroll);
				serverPen = !!(config && config.pen);
				if (input) input.setPen(serverPen);
				serverTouch = !!(config && config.touch);
				if (input) input.setTouch(serverTouch);
				serverGamepadMotion = !!(config && config.gamepad_motion);
				if (input) input.setGamepadMotion(gamepadMotionWanted());
				if (input && input.setDisplayLayouts) {
					input.setDisplayLayouts(latestDisplayLayouts, displayId);
				}
				followStreamDensity();
				const secondaryConnected = displays.some((d: string): boolean => d !== 'primary');
				if (isSecondaryDisplayConnected !== secondaryConnected) {
					console.log(`Secondary display connection status changed to: ${secondaryConnected}`);
					isSecondaryDisplayConnected = secondaryConnected;
					applyEffectiveCursorSetting();
				}
			}

			/**
			 * Handles a server system action; the module docblock lists them. The
			 * role verdict overrides the hash-derived role and gamepad slot, which
			 * are only defaults. `resolution` reports what the server realized
			 * (snapped or clamped), which manual-mode bookkeeping follows so the UI
			 * stops re-requesting a size the server cannot produce.
			 */
			webrtc.onccrate = (kbps: number): void => rememberCcStart(storageDisplayId, kbps);
			webrtc.onmicrophoneended = (): void => setMicrophone(false);
			webrtc.onuplinkwithheld = (device: 'microphone' | 'webcam'): void => {
				if (device === 'webcam') stopWebcamCapture();
				else setMicrophone(false);
			};
			webrtc.onprintdocument = (doc: PrintDocument): void => {
				// A second display page is the same browser as the primary one.
				if (printJobs && storageDisplayId === 'primary') void printJobs.announce(doc.name, doc.size_bytes);
			};
			webrtc.onfiledialog = (message: Record<string, unknown>): void => {
				if (storageDisplayId === 'primary') fileDialogs.receive(message);
			};
			webrtc.onclipboardfiles = (message: Record<string, unknown>): void => {
				if (storageDisplayId === 'primary' && clipboard_out_enabled) offerCopiedFiles(message);
			};
			webrtc.onmediaplayer = (message: Record<string, unknown>): void => {
				if (storageDisplayId === 'primary') mediaPlayer.receive(message);
			};
			webrtc.onagents = (message: Record<string, unknown>): void => {
				if (storageDisplayId === 'primary') agents.receive(message);
			};
			webrtc.onsystemaction = (action: string): void => {
				if (action.startsWith('rumble,')) {
					const [slot, strong, weak, ms] = action.split(',').slice(1).map(Number);
					if (input) input.rumble(slot, strong, weak, ms);
					return;
				}
				if (action.startsWith('light,')) {
					const [slot, ...color] = action.split(',').slice(1).map(Number);
					if (input) input.gamepadLight(slot, color);
					return;
				}
				if (action.startsWith('pointer,')) {
					if (input) input.onPointerEcho(action);
					return;
				}
				if (action.startsWith('machine_pointer,')) {
					if (input) input.onMachinePointer(action);
					return;
				}
				if (action.startsWith('caret,')) {
					if (input) input.onCaret(action);
					return;
				}
				if (action === 'midi_unavailable') {
					midi.unavailable();
					return;
				}
				if (action === 'machine_no_agent') {
					sayNoAgent();
					return;
				}
				if (action.startsWith('video_declined,')) {
					videoDeclined = action.slice('video_declined,'.length).split('/').pop()!.toLowerCase();
					console.error(`This session streams ${videoDeclined}, which this browser cannot decode.`);
					updateStatusDisplay();
					return;
				}
				webrtc!._setStatus("Executing system action: " + action);
				if (action === 'reload') {
					setTimeout((): void => {
						signaling.disconnect();
					}, 700);
				} else if (action.startsWith('mk_access,')) {
					const granted = action.slice('mk_access,'.length) === '1';
					collabInputGranted = granted;
					publishViewerGrants({ input: granted });
					inputTaken = granted;
					if (machineTrouble) updateStatusDisplay();
					if (granted) midi.permitted();
					if (input) {
						if (granted) {
							if (!input.isInputAttached()) {
								console.log('Collab access granted: attaching input context.');
								input.attach_context();
							}
						} else {
							console.log('Collab access revoked: detaching input context.');
							input.detach_context();
						}
					}
				} else if (action.startsWith('command_error,') && !isSharedMode) {
					// Uses the fileUpload warning channel, or the optimistic UI reads as success.
					window.postMessage({
						type: 'fileUpload',
						payload: {
							status: 'warning',
							fileName: 'command',
							message: action.slice('command_error,'.length),
							code: 'commandFailed',
						},
					}, window.location.origin);
				} else if (action.startsWith('apps_') && !isSharedMode) {
					// The apps panel's jobs and installed set, told to every page.
					forwardAppsEvent(action);
				} else if (action.startsWith('auth_success,') || action.startsWith('role_update,')) {
					const verdict = action.slice(action.indexOf(',') + 1);
					let perms: RoleVerdict;
					try {
						const parsed: unknown = JSON.parse(verdict);
if (!isRoleVerdict(parsed)) throw new Error(`not a role verdict: ${verdict}`);
perms = parsed;
					} catch (e) {
						console.error('Failed to parse role verdict:', e);
						return;
					}
					const isLiveRoleChange = action.startsWith('role_update,');
					const previousSlot = clientSlot;
					clientRole = perms.role === CLIENT_CONTROLLER ? CLIENT_CONTROLLER : CLIENT_VIEWER;
					clientSlot = (perms.slot === null || perms.slot === undefined) ? null : perms.slot;
					playerInputTargetIndex = slotPlayerIndex(clientSlot);
					roleTold = true;
					midi.permitted();
					if (perms.limited) {
						// A place that comes free is not taken by a page whose user does not expect it.
						signaling.client_type = CLIENT_VIEWER;
						signaling.client_slot = -1;
					}
					console.log(`Server role verdict: role=${clientRole}, slot=${clientSlot}`);
					if (slotsFromVerdict) publishViewerGrants({ pad: slotList(clientSlot) !== null });
					if (input) {
						input.updateControllerSlot(clientSlot);
						if (clientRole === CLIENT_VIEWER) input.setSharedMode(true);
						// Only a live slot change gates polling: the initial verdict carries slot
						// null outside secure mode, meaning unmanaged, not revoked.
						if (isLiveRoleChange && input.gamepadManager) {
							if (previousSlot !== null && clientSlot === null) {
								input.gamepadManager.disable();
							} else if (previousSlot === null && clientSlot !== null && isGamepadEnabled) {
								input.gamepadManager.enable();
							}
						}
					}
					window.postMessage({ type: 'clientRoleUpdate', role: clientRole, limited: perms.limited === true }, window.location.origin);
					if (machineTrouble) updateStatusDisplay();
				} else if (action.startsWith('capture_demand,') && !isSharedMode) {
					// The user's own toggle outranks the session, as in applyStartPolicy.
					const [subject, wanted] = action.slice('capture_demand,'.length).split(',');
					if (subject === 'webcam' && !pipelinesToggledByUser.has('webcam')) {
						if (wanted !== '1') stopWebcamCapture();
						else if (!webcamDemandRefused) void startWebcamCapture(true);
					} else if (subject === 'microphone' && !pipelinesToggledByUser.has('microphone')
						&& webrtc && typeof webrtc.setMicrophone === 'function') {
						if (wanted !== '1') setMicrophone(false);
						else if (!micDemandRefused) setMicrophone(true, true);
					}
				} else if (action.startsWith('resolution,')) {
					const dims = action.slice('resolution,'.length).split('x');
					const rw = Number.parseInt(dims[0], 10);
					const rh = Number.parseInt(dims[1], 10);
					if (rw > 0 && rh > 0 && window.manualResolution &&
						(manualWidth !== rw || manualHeight !== rh)) {
						manualWidth = rw;
						manualHeight = rh;
						setIntParam('manual_width', rw);
						setIntParam('manual_height', rh);
						applyManualStyle(manualWidth, manualHeight, scaleLocal);
					}
				} else {
					webrtc!._setStatus('Server sent acknowledgment for ' + action);
				}
			}

			webrtc.onlatencymeasurement = (latency_ms: number): void => {
				serverLatency = latency_ms * 2.0;
			}

			/**
			 * Applies the session's start policy from a peer connection's first
			 * server_settings payload: the `*_on_start` settings say which
			 * pipelines this page starts with. Only a session owner's primary
			 * display page is governed (a shared viewer cannot switch video or
			 * audio on, and a second display page exists to show its display),
			 * and a pipeline the user already toggled keeps that choice. The
			 * server registered this peer with its video and audio senders paused
			 * by the same policy, so video and audio off only mirror that here;
			 * the microphone and webcam start their uplinks; the gamepad policy
			 * seeds a toggle the browser has not persisted. A dashboard shows
			 * gamepads on until told, so any page that has them off says so.
			 * @param serverSettings
			 */
			const applyStartPolicy = (serverSettings: Record<string, ServerSettingEntry>): void => {
				if (isSharedMode) return;
				if (displayId !== 'primary') {
					if (!isGamepadEnabled) postSidebarButtonUpdate();
					return;
				}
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
				let sidebarChanged = false;
				if (untouched('video') && !startsOn('video_on_start', true) && isVideoPipelineActive) {
					isVideoPipelineActive = false;
					window.postMessage({ type: 'pipelineStatusUpdate', video: false }, window.location.origin);
					sidebarChanged = true;
				}
				const audioDisabledByServer = startsOn('audio_enabled', true) === false;
				if (untouched('audio') && !startsOn('audio_on_start', true) && !audioDisabledByServer && isAudioPipelineActive) {
					isAudioPipelineActive = false;
					if (videoElement) videoElement.muted = true;
					window.postMessage({ type: 'pipelineStatusUpdate', audio: false }, window.location.origin);
					sidebarChanged = true;
				}
				if (untouched('microphone') && !startsOn('microphone_on_demand', false) && startsOn('microphone_on_start', false)
					&& !lockedOff('microphone_enabled') && !isMicrophoneActive && webrtc && typeof webrtc.setMicrophone === 'function') {
					setMicrophone(true);
				}
				if (untouched('webcam') && !startsOn('webcam_on_demand', false) && startsOn('webcam_on_start', false)
					&& !lockedOff('webcam_enabled')) {
					void startWebcamCapture();
				}
				const gamepadStored = window.localStorage.getItem(storageKeyFor('isGamepadEnabled')) !== null;
				if (untouched('gamepad') && !gamepadStored) {
					const wanted = startsOn('gamepad_on_start', true);
					if (isGamepadEnabled !== wanted) {
						isGamepadEnabled = wanted;
						toggleGamepadConnection();
					}
				}
				if (sidebarChanged || !isGamepadEnabled) postSidebarButtonUpdate();
			};

			/**
			 * Tells this connection's peer the video and audio choices the user made,
			 * on an earlier connection or before this one took messages, where the
			 * server started it otherwise: by the `*_on_start` settings for a session
			 * owner's primary display page, with both on for any other.
			 * @param serverSettings
			 */
			const sendToggledPipelines = (serverSettings: Record<string, ServerSettingEntry>): void => {
				const governed = !isSharedMode && displayId === 'primary';
				for (const [pipeline, active] of [['video', isVideoPipelineActive], ['audio', isAudioPipelineActive]] as const) {
					if (!pipelinesToggledByUser.has(pipeline)) continue;
					const policy = governed ? serverSettings?.[`${pipeline}_on_start`]?.value : true;
					if (active !== (policy !== false)) webrtc!.sendDataChannelMessage(`${active ? 'START' : 'STOP'}_${pipeline.toUpperCase()}`);
				}
			};

			/**
			 * Applies the server settings payload: sanitizes the stored overrides,
			 * mirrors the policy gates (`command_enabled`, `enable_resize`, the
			 * clipboard directions, `enable_binary_clipboard`, which the stored
			 * choice governs unless locked), applies the session's start policy on
			 * a connection's first payload, pushes the pre-copied local clipboard
			 * once the gates are in place, and switches between the manual and
			 * auto resize handlers. The CRF and bitrate a rate-control switch
			 * restates (`sendRespectiveRCvalue`) are taken from the sanitized
			 * values, the stored pick else the operator's default, which the
			 * dashboards show and the server already applies; the core's own
			 * defaults would move the stream off both.
			 */
			webrtc.ondisplaysettings = (obj: DisplaySettingsPayload): void => followDisplaySettings((obj && obj.settings) || {});
			// The display passed to this page and the server holds no size of its window
			webrtc.ondisplayowner = (): void => handleResizeUI();
			webrtc.onpagevisibility = (): void => {
				pageVisibilityWanted = true;
				reportPageVisibility();
			};
			webrtc.onserversettings = (obj: SettingsPayload): void => {
				if (obj.settings === undefined || obj.settings === null) {
					console.warn("Received invalid server settings paylod");
					return;
				}
				console.log("Received server settings payload:", obj.settings);
				lastServerSettings = obj.settings;
				followMachineTrouble(machineTroubleOf(obj.settings));
				const changes = sanitizeAndStoreSettings(obj.settings);
				if (Number.isFinite(window.video_crf)) crf = Math.round(window.video_crf!);
				if (Number.isFinite(window.video_bitrate)) videoBitRate = Math.round(window.video_bitrate!);
				const fr = obj.settings.framerate;
				framerateSpan = fr && fr.min !== undefined ? { min: fr.min, max: fr.max! } : null;
				followDisplayFramerate();
				const fcEntry = obj.settings && obj.settings.video_fullcolor;
				fullColorLocked = !!(fcEntry && fcEntry.locked);
				if (fcEntry) void declineUndecodableFullColor();
				const tbEntry = obj.settings && obj.settings.video_10bit;
				tenBitLocked = !!(tbEntry && tbEntry.locked);
				if (tbEntry) void declineUndecodableTenBit();
				const wce = obj.settings && obj.settings.webcam_encoder;
				const wceValue = wce ? stringOr(wce.value) : undefined;
				if (wce && wceValue !== undefined && WEBCAM_ENCODER_PREFERENCES.includes(wceValue)) {
					const stored = getStringParam('webcam_encoder', wceValue);
					webcamEncoderPreference = wce.locked || !WEBCAM_ENCODER_PREFERENCES.includes(stored) ? wceValue : stored;
					if (webrtc && isWebcamActive) webrtc.setWebcamCodec(webcamEncoderPreference).catch((): void => {});
				}
				webcamSize = webcamSizeOf(obj.settings);
				const ce = obj.settings && obj.settings.command_enabled;
				serverCommandEnabled = (ce && typeof ce.value === 'boolean') ? ce.value : true;
				const so = obj.settings && obj.settings.server_os;
				hostMonitors = so?.value === 'windows';
				if (input) {
					input.setServerWindows(hostMonitors);
					input.setKeypadKeys(obj.settings.keypad_keys?.value === true);
				}
				if (!startPolicyApplied) {
					startPolicyApplied = true;
					applyStartPolicy(obj.settings);
					sendToggledPipelines(obj.settings);
					// Once the start policy has said whether video runs at all.
					if (document.hidden) pauseVideoForHiddenTab();
				}
				const er = obj.settings && obj.settings.enable_resize;
				if (er && typeof er.value === 'boolean') window.enable_resize = er.value;
				if (window.enable_resize !== false || obj.settings.manual_resolution?.value === true) {
					clearPinnedStreamFit(videoElement?.parentElement);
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
				inputToggles.resolve(obj.settings);
				mediaKeys.resolve(obj.settings);
				mediaPlayer.resolve(obj.settings);
				midi.resolve(obj.settings);
				const cssScaling = resolvedCssScaling(obj.settings);
				if (cssScaling !== useCssScaling) {
					window.postMessage({ type: 'setUseCssScaling', value: cssScaling }, window.location.origin);
				}
				void maybeSendInitialClipboard();
				titleFromSettings(obj.settings);
				window.postMessage({ type: 'serverSettings', payload: obj.settings }, window.location.origin);
				if (Object.keys(changes).length > 0) {
					console.log('Client settings were sanitized by server rules. Sending updates back to server:', changes);
					handleSettingsMessage(changes, true);
				}
				if (obj.settings.manual_resolution && obj.settings.manual_resolution.value === true) {
					console.log("Server settings payload confirms manual mode. Switching to manual resize handlers.");
					const serverWidth = obj.settings.manual_width ? Number.parseInt(String(obj.settings.manual_width.value), 10) : 0;
					const serverHeight = obj.settings.manual_height ? Number.parseInt(String(obj.settings.manual_height.value), 10) : 0;
					if (serverWidth > 0 && serverHeight > 0) {
						console.log(`Applying server-enforced manual resolution: ${serverWidth}x${serverHeight}`);
						window.manualResolution = true;
						manualWidth = serverWidth;
						manualHeight = serverHeight;
						applyManualStyle(manualWidth, manualHeight, scaleLocal);
						// The framebuffer a deployment names arrives after the
						// connect, so the DPI default follows it here.
						if (followDerivedDpi('server resolution')) pushScalingDpi();
					} else {
						console.warn("Server dictated manual mode but did not provide valid dimensions.");
					}
					disableAutoResize();
				} else {
					if (isSharedMode) {
						console.log("Shared mode detected, skipping auto resize enablement.");
						return;
					}
					console.log("Server settings payload confirms auto mode. Switching to auto resize handlers.");
					enableAutoResize();
					if (window.enable_resize === false && storageDisplayId === 'primary' && input) {
						const currentWindowRes = input.getWindowResolution();
						resetToWindowResolution(currentWindowRes[0], currentWindowRes[1]);
					}
					// The connect's request went out before the floor was known.
					if (floorMoved && input) handleResizeUI();
				}

				if (obj.settings.enable_webrtc_statistics && obj.settings.enable_webrtc_statistics.value === true) {
					enableWebrtcStatics = true;
				}
			}

			// No permission query: Firefox and WebKit reject it, and Chromium reports 'prompt' until
			// persistent access is granted; each read handles its own errors.
			if (window.isSecureContext && navigator.clipboard) {
				clipboardStatus = 'enabled';
			}

			webrtc!.forceTurn = turnSwitch;

			windowResolution = input!.getWindowResolution();
			signaling.currRes = windowResolution;

			if (scaleLocal === false) {
				// Already CSS pixels; dividing by devicePixelRatio again would leave the
				// element too small until the first restyle.
				webrtc!.element.style.width = windowResolution[0]+'px';
				webrtc!.element.style.height = windowResolution[1]+'px';
			}

			// A failed fetch still connects: the data channel delivers the server settings, and
			// without it the dashboard never renders its controls or the transport toggle.
			const early = window.__SELKIES_TURN__;
			delete window.__SELKIES_TURN__;
			// The page asks without the token, so a request the server refused for that is made again with it.
			let asksWithToken = true;
			const askTurn = (signal?: AbortSignal): Promise<Response> => fetch(getRoutePrefix() + "/api/turn", { headers: asksWithToken ? sessionAuthHeaders() : {}, signal });
			const peerConfigOf = async (response: Response): Promise<PeerConfig> => {
				if (!response.ok) throw new Error(`Status: ${response.status}`);
				const config: unknown = await response.json();
				if (!isPeerConfig(config)) throw new Error('the TURN service answered with no peer configuration');
				if (config.iceServers && config.iceServers.length > 1) {
					pushCapped(debugEntries, applyTimestamp("using TURN servers: " + [config.iceServers[1].urls].flat().join(", ")));
				} else {
					pushCapped(debugEntries, applyTimestamp("no TURN servers found."));
				}
				return config;
			};
			const rtcConfig = Promise.resolve(early)
				.then((response): Response | Promise<Response> => {
					if (!response || response.status === 401) return askTurn();
					asksWithToken = false;
					return response;
				})
				.then(peerConfigOf)
				.catch((error: unknown): PeerConfig => {
					// A 404 is expected with no TURN server configured; host and STUN candidates
					// still serve LANs.
					pushCapped(debugEntries, applyTimestamp(`TURN config unavailable (${error}); connecting without TURN.`));
					console.warn(`Failed to fetch TURN server details (${error}); continuing without TURN.`);
					return { iceServers: [] };
				});
			const client = webrtc!;
			client.renewPeerConfig = (signal: AbortSignal): Promise<PeerConfig> => askTurn(signal).then(peerConfigOf);
			const connect = (config: PeerConfig | Promise<PeerConfig>): void => {
				client.rtcPeerConfig = config;
				client.connect();
			};
			// The signaling socket opens beside the fetch; an engine that configures a connection
			// only as it makes it waits for the answer first.
			if ('setConfiguration' in RTCPeerConnection.prototype) connect(rtcConfig);
			else void rtcConfig.then(connect);
		},
		/** Tears the session down: listeners, timers, the worker, and every session-scoped value back to its default. */
		cleanup(): void {
			window.manualResolution = false;
			window.fps = 0;
			stopWebcamCapture();

			window.removeEventListener("message", handleMessage);
			window.removeEventListener("resize", resizeStart);
			window.removeEventListener("requestFileUpload", handleRequestFileUpload);
			window.removeEventListener("focus", handleWindowFocus);
			window.removeEventListener("blur", handleWindowBlur);
			document.removeEventListener('visibilitychange', handleVisibilityChange);
			void releaseWakeLock();
			preferredOutputDeviceId = null;
			clipboardGestures.unwire();

			try {
				clipboardWorker!.terminate();
			} catch (error) {
				if (errorName(error) === 'AbortError') return;
				console.error(error);
			}
			clipboardWorker = null;

			appName = null;
			videoBitRate = 8000;
			videoFramerate = 60;
			screenWatch?.stop();
			screenWatch = null;
			if (displayRefresh) displayRefresh.stop();
			displayRefresh = framerateSpan = framerateAsked = null;
			audioBitRate = 128000;
			showStart = false;
			showDrawer = false;
			logEntries = [];
			debugEntries = [];
			status = 'connecting';
			clipboardStatus = 'disabled';
			windowResolution = [];
			encoder = ""
			streamCodec = namedCodec = requestedSize = '';
			clearTimeout(h264Wait);
			h264Wait = undefined;
			pickedPreset = null;
			gamepad = {
					gamepadState: 'disconnected',
					gamepadName: 'none',
			};
			connectionStat = {
					connectionStatType: "unknown",
					connectionLatency: 0,
					connectionVideoLatency: 0,
					connectionAudioLatency: 0,
					connectionAudioCodecName: "NA",
					connectionAudioBitrate: 0,
					connectionPacketsReceived: 0,
					connectionPacketsLost: 0,
					connectionBytesReceived: 0,
					connectionBytesSent: 0,
					connectionCodec: "unknown",
					connectionVideoDecoder: "unknown",
					connectionResolution: "",
					connectionFrameRate: 0,
					connectionVideoBitrate: 0,
					connectionAvailableBandwidth: 0
			};
			serverLatency = 0;
			resizeRemote = false;
			scaleLocal = false;
			debug = false;
			turnSwitch = false;
			playButtonElement = null;
			statusDisplayElement = null;
			rtime = null;
			rdelta = 500;
			rtimeout = false;
			manualWidth = 0;
			manualHeight = 0;
			isGamepadEnabled = true;
			pipelinesToggledByUser.clear();
			startPolicyApplied = false;
			videoConnected = "";
			statWatchEnabled = false;
			streamStats.disconnected();
			mediaPlayer.disconnected();
			agents.disconnected();
			midi.close();
			statsBaseline = null;
			statsTick = null;
			if (statsTimer !== null) { clearTimeout(statsTimer); statsTimer = null; }
			if (metricsLoopId !== null) { clearInterval(metricsLoopId); metricsLoopId = null; }
			clearResumeWatchdog();
			clearPathWatch();
			pagePings.closed();
			webrtc = null;
			activeWebrtcClient = null;
			input = null;
			useCssScaling = false;
			detectedSharedModeType = null;
			playerInputTargetIndex = 0;
			enableWebrtcStatics = false;
			enable_binary_clipboard = true;
			serverCommandEnabled = true;
			incomingClipboard.reset();

		}
	}
}
