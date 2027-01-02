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
 * Peer-connection side of the WebRTC transport.
 *
 * The server offers and the client answers. The offer arrives through
 * lib/signaling.ts; the answer is munged before it becomes the local
 * description (`sps-pps-idr-in-keyframe=1` on the H.264 line, on the
 * Opus line `stereo=1` plus a `minptime` matching the server's `a=ptime`,
 * which is how audio frames shorter than 10 ms get through, and the
 * surround `multiopus` taken where it is offered, `takeMultiopus`) and ICE
 * candidates are exchanged the same way, non-relay ones dropped when
 * `forceTurn` is set. The server's video and audio arrive as media tracks
 * on the given element; the audio and video m-lines it offers recvonly are
 * reserved as sendonly transceivers for the microphone and the webcam, which
 * are attached later with `replaceTrack` and no renegotiation.
 *
 * Everything else rides the two data channels the server creates: input and
 * control upstream through `sendDataChannelMessage` on the ordered `input`
 * channel, coalesced pointer motion through `sendMotionMessage` on the
 * unordered `pointer` channel, JSON messages downstream, routed by `type` to
 * the `on*` callbacks (`pipeline`,
 * `stream_info`, `stream_stats`, `cursor`, `system`, `ping`,
 * `latency_measurement`, `server_settings`, `display_settings`,
 * `display_config_update`, `cc_rate`, and `clipboard-msg*`). Either side may
 * gzip a message once the `_gz,1` handshake has been exchanged; the multipart
 * clipboard, `server_settings` and `display_settings` kinds keep their arrival
 * order across asynchronous inflation, the rest route as soon as they are
 * readable.
 * @module
 */

import type { WebRTCSignaling } from './signaling.ts';
import type { DisplayLayouts, Input } from './input.ts';
import type { ServerSettingEntry } from './conditional-settings.ts';
import type { StreamInfo, StreamSample } from './stream-stats.ts';
import { fields, isRecord } from './narrow.ts';

/**
 * Capture hints for `setWebcam`; the `codec` name is the `webcam_encoder`
 * name (`h264`, `h265`, `vp8`, `vp9`, `av1`) or `auto`.
 */
/** A peer connection configuration as the TURN REST answer carries it, with that answer's own members. */
export type PeerConfig = RTCConfiguration & { lifetimeDuration?: string; blockStatus?: string };

/** The remote cursor the server sends: an image, its hotspot, and the handle it is cached under. */
export interface CursorData {
	/** The image, base64 PNG. */
	curdata: string;
	/** The image's width. */
	width?: number;
	/** The image's height. */
	height?: number;
	/** The hotspot's X. */
	hotx: string | number;
	/** The hotspot's Y. */
	hoty: string | number;
	/** The handle the image is cached under. */
	handle: string | number;
}

/** A clipboard message from the server: one whole value, or one part of a multipart transfer. */
export interface ClipboardChannelMessage {
	type: 'clipboard-msg' | 'clipboard-msg-start' | 'clipboard-msg-data' | 'clipboard-msg-end';
	data?: {
		/** The content's MIME type. */
		mime_type?: string;
		/** Base64 content. */
		content?: string;
		/** The whole transfer's size in bytes. */
		total_size?: number;
		/** Whether the text is a secret. */
		secret?: boolean;
		/** Whether someone copied it in the session just now. */
		copied?: boolean;
		/** The request this answers, `cr` for the connect-time fetch. */
		reply_to?: string;
	} | null;
}

/** A hotspot coordinate or cache handle, which the server sends as a number or a string. */
const isNumberOrString = (value: unknown): boolean => typeof value === 'number' || typeof value === 'string';

/**
 * Whether a parsed message is a cursor the server sent.
 * @param value What the message parsed to.
 * @returns True where it carries an image, a hotspot and a handle.
 */
export function isCursorData(value: unknown): value is CursorData {
	return isRecord(value) && typeof value.curdata === 'string' && isNumberOrString(value.hotx)
		&& isNumberOrString(value.hoty) && isNumberOrString(value.handle);
}

/**
 * Whether a parsed message is a display configuration the server sent.
 * @param value What the message parsed to.
 * @returns True where each field it carries has its type.
 */
export function isDisplayConfig(value: unknown): value is DisplayConfig {
	if (!isRecord(value)) return false;
	const { displays, layouts, wayland, finger_scroll, pen, touch, gamepad_motion } = value;
	return (displays === undefined || (Array.isArray(displays) && displays.every((d: unknown): boolean => typeof d === 'string')))
		&& (layouts === undefined || layouts === null || isRecord(layouts))
		&& (wayland === undefined || typeof wayland === 'boolean')
		&& (finger_scroll === undefined || typeof finger_scroll === 'boolean')
		&& (pen === undefined || typeof pen === 'boolean')
		&& (touch === undefined || typeof touch === 'boolean')
		&& (gamepad_motion === undefined || typeof gamepad_motion === 'boolean');
}

/**
 * Whether a fetched peer configuration can be handed to RTCPeerConnection.
 * @param value What the response parsed to.
 * @returns True for an object whose `iceServers`, where it has them, are a list.
 */
export function isPeerConfig(value: unknown): value is PeerConfig {
	return isRecord(value) && (value.iceServers === undefined || Array.isArray(value.iceServers));
}

/** How old a configuration that names no lifetime may get before a connection asks for it again. */
const CONFIG_AGE_MS = 60 * 60 * 1000;
/** How long an offer waits for a configuration asked for again, before it is answered with the last one. */
const CONFIG_WAIT_MS = 1000;

/**
 * How old a configuration may get before a connection asks for it again: a
 * quarter of its lifetime, since the server may have held it for half of that
 * before, and the connection has to live on it as well.
 */
function configAgeMs({ lifetimeDuration }: PeerConfig): number {
	const seconds = Number.parseFloat(lifetimeDuration ?? '');
	return seconds > 0 ? seconds * 1000 / 4 : CONFIG_AGE_MS;
}

/** The server's settings document: each setting's entry by name. */
export interface SettingsPayload {
	settings?: Record<string, ServerSettingEntry> | null;
}

/** The values the display this page streams runs on, by setting name. */
export interface DisplaySettingsPayload {
	settings?: Record<string, unknown> | null;
}

/** The session's displays, their layout, and what the session's display server takes. */
export interface DisplayConfig {
	/** The ids of the displays connected. */
	displays?: string[];
	/** Each display's rectangle on the extended desktop. */
	layouts?: DisplayLayouts | null;
	/** Whether the session runs on Wayland. */
	wayland?: boolean;
	/** Whether the session takes a touchpad's scroll as a finger's. */
	finger_scroll?: boolean;
	/** Whether the session takes a pen's pressure, tilt and eraser. */
	pen?: boolean;
	/** Whether the session takes fingers as a touchscreen's contacts. */
	touch?: boolean;
	/** Whether the session's gamepad slots take a pad's motion. */
	gamepad_motion?: boolean;
}

/** A document the session printed. */
export interface PrintDocument {
	name: string;
	size_bytes: number;
}

/** A server message on the data channel: `type` routes it and `data` is that type's payload. */
export type DataChannelMessage =
	| { type: 'pipeline'; data: { status: string } }
	| { type: 'stream_info'; data: StreamInfo }
	| { type: 'stream_stats'; data: StreamSample }
	| { type: 'connection'; data?: { poor?: boolean } | null }
	| ClipboardChannelMessage
	| { type: 'cursor'; data: CursorData | null }
	| { type: 'system'; data?: { action?: string | null } | null }
	| { type: 'ping'; data?: unknown }
	| { type: 'latency_measurement'; data: { latency_ms: number } }
	| { type: 'server_settings'; data: SettingsPayload }
	| { type: 'display_settings'; data: DisplaySettingsPayload }
	| { type: 'display_owner' | 'page_visibility' }
	| { type: 'display_config_update'; data: DisplayConfig }
	| { type: 'print_document'; data: PrintDocument }
	| { type: 'file_dialog'; data: Record<string, unknown> }
	| { type: 'clipboard_files'; data: Record<string, unknown> }
	| { type: 'media_player' | 'agents'; data: Record<string, unknown> }
	| { type: 'cc_rate'; data?: { kbps: number } | null };

/** The messages the server sends whose `data` is an object. */
const DATA_MESSAGES: readonly string[] = ['pipeline', 'stream_info', 'stream_stats', 'latency_measurement', 'server_settings',
	'display_settings', 'display_config_update', 'print_document', 'file_dialog', 'clipboard_files',
	'media_player', 'agents', 'cursor'];
/** The messages whose `data` is an object, null, or left out. */
const OPTIONAL_DATA_MESSAGES: readonly string[] = ['connection', 'system', 'cc_rate', 'ping', 'display_owner', 'page_visibility'];
/** The clipboard's messages. */
const CLIPBOARD_MESSAGES: readonly ClipboardChannelMessage['type'][] = ['clipboard-msg', 'clipboard-msg-start', 'clipboard-msg-data', 'clipboard-msg-end'];
/** Every message type the server sends. */
const KNOWN_MESSAGES: readonly string[] = [...DATA_MESSAGES, ...OPTIONAL_DATA_MESSAGES, ...CLIPBOARD_MESSAGES];

/**
 * Whether a parsed data channel message is one the server sends: a known
 * `type`, with `data` an object where that type carries one (a cursor's may be
 * null, as it is when the cursor is hidden). The handlers read the fields.
 * @param value What the message parsed to.
 * @returns True for a message `_routeDataChannelMessage` takes.
 */
function isDataChannelMessage(value: unknown): value is DataChannelMessage {
	if (!isRecord(value) || typeof value.type !== 'string') return false;
	const { type, data } = value;
	if (type === 'cursor') return data === null || isRecord(data);
	if (DATA_MESSAGES.includes(type)) return isRecord(data);
	if (type === 'ping') return true;
	if (OPTIONAL_DATA_MESSAGES.includes(type) || CLIPBOARD_MESSAGES.some((t) => t === type)) {
		return data === undefined || data === null || isRecord(data);
	}
	return false;
}

/** Whether a message is the clipboard's. */
function isClipboardMessage(msg: DataChannelMessage): msg is ClipboardChannelMessage {
	return CLIPBOARD_MESSAGES.some((t) => t === msg.type);
}

/** How long the connection's statistics may take. Firefox never answers for a connection closed while it was asked. */
const STATS_WAIT_MS = 5000;

/** The dictionary each `getStats` report is, by its `type` (W3C webrtc-stats). */
interface StatsByType {
	'transport': RTCTransportStats;
	'candidate-pair': RTCIceCandidatePairStats;
	'inbound-rtp': RTCInboundRtpStreamStats;
	'outbound-rtp': RTCOutboundRtpStreamStats;
	'data-channel': DataChannelStats;
	'remote-candidate': CandidateStats;
	'local-candidate': CandidateStats;
	'codec': CodecStats;
}

/**
 * Whether a report is the dictionary its `type` names, which is how the
 * statistics API tells its reports apart.
 * @param report One report of `getStats`.
 * @param type The type it has to have.
 * @returns True where the report has that type.
 */
function isStats<K extends keyof StatsByType>(report: StatsReport, type: K): report is StatsReport & StatsByType[K] {
	return report.type === type;
}

/** A codec report, which the DOM typings leave out. */
export interface CodecStats extends RTCStats {
	mimeType: string;
	sdpFmtpLine?: string;
}

/** A data channel report, which the DOM typings leave out. */
interface DataChannelStats extends RTCStats {
	bytesReceived?: number;
	bytesSent?: number;
	messagesReceived?: number;
	messagesSent?: number;
}

/** A candidate report, which the DOM typings leave out. */
export interface CandidateStats extends RTCStats {
	candidateType: string;
	protocol?: string;
	relayProtocol?: string;
	address?: string;
	port?: number;
}

/** A `getStats` report before its `type` says which dictionary it is; Gecko marks the pair in use with `selected`. */
export interface StatsReport {
	id: string;
	timestamp: number;
	type: string;
	kind?: string;
	selected?: boolean;
}

/** The `getStats` reports `WebRTCClient.getConnectionStats` keeps, by what they describe. */
export interface ConnectionReports {
	transports: Record<string, RTCTransportStats>;
	candidatePairs: Record<string, RTCIceCandidatePairStats>;
	selectedCandidatePairId: string | null;
	remoteCandidates: Record<string, CandidateStats>;
	localCandidates: Record<string, CandidateStats>;
	outbound: Record<string, RTCOutboundRtpStreamStats>;
	codecs: Record<string, CodecStats>;
	videoRTP: RTCInboundRtpStreamStats | null;
	videoTrack: StatsReport | null;
	audioRTP: RTCInboundRtpStreamStats | null;
	audioTrack: StatsReport | null;
	dataChannel: DataChannelStats | null;
}

/** The connection's figures, read out of one `getStats` (`WebRTCClient.getConnectionStats`). */
export interface ConnectionStats {
	general: {
		bytesReceived: number;
		bytesSent: number;
		connectionType: string;
		currentRoundTripTime: number | null;
		availableReceiveBandwidth: number;
		packetsReceived?: number;
		packetsLost?: number;
	};
	video: {
		bytesReceived: number;
		decoder: string;
		frameHeight: number;
		frameWidth: number;
		framesPerSecond: number;
		packetsReceived: number;
		packetsLost: number;
		codecName: string;
		jitterBufferDelay: number;
		jitterBufferEmittedCount: number;
	};
	audio: {
		bytesReceived: number;
		packetsReceived: number;
		packetsLost: number;
		codecName: string;
		jitterBufferDelay: number;
		jitterBufferEmittedCount: number;
		concealedSamples: number;
		concealmentEvents: number;
		totalSamplesReceived: number;
		packetsDiscarded: number;
	};
	data: {
		bytesReceived: number;
		bytesSent: number;
		messagesReceived: number;
		messagesSent: number;
	};
	/** The reports the figures were read from. */
	reports: ConnectionReports;
	/** Every report of the read. */
	allReports: StatsReport[];
}

export interface WebcamHints {
	width?: number;
	height?: number;
	fps?: number;
	codec?: string;
}


/**
 * Answers the server's surround stream with the codec it is offered as.
 *
 * With more than two audio channels the server offers Chromium's `multiopus`
 * ahead of stereo RED and Opus. No engine lists it in an answer of its own,
 * so its payload type is put first on each audio line the server sends on,
 * with the offer's `rtpmap`, `fmtp`, and `rtcp-fb` for it. An engine that
 * decodes it lists it on its receivers and gets the surround stream; for one
 * that does not, `_onSDP` sends the answer the engine created itself, and
 * the server streams that page stereo.
 * @param offer The server's offer SDP.
 * @param answer The answer SDP the engine created.
 * @returns The answer, taking multiopus wherever the offer carries it.
 */
export function takeMultiopus(offer: string, answer: string): string {
	const split = (sdp: string): string[] => sdp.split(/(?=^m=)/m);
	const offered = split(offer);
	const answered = split(answer);
	if (offered.length !== answered.length) return answer;
	for (let i = 1; i < offered.length; i++) {
		const section = offered[i];
		if (!section.startsWith('m=audio') || /^a=recvonly/m.test(section)) continue;
		const rtpmap = section.match(/^a=rtpmap:(\d+) multiopus\//m);
		if (!rtpmap) continue;
		const pt = rtpmap[1];
		const own = new RegExp(`^a=(rtpmap|fmtp|rtcp-fb):${pt} `);
		const attrs = section.split(/\r?\n/).filter((l: string): boolean => own.test(l));
		const lines = answered[i].split('\r\n');
		const mline = lines[0].split(' ');
		if (mline[1] === '0' || mline.slice(3).includes(pt)) continue;
		lines[0] = [...mline.slice(0, 3), pt, ...mline.slice(3)].join(' ');
		const at = lines.findIndex((l: string): boolean => l.startsWith('a=rtpmap:'));
		lines.splice(at < 0 ? lines.length - 1 : at, 0, ...attrs);
		answered[i] = lines.join('\r\n');
	}
	return answered.join('');
}

/**
 * Sends a message on a data channel, whose overloads each take one of the
 * message's types but not their union.
 * @param channel The open channel.
 * @param message The message.
 */
function sendOn(channel: { send(data: string | ArrayBuffer): void }, message: string | ArrayBuffer): void {
	channel.send(message);
}

/**
 * WebRTC client: one peer connection plus its data channel.
 *
 * Callbacks are assigned as properties: `onstatus`, `ondebug`, and `onerror`
 * receive messages, `onconnectionstatechange` the peer connection state,
 * `ondatachannelopen` and `ondatachannelclose` nothing, `onplaystreamrequired`
 * fires when autoplay was refused and a user gesture is needed, and
 * `onclipboardcontent`, `oncursorchange`, `onsystemaction`, `onstreaminfo`,
 * `onstreamstats`, `onlatencymeasurement`, `onserversettings`,
 * `ondisplaysettings`, `ondisplayconfig`, and `onccrate` receive the payload of the data channel
 * message of the same kind, `onconnection` the server's verdict on this
 * page's connection, true while it is poor, `onpagevisibility` the
 * server's ask for this page's visibility (`page_visibility`),
 * `onmicrophoneended` nothing, when the microphone's track ends by itself
 * (the device unplugged, its permission taken back), `onuplinkwithheld`
 * `microphone` or `webcam`, when one that is on has no m-line in a new
 * connection's offer, the server having locked it off, and `onstill`
 * each of the still screen's updates (lib/still-overlay.ts), which the page
 * asks for with `_still,1` as the channel opens and on its first message, and
 * `onsentecho` the number of each `_sent,<n>` the server echoed
 * (lib/page-ping.ts).
 */
export class WebRTCClient {
    signaling!: WebRTCSignaling;
    element!: HTMLVideoElement;
    peer_id!: number;
    forceTurn!: boolean;
    /** Whether `close` ended it, after which nothing connects it again. */
    _closed = false;
    /** Identifies the latest playback request on the current connection. */
    _playGeneration = 0;
    rtcPeerConfig!: PeerConfig | Promise<PeerConfig>;
    /** Asks for the configuration again, as its TURN credentials end; rejects where there is no answer. */
    renewPeerConfig: ((signal: AbortSignal) => Promise<PeerConfig>) | null = null;
    /** When the configuration came, by the clock that runs on while the machine sleeps. */
    _configCameAt: number | null = null;
    /** Ends the last request for the configuration. */
    _renewal = new AbortController();
    /** Starts the time an offer waits for the configuration (`_currentConfig`). */
    _offerCame: () => void = () => {};
    /** Settled once the peer connection has its configuration, before which no offer and no candidate is taken. */
    _configured: Promise<void> = Promise.resolve();
    peerConnection!: RTCPeerConnection | null;
    _micTransceiver!: RTCRtpTransceiver | null | undefined;
    _micStream!: MediaStream | null | undefined;
    _micPending!: { withdrawn: boolean } | null | undefined;
    _webcamTransceiver!: RTCRtpTransceiver | null | undefined;
    _webcamStream!: MediaStream | null | undefined;
    _webcamPending!: { withdrawn: boolean } | null | undefined;
    /** Whether the transceivers above are the current connection's; between a `reset` and the next offer they are the last one's. */
    _uplinksReserved = false;
    /** The `webcam_encoder` name the camera was last sent as. */
    _webcamCodec = 'auto';
    onstatus!: ((...args: [string]) => void) | null;
    ondebug!: ((...args: [string]) => void) | null;
    onerror!: ((...args: [string]) => void) | null;
    onconnectionstatechange!: ((...args: [string]) => void) | null;
    ondatachannelopen!: (() => void) | null;
    ondatachannelclose!: (() => void) | null;
    onstill!: ((data: ArrayBuffer) => void) | null;
    onstreaminfo!: ((info: StreamInfo) => void) | null;
    onlatencymeasurement!: ((...args: [number]) => void) | null;
    onplaystreamrequired!: (() => void) | null;
    onclipboardcontent!: ((msg: ClipboardChannelMessage) => void | Promise<void>) | null;
    onsystemaction!: ((...args: [string]) => void) | null;
    oncursorchange!: ((cursor: CursorData) => void) | null;
    cursor_cache!: Map<string | number, string>;
    onstreamstats!: ((stats: StreamSample) => void) | null;
    onconnection!: ((...args: [boolean]) => void) | null;
    _connected!: boolean;
    _send_channel!: RTCDataChannel | null;
    _motion_channel!: RTCDataChannel | null;
    _gzTx!: boolean;
    _sendQueue!: Promise<void>;
    _recvQueue!: Promise<void>;
    input!: Input | null;
    clipboardcontent!: string[];
    onserversettings!: ((payload: SettingsPayload) => void) | null;
    onsentecho!: ((key: number) => void) | null;
    ondisplaysettings!: ((payload: DisplaySettingsPayload) => void) | null;
    ondisplayowner!: (() => void) | null;
    onpagevisibility!: (() => void) | null;
    ondisplayconfig!: ((config: DisplayConfig) => void) | null;
    onprintdocument!: ((doc: PrintDocument) => void) | null;
    onfiledialog!: ((message: Record<string, unknown>) => void) | null;
    onclipboardfiles!: ((message: Record<string, unknown>) => void) | null;
    onmediaplayer!: ((message: Record<string, unknown>) => void) | null;
    onagents!: ((message: Record<string, unknown>) => void) | null;
    onccrate!: ((...args: [number]) => void) | null;
    onmicrophoneended!: (() => void) | null;
    onuplinkwithheld!: ((device: 'microphone' | 'webcam') => void) | null;
    streams!: [kind: string, streams: readonly MediaStream[]][];
	/**
	 * @param signaling Signaling connection; its `onsdp` and `onice` are taken over.
	 * @param element Element the server's stream plays in.
	 * @param peer_id Local peer id registered with the signaling server.
	 */
	constructor(signaling: WebRTCSignaling, element: HTMLVideoElement, peer_id: number) {
		
		this.signaling = signaling;

		
		this.element = element;

		
		this.peer_id = peer_id;

		/** Accept only relay ICE candidates and force `iceTransportPolicy` to `relay`. */
		this.forceTurn = false;

		/** Configuration handed to `RTCPeerConnection`, or the promise of it. */
		this.rtcPeerConfig = {
			"lifetimeDuration": "86400s",
			"iceServers": [
				{
					"urls": [
							"stun:stun.l.google.com:19302"
					]
				},
			],
			"blockStatus": "NOT_BLOCKED",
			"iceTransportPolicy": "all"
		};

		
		this.peerConnection = null;
		/** Sendonly transceiver the server reserved for the microphone, or null. */
		this._micTransceiver = null;
		/** Active microphone capture, null until the user enables it. */
		this._micStream = null;
		/** The enable waiting on its permission prompt, which a disable meanwhile withdraws. */
		this._micPending = null;
		/** Sendonly transceiver the server reserved for the webcam, or null. */
		this._webcamTransceiver = null;
		/** Active camera capture, null until the user enables it. */
		this._webcamStream = null;
		/** The enable waiting on its permission prompt, which a disable meanwhile withdraws. */
		this._webcamPending = null;

		
		this.onstatus = null;

		
		this.ondebug = null;

		
		this.onerror = null;

		
		this.onconnectionstatechange = null;

		
		this.ondatachannelopen = null;

		
		this.ondatachannelclose = null;

		this.onstill = null;

		
		this.onstreaminfo = null;

		
		this.onlatencymeasurement = null;

		
		this.onplaystreamrequired = null;

		/** May return a promise, which the ordered receive queue awaits. */
		this.onclipboardcontent = null;

		
		this.onsystemaction = null;

		
		this.oncursorchange = null;

		
		this.cursor_cache = new Map();

		
		this.onstreamstats = null;

		
		this.onconnection = null;

		this.signaling.onsdp = this._onSDP.bind(this);
		this.signaling.onice = this._onSignalingICE.bind(this);

		
		this._connected = false;

		
		this._send_channel = null;
		this._motion_channel = null;
		/** Whether the server accepted gzip for the upstream direction. */
		this._gzTx = false;
		/** Order-preserving chain of pending sends around asynchronous compression. */
		this._sendQueue = Promise.resolve();
		/** Order-preserving chain of pending order-sensitive receives. */
		this._recvQueue = Promise.resolve();

		/** The input handler for this peer. */
		this.input = null;

		
		this.clipboardcontent = [];

		
		this.onserversettings = null;
		this.onsentecho = null;

		
		this.ondisplaysettings = null;

		/** The server made this page its display's owner and holds no size from it. */
		this.ondisplayowner = null;

		
		this.onpagevisibility = null;

		
		this.ondisplayconfig = null;

		
		this.onprintdocument = null;
		this.onfiledialog = null;
		this.onclipboardfiles = null;
		this.onmediaplayer = null;
		this.onagents = null;

		
		this.onccrate = null;
		this.onmicrophoneended = null;
		this.onuplinkwithheld = null;
	}

	/** Forwards a status message to `onstatus`. */
	_setStatus(message: string): void {
		if (this.onstatus !== null) {
			this.onstatus(message);
		}
	}

	/** Forwards a debug message to `ondebug`. */
	_setDebug(message: string): void {
		if (this.ondebug !== null) {
			this.ondebug(message);
		}
	}

	/** Forwards an error message to `onerror`. */
	_setError(message: string): void {
		if (this.onerror !== null) {
			this.onerror(message);
		}
	}

	/** Forwards the peer connection state to `onconnectionstatechange`. */
	_setConnectionState(state: string): void {
		if (this.onconnectionstatechange !== null) {
			this.onconnectionstatechange(state);
		}
	}

	/**
	 * Adds a remote ICE candidate; with `forceTurn` a candidate without a
	 * relay address (one that went around the TURN server) is rejected.
	 * @param icecandidate
	 */
	_onSignalingICE(icecandidate: RTCIceCandidate): void {
		this._setDebug("received ice candidate from signaling server: " + JSON.stringify(icecandidate));
		if (this.forceTurn && JSON.stringify(icecandidate).indexOf("relay") < 0) {
			this._setDebug("Rejecting non-relay ICE candidate: " + JSON.stringify(icecandidate));
			return;
		}
		const pc = this.peerConnection!;
		void this._configured.then((): Promise<void> => pc.addIceCandidate(icecandidate)).catch(this._setError);
	}

	/**
	 * Sends a local ICE candidate to the server; a null candidate marks the
	 * end of gathering.
	 * @param event
	 */
	_onPeerICE(event: RTCPeerConnectionIceEvent): void {
		if (event.candidate === null) {
			this._setStatus("Completed ICE candidates from peer connection");
			return;
		}
		this.signaling.sendICE(event.candidate);
	}

	/**
	 * Answers the server's offer: sets the remote description, reserves the
	 * uplink transceivers, creates the answer, munges it as described in the
	 * module docblock (the munging has to happen before it becomes the local
	 * description), and sends it. A rejected `setLocalDescription` is surfaced
	 * as an error, since swallowing it would stall the session with no answer
	 * ever sent.
	 * @param sdp
	 */
	_onSDP(sdp: RTCSessionDescription): void {
		if (sdp.type != "offer") {
				this._setError("received SDP was not type offer.");
				return;
		}
		console.log("Received remote SDP", sdp);
		const pc = this.peerConnection!;
		this._offerCame();
		this._configured.then((): Promise<void> => pc.setRemoteDescription(sdp)).then((): void => {
			this._setDebug("received SDP offer, creating answer");
			this._prepareUplinkTransceivers(sdp.sdp);
			this.peerConnection!.createAnswer()
			.then((local_sdp: RTCSessionDescriptionInit): void => {
				if (!(/[^-]sps-pps-idr-in-keyframe=1[^\d]/gm.test(local_sdp.sdp!)) && (/[^-]packetization-mode=/gm.test(local_sdp.sdp!))) {
					console.log("Overriding WebRTC SDP to include sps-pps-idr-in-keyframe=1");
					if (/[^-]sps-pps-idr-in-keyframe=\d+/gm.test(local_sdp.sdp!)) {
						local_sdp.sdp = local_sdp.sdp!.replace(/sps-pps-idr-in-keyframe=\d+/gm, 'sps-pps-idr-in-keyframe=1');
					} else {
						local_sdp.sdp = local_sdp.sdp!.replace('packetization-mode=', 'sps-pps-idr-in-keyframe=1;packetization-mode=');
					}
				}
				if (local_sdp.sdp!.indexOf('multiopus') === -1) {
					if (!(/[^-]stereo=1[^\d]/gm.test(local_sdp.sdp!)) && (/[^-]useinbandfec=/gm.test(local_sdp.sdp!))) {
						console.log("Overriding WebRTC SDP to allow stereo audio");
						if (/[^-]stereo=\d+/gm.test(local_sdp.sdp!)) {
							local_sdp.sdp = local_sdp.sdp!.replace(/stereo=\d+/gm, 'stereo=1');
						} else {
							local_sdp.sdp = local_sdp.sdp!.replace('useinbandfec=', 'stereo=1;useinbandfec=');
						}
					}
					const ptimeMatch = sdp.sdp.match(/^a=ptime:(\d+)/m);
					const minptime = Math.max(3, Math.min(10, ptimeMatch ? Number.parseInt(ptimeMatch[1], 10) : 10));
					if (!(new RegExp('[^-]minptime=' + minptime + '[^\\d]', 'gm').test(local_sdp.sdp!)) && (/[^-]useinbandfec=/gm.test(local_sdp.sdp!))) {
						console.log("Overriding WebRTC SDP to allow low-latency audio packet (minptime=" + minptime + ")");
						if (/[^-]minptime=\d+/gm.test(local_sdp.sdp!)) {
							local_sdp.sdp = local_sdp.sdp!.replace(/minptime=\d+/gm, 'minptime=' + minptime);
						} else {
							local_sdp.sdp = local_sdp.sdp!.replace('useinbandfec=', 'minptime=' + minptime + ';useinbandfec=');
						}
					}
				}
				console.log("Created local SDP", local_sdp);
				const plain = local_sdp.sdp!;
				const surround = takeMultiopus(sdp.sdp, plain);
				const apply = (text: string): Promise<void> => this.peerConnection!.setLocalDescription({ type: 'answer', sdp: text });
				// Gecko sets a surround answer and keeps multiopus in its local
				// description but not in its receivers: the server is told the
				// answer the engine would have sent, and streams it stereo.
				const decodesSurround = (): boolean => this.peerConnection!.getReceivers().some((r: RTCRtpReceiver): boolean => r.track && r.track.kind === 'audio'
					&& r.getParameters().codecs.some((c: RTCRtpCodecParameters): boolean => /multiopus/i.test(c.mimeType)));
				(surround === plain ? apply(plain) : apply(surround).catch((): Promise<void> => apply(plain))).then((): void => {
					this._setDebug("Sending SDP answer");
					const local = this.peerConnection!.localDescription!;
					const surroundTaken = local.sdp !== plain && local.sdp.indexOf('multiopus') !== -1;
					this.signaling.sendSDP(surroundTaken && !decodesSurround() ? { type: 'answer', sdp: plain } : local);
					void this._resumeUplinks();
				}).catch((e: unknown): void => {
					this._setError("Error setting local description: " + e);
				});
			}).catch((): void => {
				this._setError("Error creating local SDP");
			});
		}).catch((e: unknown): void => {
			this._setError('Error setting remote description: ' + e);
		});
	}

	/**
	 * Reserves the uplinks: the audio m-line the server offered recvonly wants
	 * the microphone and the video m-line it offered recvonly wants the webcam
	 * (its own stream is sendonly). The matching transceivers are marked
	 * sendonly so a track can be attached later with `replaceTrack` and no
	 * renegotiation; a withheld m-line leaves the transceiver null.
	 * @param remoteSdp The offer's SDP text.
	 */
	_prepareUplinkTransceivers(remoteSdp: string): void {
		this._micTransceiver = null;
		this._webcamTransceiver = null;
		if (!remoteSdp || !this.peerConnection) return;
		const recvonlyMids: Record<string, string | null> = { audio: null, video: null };
		let curMid: string | null = null, curKind: string | null = null, curRecvonly = false;
		const closeSection = (): void => {
			if (curKind && curRecvonly && curMid !== null && recvonlyMids[curKind] === null
				&& Object.prototype.hasOwnProperty.call(recvonlyMids, curKind)) {
				recvonlyMids[curKind] = curMid;
			}
		};
		for (const line of remoteSdp.split(/\r?\n/)) {
			if (line.startsWith('m=')) {
				closeSection();
				curKind = line.slice(2).split(' ')[0];
				curMid = null; curRecvonly = false;
			} else if (line.startsWith('a=mid:')) {
				curMid = line.slice(6).trim();
			} else if (line.trim() === 'a=recvonly') {
				curRecvonly = true;
			}
		}
		closeSection();
		const transceivers = this.peerConnection.getTransceivers();
		const reserve = (mid: string | null): RTCRtpTransceiver | null => {
			if (mid === null) return null;
			const tx = transceivers.find((t: RTCRtpTransceiver): boolean => t.mid === mid);
			if (tx) {
				try { tx.direction = 'sendonly'; } catch (e) {}
			}
			return tx || null;
		};
		this._micTransceiver = reserve(recvonlyMids.audio);
		this._webcamTransceiver = reserve(recvonlyMids.video);
		this._uplinksReserved = true;
	}

	/**
	 * Sends the microphone and the camera that are on over the connection just
	 * negotiated, the camera as the codec it was sent as: a `reset` keeps the
	 * devices open, so nothing prompts again, and the new senders start with no
	 * track. A track that ended meanwhile is left out, and one the offer has no
	 * m-line for is told to `onuplinkwithheld`, as nothing would ever send it.
	 */
	async _resumeUplinks(): Promise<void> {
		const resume = async (transceiver: RTCRtpTransceiver | null | undefined, track: MediaStreamTrack | null | undefined): Promise<void> => {
			if (!transceiver || !track || track.readyState !== 'live' || transceiver.sender.track === track) return;
			try {
				await transceiver.sender.replaceTrack(track);
			} catch (e) {
				this._setError(`Could not send the ${track.kind} device over the new connection: ${String(e)}`);
			}
		};
		if (this.onuplinkwithheld !== null) {
			if (this._micStream && !this._micTransceiver) this.onuplinkwithheld('microphone');
			if (this._webcamStream && !this._webcamTransceiver) this.onuplinkwithheld('webcam');
		}
		await resume(this._micTransceiver, this._micStream && this._micStream.getAudioTracks()[0]);
		await resume(this._webcamTransceiver, this.webcamTrack);
		if (this._webcamStream) await this.setWebcamCodec(this._webcamCodec);
	}

	/**
	 * Enables or disables the microphone: attaches a getUserMedia track to the
	 * reserved sendonly transceiver (the browser encodes Opus over RTP), or
	 * stops it, before anything is waited for, since a dialog may hold the page
	 * right after the call, and detaches it. Enabled while a reconnect waits for
	 * its offer, the track goes out with that offer's answer (`_resumeUplinks`),
	 * as the camera's does.
	 * @param enabled
	 * @param deviceId Capture device, the default one when null.
	 * @returns False when getUserMedia is unavailable;
	 *     null when a disable withdrew the enable while its permission request
	 *     was pending, the stream it got released at once.
	 * @throws When the server withheld the microphone m-line (the
	 *     microphone is disabled server-side); raised before prompting for
	 *     permission so the UI never claims an active mic that streams nothing;
	 *     or when the sender refuses the track, the microphone released again.
	 */
	async setMicrophone(enabled: boolean, deviceId: string | null | undefined = null): Promise<boolean | null | undefined> {
		if (enabled) {
			if (!this._micTransceiver) {
				throw new Error('Microphone is disabled on this server.');
			}
			if (this._micStream || this._micPending) return true;
			if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) return false;
			const audio: MediaTrackConstraints = { channelCount: 1, sampleRate: 24000, echoCancellation: true, noiseSuppression: true, autoGainControl: true };
			if (deviceId) audio.deviceId = { exact: deviceId };
			const pending = this._micPending = { withdrawn: false };
			let stream: MediaStream;
			try {
				stream = await navigator.mediaDevices.getUserMedia({ audio, video: false });
			} catch (e) {
				if (pending.withdrawn) return null;
				throw e;
			} finally {
				if (this._micPending === pending) this._micPending = null;
			}
			if (pending.withdrawn) {
				stream.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
				return null;
			}
			this._micStream = stream;
			const track = this._micStream!.getAudioTracks()[0];
			if (track) {
				track.addEventListener('ended', (): void => {
					if (this._micStream === stream && this.onmicrophoneended !== null) this.onmicrophoneended();
				});
			}
			if (this._uplinksReserved && this._micTransceiver && this._micTransceiver.sender && track) {
				try {
					await this._micTransceiver.sender.replaceTrack(track);
				} catch (e) {
					// Kept, a microphone reported as off would go out over the next connection.
					stream.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
					if (this._micStream === stream) this._micStream = null;
					throw e;
				}
			}
			return true;
		}
		if (this._micPending) {
			this._micPending.withdrawn = true;
			this._micPending = null;
		}
		this._micStream?.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
		this._micStream = null;
		if (this._micTransceiver && this._micTransceiver.sender) {
			try { await this._micTransceiver.sender.replaceTrack(null); } catch (e) {}
		}
		return true;
	}

	/**
	 * Enables or disables the webcam: attaches a getUserMedia video track to
	 * the reserved sendonly transceiver (the browser encodes H.264, VP8, VP9, H.265, or AV1 over
	 * RTP and the server's virtual camera decodes it), or stops it, at once as
	 * the microphone, and detaches it. Disabling also deactivates the sender's
	 * encodings, because a null or ended track alone does not silence every
	 * engine (Firefox keeps the encoder running on it); enabling re-activates
	 * them, all without renegotiation.
	 * @param enabled
	 * @param deviceId Camera, the default one when null.
	 * @param hints Capture hints.
	 * @returns False when getUserMedia is unavailable;
	 *     null when a disable withdrew the enable while its permission request
	 *     was pending, the camera it got released at once.
	 * @throws When the server withheld the webcam m-line (the webcam
	 *     is locked off), raised before prompting for permission; or when the
	 *     sender refuses the track (its transceiver stopped), the camera
	 *     released again.
	 */
	async setWebcam(enabled: boolean, deviceId: string | null | undefined = null, { width = 1280, height = 720, fps = 30, codec = 'auto' }: WebcamHints = {}): Promise<boolean | null | undefined> {
		if (enabled) {
			if (!this._webcamTransceiver) {
				throw new Error('Webcam is disabled on this server.');
			}
			if (this._webcamStream || this._webcamPending) return true;
			if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) return false;
			const video: MediaTrackConstraints = { width: { ideal: width }, height: { ideal: height }, frameRate: { ideal: fps } };
			if (deviceId) video.deviceId = { exact: deviceId };
			const pending = this._webcamPending = { withdrawn: false };
			let stream: MediaStream;
			try {
				stream = await navigator.mediaDevices.getUserMedia({ video, audio: false });
			} finally {
				this._webcamPending = null;
			}
			if (pending.withdrawn) {
				stream.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
				return null;
			}
			const track = stream.getVideoTracks()[0];
			try {
				if (track && this._uplinksReserved) {
					await this._setSenderActive(this._webcamTransceiver.sender, true);
					await this._webcamTransceiver.sender.replaceTrack(track);
				}
			} catch (e) {
				// A camera the sender did not take is released, so the next
				// attempt asks for it again rather than reporting this one as on.
				stream.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
				throw e;
			}
			this._webcamStream = stream;
			await this.setWebcamCodec(codec);
			return true;
		}
		if (this._webcamPending) this._webcamPending.withdrawn = true;
		this._webcamStream?.getTracks().forEach((t: MediaStreamTrack): void => t.stop());
		this._webcamStream = null;
		const sender = this._webcamTransceiver && this._webcamTransceiver.sender;
		if (sender) {
			const sent = sender.track;
			await this._setSenderActive(sender, false);
			// A camera turned on again meanwhile is the one to go on sending.
			if (sender.track === sent) try { await sender.replaceTrack(null); } catch (e) {}
		}
		return true;
	}

	/**
	 * Sends the camera as one codec: the `webcam_encoder` name (`h264`, `h265`,
	 * `vp8`, `vp9`, `av1`) is set on the sender's encoding from the codecs the
	 * answer negotiated, so the browser leaves the negotiated order for it;
	 * `auto`, `mjpeg`, or a codec the answer lacks returns to that order. The
	 * codec of an encoding is what the engine offers for this, and an engine
	 * without it keeps the negotiated order, logged once.
	 * @param codec
	 * @returns Whether the named codec is what goes out.
	 */
	async setWebcamCodec(codec: string): Promise<boolean> {
		this._webcamCodec = codec;
		const sender = this._webcamTransceiver && this._webcamTransceiver.sender;
		if (!sender || !sender.track) return false;
		const wanted = `video/${String(codec || 'auto').toLowerCase()}`;
		try {
			const params = sender.getParameters();
			if (!params.encodings || params.encodings.length === 0) return false;
			const negotiated = (params.codecs || []).find((c: RTCRtpCodecParameters): boolean => c.mimeType.toLowerCase() === wanted) || null;
			const current = params.encodings[0].codec || null;
			if (negotiated) {
				if (current && current.mimeType.toLowerCase() === wanted) return true;
				params.encodings[0].codec = {
					mimeType: negotiated.mimeType, clockRate: negotiated.clockRate, sdpFmtpLine: negotiated.sdpFmtpLine,
				};
			} else {
				if (!current) return false;
				delete params.encodings[0].codec;
			}
			await sender.setParameters(params);
			return !!negotiated;
		} catch (e) {
			console.warn('Webcam codec not applied to the sender:', e);
			return false;
		}
	}

	/**
	 * Pauses or resumes a sender's encodings in place (`RTCRtpSendParameters.active`).
	 * @param sender
	 * @param active
	 */
	async _setSenderActive(sender: RTCRtpSender, active: boolean): Promise<void> {
		try {
			const params = sender.getParameters();
			if (!params.encodings || params.encodings.length === 0) return;
			let changed = false;
			params.encodings.forEach((e: RTCRtpEncodingParameters): void => { if (e.active !== active) { e.active = active; changed = true; } });
			if (changed) await sender.setParameters(params);
		} catch (e) {
			console.warn('Sender encoding activation not applied:', e);
		}
	}

	/** The live camera track sent to the server, or null. */
	get webcamTrack(): MediaStreamTrack | null | undefined {
		return this._webcamStream ? (this._webcamStream.getVideoTracks()[0] || null) : null;
	}

	/** Logs a created local description. */
	_onLocalSDP(local_sdp: RTCSessionDescriptionInit): void {
		this._setDebug("Created local SDP: " + JSON.stringify(local_sdp));
	}

	/**
	 * Records an incoming track; a video track's stream becomes the element's
	 * source and playback starts.
	 * @param event
	 */
	_ontrack(event: RTCTrackEvent): void {
		this._setStatus("Received incoming " + event.track.kind + " stream from peer");
		if (!this.streams) this.streams = [];
		this.streams.push([event.track.kind, event.streams]);
		if (event.track.kind === "video") {
			this.element.srcObject = event.streams[0];
			this.playStream();
		}
	}

	/**
	 * Blink can report an incoming channel open before it can send,
	 * even twice, with no error in time to retry lost sends. The server
	 * greets the page once it has the browser's acknowledgement, without
	 * waiting for the page to speak. Restore the session once, on that
	 * first message, before processing the server's settings.
	 * Ask for stills early too for servers that offer the first screen
	 * only at join. If either still offer throws on the first message,
	 * retry both once on the next one. A running writer can switch to
	 * parts, and repeating the subscription starts no second writer.
	 * @param event
	 */
	_onPeerdDataChannel(event: RTCDataChannelEvent): void {
		this._setStatus("Peer data channel created: " + event.channel.label);
		if (event.channel.label === 'pointer') {
			this._motion_channel = event.channel;
			return;
		}

		const channel = event.channel;
		this._send_channel = channel;
		channel.binaryType = 'arraybuffer';
		let heard = false;
		const active = (): boolean => channel === this._send_channel && channel.readyState === 'open';
		// A refused offer must not skip the next one or the session settings.
		const offer = (message: string): boolean => {
			try {
				channel.send(message);
				return true;
			} catch (error) {
				this._setError(`Could not send ${message} on the input channel: ${String(error)}`);
				return false;
			}
		};
		const requestStill = (): boolean => {
			if (this.onstill === null) return true;
			const parts = offer('_stillparts,1');
			const still = offer('_still,1');
			return parts && still;
		};
		channel.addEventListener('open', () => {
			if (!heard && active()) requestStill();
		}, { once: true });
		channel.addEventListener('message', () => {
			heard = true;
			if (!active()) return;
			if (typeof CompressionStream !== 'undefined') offer('_gz,1');
			if (!requestStill()) {
				channel.addEventListener('message', () => {
					if (active()) requestStill();
				}, { once: true });
			}
			if (active()) this.ondatachannelopen?.();
		}, { once: true });
		channel.onmessage = (message: MessageEvent<string | ArrayBuffer>): void => {
			if (channel === this._send_channel) this._onPeerDataChannelMessage(message);
		};
		channel.onclose = (): void => {
			if (channel === this._send_channel) this.ondatachannelclose?.();
		};
		channel.onerror = (event: RTCErrorEvent): void => {
			if (channel !== this._send_channel) return;
			if (!heard && channel.readyState === 'open') return;
			this._setError(`Unexpected error, data channel closed, ${event.error || 'unknown error'}`);
		}
	}

	/**
	 * Receives a data channel message. A binary message with the gzip magic
	 * inflates concurrently while a slot in the ordered queue reserves its
	 * arrival position, in case it inflates into an order-sensitive kind; a
	 * kind that needs no ordering routes as soon as it is readable rather than
	 * waiting behind the queue. `_gz,1` enables gzip upstream. Each queued
	 * handler is caught on its own link, so one throwing handler (or a
	 * rejected asynchronous clipboard handler) fails alone instead of leaving
	 * the chain rejected and every later message dropped.
	 * @param event
	 */
	_onPeerDataChannelMessage(event: MessageEvent<string | ArrayBuffer>): void {
		if (event.data instanceof ArrayBuffer) {
			const head = new Uint8Array(event.data, 0, Math.min(2, event.data.byteLength));
			if (head[0] === 0x08 && this.onstill !== null) {
				this.onstill(event.data);
				return;
			}
			if (head[0] === 0x1f && head[1] === 0x8b) {
				const routed = (async (): Promise<DataChannelMessage | null> => {
					const text = await new Response(new Blob([event.data]).stream()
						.pipeThrough(new DecompressionStream('gzip'))).text();
					const msg = this._parseDataChannelMessage(text);
					if (msg === null || this._requiresOrderedDelivery(msg)) {
						return msg;
					}
					void this._routeDataChannelMessage(msg);
					return null;
				})().catch((e: unknown): null => {
					this._setError("failed to decompress data channel message: " + e);
					return null;
				});
				this._recvQueue = this._recvQueue.then(async (): Promise<void> => {
					const msg = await routed;
					if (msg !== null) return this._routeDataChannelMessage(msg);
				}).catch((e: unknown): void => this._setError("failed to handle data channel message: " + e));
				return;
			}
			this._setError("unexpected binary data channel message");
			return;
		}
		if (event.data === '_gz,1') {
			this._gzTx = true;
			return;
		}
		if (event.data.startsWith('_sent,')) {
			if (this.onsentecho !== null) this.onsentecho(Number(event.data.slice(6)));
			return;
		}
		const msg = this._parseDataChannelMessage(event.data);
		if (msg === null) {
			return;
		}
		if (!this._requiresOrderedDelivery(msg)) {
			try {
				void this._routeDataChannelMessage(msg);
			} catch (e) {
				this._setError("failed to handle data channel message: " + e);
			}
			return;
		}
		this._recvQueue = this._recvQueue.then((): void | Promise<void> => this._routeDataChannelMessage(msg))
			.catch((e: unknown): void => this._setError("failed to handle data channel message: " + e));
	}

	/**
	 * Whether a message rides the ordered queue: multipart clipboard sequences
	 * must reassemble in sequence, and `server_settings`,
	 * `display_settings`, `media_player`, and `agents` snapshots are last-wins, so a
	 * slow-inflating one must not be overtaken by a newer plain one. Everything else (cursor, ping, stats, system actions) routes
	 * on arrival so a long clipboard decode cannot delay it.
	 * @param msg
	 * @returns
	 */
	_requiresOrderedDelivery(msg: DataChannelMessage): boolean {
		return typeof msg.type === 'string' &&
			(msg.type.startsWith('clipboard-msg') || msg.type === 'server_settings' || msg.type === 'display_settings'
				|| msg.type === 'media_player' || msg.type === 'agents');
	}

	/**
	 * Parses a JSON message, reporting the failure and returning null when it
	 * is not one.
	 * @param data
	 * @returns
	 */
	_parseDataChannelMessage(data: string): DataChannelMessage | null {
		var parsed: unknown;
		try {
			parsed = JSON.parse(data);
		} catch (e) {
			if (e instanceof SyntaxError) {
				this._setError("error parsing data channel message as JSON: " + data);
			} else {
				this._setError("failed to parse data channel message: " + data);
			}
			return null;
		}
		if (!isDataChannelMessage(parsed)) {
			const type = fields(parsed).type;
			this._setError(typeof type === 'string' && !KNOWN_MESSAGES.includes(type)
				? "Unhandled message received: " + type
				: "malformed data channel message: " + data);
			return null;
		}
		const msg = parsed;
		this._setDebug("data channel message: " + data);
		return msg;
	}

	/**
	 * Dispatches a parsed message to its callback by `type`. The clipboard
	 * handler's return value is passed back so the ordered receive queue
	 * awaits it and clipboard messages complete in arrival order.
	 * @param msg
	 */
	_routeDataChannelMessage(msg: DataChannelMessage): void | Promise<void> {
		if (msg.type === 'pipeline') {
			this._setStatus(msg.data.status);
		} else if (msg.type === 'stream_info') {
			if (this.onstreaminfo !== null) {
				this.onstreaminfo(msg.data);
			}
		} else if (msg.type === 'stream_stats') {
			if (this.onstreamstats !== null) {
				this.onstreamstats(msg.data);
			}
		} else if (msg.type === 'connection') {
			if (this.onconnection !== null) {
				this.onconnection(!!(msg.data && msg.data.poor));
			}
		} else if (isClipboardMessage(msg)) {
			if (typeof this.onclipboardcontent === 'function') {
				return this.onclipboardcontent(msg);
			}
		} else if (msg.type === 'cursor') {
			if (this.oncursorchange !== null && msg.data !== null) {
				let cursorData = {
					curdata: msg.data.curdata,
					width: msg.data.width,
					height: msg.data.height,
					hotx: msg.data.hotx,
					hoty: msg.data.hoty,
					handle: msg.data.handle,
				};
				this._setDebug(`received new cursor contents, ${JSON.stringify(cursorData)}`);
				this.oncursorchange(cursorData)
			}
		} else if (msg.type === 'system') {
			if (msg.data != null && msg.data.action != null) {
				var action = msg.data.action;
				this._setDebug("received system msg, action: " + action);
				if (this.onsystemaction !== null) {
					this.onsystemaction(action);
				}
			}
		} else if (msg.type === 'ping') {
			this._setDebug("received server ping: " + JSON.stringify(msg.data));
			this.sendDataChannelMessage("pong," + new Date().getTime() / 1000);
		} else if (msg.type === 'latency_measurement') {
			if (this.onlatencymeasurement !== null) {
				this.onlatencymeasurement(msg.data.latency_ms);
			}
		} else if (msg.type === 'server_settings') {
			if (this.onserversettings !== null) {
				this.onserversettings(msg.data);
			}
		} else if (msg.type === 'display_settings') {
			if (this.ondisplaysettings !== null) {
				this.ondisplaysettings(msg.data);
			}
		} else if (msg.type === 'display_owner') {
			if (this.ondisplayowner !== null) {
				this.ondisplayowner();
			}
		} else if (msg.type === 'page_visibility') {
			if (this.onpagevisibility !== null) {
				this.onpagevisibility();
			}
		} else if (msg.type === 'display_config_update') {
			if (this.ondisplayconfig !== null) {
				this.ondisplayconfig(msg.data);
			}
		} else if (msg.type === 'print_document') {
			if (this.onprintdocument !== null) {
				this.onprintdocument(msg.data);
			}
		} else if (msg.type === 'file_dialog') {
			if (this.onfiledialog !== null) {
				this.onfiledialog(msg.data);
			}
		} else if (msg.type === 'clipboard_files') {
			if (this.onclipboardfiles !== null) {
				this.onclipboardfiles(msg.data);
			}
		} else if (msg.type === 'media_player') {
			if (this.onmediaplayer !== null) {
				this.onmediaplayer(msg.data);
			}
		} else if (msg.type === 'agents') {
			if (this.onagents !== null) {
				this.onagents(msg.data);
			}
		} else if (msg.type === 'cc_rate') {
			if (this.onccrate !== null && msg.data) {
				this.onccrate(msg.data.kbps);
			}
		} else {
			this._setError("Unhandled message received: " + msg.type);
		}
	}

	/**
	 * Reacts to the peer connection state: `connected` marks the client up,
	 * `disconnected` and `failed` unload the element. The data channels are
	 * left to the SCTP association: the server opens them once per
	 * association, so one closed here while the same connection heals from
	 * `disconnected` would stay closed for the rest of the session.
	 * @param state
	 */
	_handleConnectionStateChange(state: string): void {
		switch (state) {
			case "connected":
				this._setStatus("Connection complete");
				this._connected = true;
				break;

			case "disconnected":
				this._setError("Peer connection disconnected");
				this.element.load();
				break;

			case "failed":
				this._setError("Peer connection failed");
				this.element.load();
				break;
			default:
		}
	}

	/**
	 * Outbound queue depth of the data channel; bulk senders (clipboard,
	 * uploads) throttle on this so they cannot starve input and stats on the
	 * same channel.
	 * @returns
	 */
	dataChannelBufferedAmount(): number {
		return (this._send_channel && this._send_channel.readyState === 'open')
			? this._send_channel.bufferedAmount : 0;
	}

	/**
	 * Whether the data channel can carry a send right now. Bulk senders check
	 * this to report "not connected" instead of dropping into
	 * `sendDataChannelMessage`'s quiet no-op.
	 * @returns
	 */
	dataChannelOpen(): boolean {
		return this._send_channel !== null && this._send_channel.readyState === 'open';
	}

	/**
	 * Takes the data channel as it is now; the result tells whether sends
	 * still go out on it, for a transfer that a later connection's channel
	 * must not go on with.
	 */
	holdDataChannel(): () => boolean {
		const ch = this._send_channel;
		return (): boolean => ch === this._send_channel && this.dataChannelOpen();
	}

	/**
	 * Resolves once queued sends (including the asynchronous gzip queue) have
	 * reached the channel and its buffered amount is below `threshold`. Bulk
	 * senders call this between chunks; without it a burst overflows the SCTP
	 * send buffer and Chromium closes the channel with OperationError, killing
	 * the session. It resumes on the `bufferedamountlow` event rather than a
	 * poll: polling lets the buffer drain to empty between chunks, which
	 * collapses throughput, while keeping about `threshold` bytes queued keeps
	 * the pipe full and still yields the channel to input and stats. A channel
	 * that closes drains no more, so that ends the wait too.
	 * @param threshold Bytes.
	 */
	async waitForDataChannelDrain(threshold: number = 1024 * 1024): Promise<void> {
		try { await this._sendQueue; } catch (e) { /* queued send failed; proceed */ }
		const ch = this._send_channel;
		if (!ch || ch.readyState !== 'open' || ch.bufferedAmount <= threshold) return;
		ch.bufferedAmountLowThreshold = threshold;
		await new Promise((resolve: (value: void) => void): void => {
			const done = (): void => {
				ch.removeEventListener('bufferedamountlow', done);
				ch.removeEventListener('close', done);
				resolve();
			};
			ch.addEventListener('bufferedamountlow', done);
			ch.addEventListener('close', done);
			if (ch.readyState !== 'open' || ch.bufferedAmount <= threshold) done();
		});
	}

	/**
	 * Outbound queue depth of the channel pointer motion goes out on
	 * (`sendMotionMessage`), which the motion sender slows down on.
	 * @returns
	 */
	motionBufferedAmount(): number {
		const channel = this._motion_channel;
		if (channel !== null && channel.readyState === 'open') return channel.bufferedAmount;
		return this.dataChannelBufferedAmount();
	}

	/**
	 * Sends coalesced pointer motion on the unordered `pointer` channel while it
	 * is open, so a lost sample holds nothing behind it, else on the input channel.
	 * @param message
	 */
	sendMotionMessage(message: string): void {
		const channel = this._motion_channel;
		if (channel !== null && channel.readyState === 'open') {
			channel.send(message);
			return;
		}
		this.sendDataChannelMessage(message);
	}

	/**
	 * Sends a message on the data channel. Nothing is sent while the channel
	 * is not open: periodic senders fire before it opens while connecting, and
	 * reporting that would mask real failures. Without negotiated gzip the
	 * send is synchronous, so the input hot path pays no latency; with it,
	 * strings of 512 bytes or more gzip asynchronously and every send passes
	 * through an order-preserving queue so a later small message cannot
	 * overtake a large one still compressing.
	 * @param message
	 */
	sendDataChannelMessage(message: string | ArrayBuffer): void {
		if (this._send_channel === null || this._send_channel.readyState !== 'open') {
			return;
		}
		if (!this._gzTx) {
			sendOn(this._send_channel, message);
			return;
		}
		if (typeof message === 'string' && message.length >= 512) {
			this._sendQueue = this._sendQueue.then(async (): Promise<void> => {
				const buf = await new Response(new Blob([message]).stream()
					.pipeThrough(new CompressionStream('gzip'))).arrayBuffer();
				if (this._send_channel && this._send_channel.readyState === 'open') {
					this._send_channel.send(buf);
				}
			}).catch((): void => {});
		} else {
			this._sendQueue = this._sendQueue.then((): void => {
				if (this._send_channel && this._send_channel.readyState === 'open') {
					sendOn(this._send_channel, message);
				}
			}).catch((): void => {});
		}
	}


	/**
	 * Reports a gamepad disconnect as a status message.
	 * @param gp_num Gamepad slot.
	 */
	onGamepadDisconnect(gp_num: number): void {
		this._setStatus("gamepad: " + gp_num + ", disconnected");
	}

	/**
	 * Collects connection statistics from `getStats()`.
	 *
	 * `general` comes from the transport and candidate-pair reports (its
	 * `connectionType` through the selected pair's remote candidate), `video`
	 * and `audio` from the inbound-rtp reports (their `codecName` through the
	 * linked codec report; `video.decoder` reads `unknown` outside a capturing
	 * media context, the only state that exposes `decoderImplementation`), and
	 * `data` from the data-channel report; the raw
	 * reports are attached as `reports` (with the local candidates and the
	 * outbound-rtp reports of the microphone and webcam, by kind, for
	 * lib/stream-stats.ts) and `allReports`. The audio section's
	 * NetEQ concealment counters are the RED acceptance metric; Chrome reports
	 * opus+red under the codec name `opus`, so RED presence is confirmed from
	 * the SDP or the packet size, never from `codecName`.
	 * @returns The figures; rejected where the browser gives none within STATS_WAIT_MS, so no caller waits for ever.
	 */
	getConnectionStats(): Promise<ConnectionStats> {
		var pc = this.peerConnection!;
		var connectionDetails: Omit<ConnectionStats, 'reports' | 'allReports'> & Partial<ConnectionStats> = {
			general: {
				bytesReceived: 0,
				bytesSent: 0,
				connectionType: "NA",
				currentRoundTripTime: null,
				availableReceiveBandwidth: 0,
			},

			video: {
				bytesReceived: 0,
				decoder: "NA",
				frameHeight: 0,
				frameWidth: 0,
				framesPerSecond: 0,
				packetsReceived: 0,
				packetsLost: 0,
				codecName: "NA",
				jitterBufferDelay: 0,
				jitterBufferEmittedCount: 0,
			},

			audio: {
				bytesReceived: 0,
				packetsReceived: 0,
				packetsLost: 0,
				codecName: "NA",
				jitterBufferDelay: 0,
				jitterBufferEmittedCount: 0,
				concealedSamples: 0,
				concealmentEvents: 0,
				totalSamplesReceived: 0,
				packetsDiscarded: 0,
			},

			data: {
				bytesReceived: 0,
				bytesSent: 0,
				messagesReceived: 0,
				messagesSent: 0,
			}
		};

		return new Promise(function (resolve: (value: ConnectionStats) => void, reject: (reason: unknown) => void): void {
			const late = setTimeout((): void => reject(new Error("the browser gave no statistics")), STATS_WAIT_MS);
			pc.getStats().then((stats: RTCStatsReport): void => {
				clearTimeout(late);
				var reports: ConnectionReports = {
					transports: {},
					candidatePairs: {},
					selectedCandidatePairId: null,
					remoteCandidates: {},
					localCandidates: {},
					outbound: {},
					codecs: {},
					videoRTP: null,
					videoTrack: null,
					audioRTP: null,
					audioTrack: null,
					dataChannel: null,
				};

				var allReports: StatsReport[] = [];

				stats.forEach((report: StatsReport): void => {
					allReports.push(report);
					if (isStats(report, "transport")) {
						reports.transports[report.id] = report;
					} else if (isStats(report, "candidate-pair")) {
						reports.candidatePairs[report.id] = report;
						if (report.selected === true) {
							reports.selectedCandidatePairId = report.id;
						}
					} else if (isStats(report, "inbound-rtp")) {
						if (report.kind === "video") {
							reports.videoRTP = report;
						} else if (report.kind === "audio") {
							reports.audioRTP = report;
						}
					} else if (report.type === "track") {
						if (report.kind === "video") {
							reports.videoTrack = report;
						} else if (report.kind === "audio") {
							reports.audioTrack = report;
						}
					} else if (isStats(report, "data-channel")) {
						reports.dataChannel = report;
					} else if (isStats(report, "remote-candidate")) {
						reports.remoteCandidates[report.id] = report;
					} else if (isStats(report, "local-candidate")) {
						reports.localCandidates[report.id] = report;
					} else if (isStats(report, "outbound-rtp")) {
						reports.outbound[report.kind] = report;
					} else if (isStats(report, "codec")) {
						reports.codecs[report.id] = report;
					}
				});

				var videoRTP = reports.videoRTP;
				if (videoRTP !== null) {
					connectionDetails.video.bytesReceived = videoRTP.bytesReceived!;
					connectionDetails.video.decoder = videoRTP.decoderImplementation || "unknown";
					connectionDetails.video.frameHeight = videoRTP.frameHeight!;
					connectionDetails.video.frameWidth = videoRTP.frameWidth!;
					connectionDetails.video.framesPerSecond = videoRTP.framesPerSecond!;
					connectionDetails.video.packetsReceived = videoRTP.packetsReceived!;
					connectionDetails.video.packetsLost = videoRTP.packetsLost!;

					const codec = reports.codecs[videoRTP.codecId!];
					if (codec !== undefined) {
						connectionDetails.video.codecName = codec.mimeType.split("/")[1].toUpperCase();
					}
				}

				var audioRTP = reports.audioRTP;
				if (audioRTP !== null) {
					connectionDetails.audio.bytesReceived = audioRTP.bytesReceived!;
					connectionDetails.audio.packetsReceived = audioRTP.packetsReceived!;
					connectionDetails.audio.packetsLost = audioRTP.packetsLost!;
					if (audioRTP.concealedSamples !== undefined) connectionDetails.audio.concealedSamples = audioRTP.concealedSamples;
					if (audioRTP.concealmentEvents !== undefined) connectionDetails.audio.concealmentEvents = audioRTP.concealmentEvents;
					if (audioRTP.totalSamplesReceived !== undefined) connectionDetails.audio.totalSamplesReceived = audioRTP.totalSamplesReceived;
					if (audioRTP.packetsDiscarded !== undefined) connectionDetails.audio.packetsDiscarded = audioRTP.packetsDiscarded;

					const codec = reports.codecs[audioRTP.codecId!];
					if (codec !== undefined) {
						connectionDetails.audio.codecName = codec.mimeType.split("/")[1].toUpperCase();
					}
				}

				var dataChannel = reports.dataChannel;
				if (dataChannel !== null) {
					connectionDetails.data.bytesReceived = dataChannel.bytesReceived!;
					connectionDetails.data.bytesSent = dataChannel.bytesSent!;
					connectionDetails.data.messagesReceived = dataChannel.messagesReceived!;
					connectionDetails.data.messagesSent =  dataChannel.messagesSent!;
				}

				if (Object.keys(reports.transports).length > 0) {
					var transport = reports.transports[Object.keys(reports.transports)[0]];
					connectionDetails.general.bytesReceived = transport.bytesReceived!;
					connectionDetails.general.bytesSent = transport.bytesSent!;
					reports.selectedCandidatePairId = transport.selectedCandidatePairId!;
				} else if (reports.selectedCandidatePairId !== null) {
					connectionDetails.general.bytesReceived = reports.candidatePairs[reports.selectedCandidatePairId].bytesReceived!;
					connectionDetails.general.bytesSent = reports.candidatePairs[reports.selectedCandidatePairId].bytesSent!;
				}

				if (reports.selectedCandidatePairId !== null) {
					var candidatePair = reports.candidatePairs[reports.selectedCandidatePairId];
					if (candidatePair !== undefined) {
						if (candidatePair.availableIncomingBitrate !== undefined) {
							connectionDetails.general.availableReceiveBandwidth = candidatePair.availableIncomingBitrate;
						}
						if (candidatePair.currentRoundTripTime !== undefined) {
							connectionDetails.general.currentRoundTripTime = candidatePair.currentRoundTripTime;
						}
						var remoteCandidate = reports.remoteCandidates[candidatePair.remoteCandidateId];
						if (remoteCandidate !== undefined) {
							connectionDetails.general.connectionType = remoteCandidate.candidateType;
						}
					}
				}

				connectionDetails.general.packetsReceived = connectionDetails.video.packetsReceived + connectionDetails.audio.packetsReceived;
				connectionDetails.general.packetsLost = connectionDetails.video.packetsLost + connectionDetails.audio.packetsLost;

				if (reports.videoRTP !== null) {
					connectionDetails.video.jitterBufferDelay = reports.videoRTP.jitterBufferDelay!;
					connectionDetails.video.jitterBufferEmittedCount = reports.videoRTP.jitterBufferEmittedCount!;
				}

				if (reports.audioRTP !== null) {
					connectionDetails.audio.jitterBufferDelay = reports.audioRTP.jitterBufferDelay!;
					connectionDetails.audio.jitterBufferEmittedCount = reports.audioRTP.jitterBufferEmittedCount!;
				}

				resolve({ ...connectionDetails, reports, allReports });
			}).catch( (e: unknown): void => reject(e));
		});
	}

	/**
	 * Starts playback of the element. Engines refuse autoplay before a user
	 * gesture; that refusal is reported through `onplaystreamrequired` only if
	 * the request still belongs to the current connection and no newer play
	 * request has superseded it. An
	 * element whose source is the peer's stream is not reloaded: `load()` drops
	 * what it decoded, and WebKit asks for no key frame to start again from.
	 */
	playStream(): void {
		if (this._closed) return;
		const generation = ++this._playGeneration;
		if (!(this.element.srcObject instanceof MediaStream)) this.element.load();

		var playPromise = this.element.play();
		if (playPromise !== undefined) {
			playPromise.then((): void => {
				this._setDebug("Stream is playing.");
			}).catch((): void => {
				if (this._closed || generation !== this._playGeneration) return;
				if (this.onplaystreamrequired !== null) {
					this.onplaystreamrequired();
				} else {
					this._setDebug("Stream play failed and no onplaystreamrequired was bound.");
				}
			});
		}
	}

	/**
	 * Keeps a configuration that came, for this connection and the next.
	 * @param config
	 * @returns The same configuration.
	 */
	_keepConfig(config: PeerConfig): PeerConfig {
		this.rtcPeerConfig = config;
		this._configCameAt = Date.now();
		return config;
	}

	/**
	 * The configuration for a connection made now: the one the page has, or,
	 * once that is old (`configAgeMs`), the promise of a new one, as a relay
	 * refuses credentials past their lifetime. The request runs beside the
	 * signaling, over a path that may still be cut, so an offer waits for it no
	 * longer than `CONFIG_WAIT_MS` and is answered with the old one after that,
	 * as where the request fails; an answer that comes later is the next
	 * connection's. So is every one on an engine that takes no configuration
	 * once a connection is made.
	 * @returns
	 */
	_currentConfig(): PeerConfig | Promise<PeerConfig> {
		const config = this.rtcPeerConfig;
		const keep = (came: PeerConfig): PeerConfig => this._keepConfig(came);
		if (config instanceof Promise) return config.then(keep);
		this._configCameAt ??= Date.now();
		if (!this.renewPeerConfig || Date.now() - this._configCameAt < configAgeMs(config)) return config;
		this._renewal.abort();
		this._renewal = new AbortController();
		const renewed = this.renewPeerConfig(this._renewal.signal).then(keep).catch((): PeerConfig => config);
		if (!('setConfiguration' in RTCPeerConnection.prototype)) return config;
		return Promise.race([renewed, new Promise<PeerConfig>((resolve) => {
			this._offerCame = (): void => { setTimeout(resolve, CONFIG_WAIT_MS, config); };
		})]);
	}

	/**
	 * Creates the peer connection (relay-only when `forceTurn` is set) and
	 * connects the signaling client, which starts the offer/answer exchange,
	 * without waiting for a configuration still on its way.
	 * The browser asks the STUN and TURN servers for its addresses meanwhile,
	 * rather than once the offer is there, which a relay takes two round trips
	 * to answer.
	 */
	connect(): void {
		if (this._closed) return;
		if (this.forceTurn) this._setStatus("forcing use of TURN server");
		const policy: RTCConfiguration = this.forceTurn ? { iceTransportPolicy: "relay" } : {};
		const pending = this._currentConfig();
		const pc = new RTCPeerConnection(pending instanceof Promise ? policy : { ...pending, iceCandidatePoolSize: 1, ...policy });
		this.peerConnection = pc;
		this._configured = pending instanceof Promise ? pending.then((config: PeerConfig): void => {
			if (pc.signalingState === "closed") return;
			// What a connection takes once it exists; any other member is refused along with the servers.
			const { iceServers, iceTransportPolicy } = config;
			pc.setConfiguration({ iceServers, iceTransportPolicy, iceCandidatePoolSize: 1, ...policy });
		}).catch((e: unknown): void => {
			this._setError("No ICE servers: " + e);
		}) : Promise.resolve();
		this.peerConnection.ontrack = this._ontrack.bind(this);
		this.peerConnection.onicecandidate = this._onPeerICE.bind(this);
		this.peerConnection.ondatachannel = this._onPeerdDataChannel.bind(this);

		this.peerConnection.onconnectionstatechange = (): void => {
			this._handleConnectionStateChange(this.peerConnection!.connectionState);
			this._setConnectionState(this.peerConnection!.connectionState);
		};

		this.signaling.peer_id = this.peer_id;
		this.signaling.connect();
	}

	/** Ends the connection for good: the microphone, the media, and the signaling socket, with none of it reported as a drop. */
	close(): void {
		this._closed = true;
		void this.setMicrophone(false);
		this.signaling.leave();
		if (this.peerConnection !== null) {
			this.peerConnection.onconnectionstatechange = null;
			this.peerConnection.close();
		}
	}

	/**
	 * Resets the connection: forgets the cursor cache, closes the data channel
	 * and the peer connection, and reconnects, after a three-second pause when
	 * signaling was not stable. A microphone or camera that is on stays open for
	 * the next connection (`_resumeUplinks`).
	 */
	reset(): void {
		this._playGeneration++;
		this.cursor_cache = new Map();
		this._uplinksReserved = false;

		var signalState = this.peerConnection!.signalingState;
		if (this._send_channel !== null && this._send_channel.readyState === "open") {
			this._send_channel.close();
		}
		if (this.peerConnection !== null) this.peerConnection.close();
		if (signalState !== "stable") {
			setTimeout((): void => {
					this.connect();
			}, 3000);
		} else {
			this.connect();
		}
	}
}
