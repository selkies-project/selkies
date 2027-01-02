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
 * Signaling client for the WebRTC transport.
 *
 * Speaks the line protocol of the server's signaling WebSocket. `HELLO
 * <peer type> <json>` registers the client, the JSON carrying its type, slot,
 * strict-viewer flag, secure-mode token, display id, display position, tab,
 * the start rate congestion control last held its display at, and the
 * session's resume key;
 * `SESSION server`, sent right behind it, asks for the server peer and is
 * answered with `SESSION_OK <peer id>`; from then on the SDP and the ICE
 * candidates travel as `<peer id> {"sdp": ...}` and `<peer id> {"ice": ...}`
 * lines, and `ERROR ...` lines report server-side failures. The server always
 * offers and the client answers.
 *
 * A socket cut while the app's media still runs (`resumable`) reopens at
 * once with the same resume key: the server, which holds a cut client's
 * session for a few seconds, answers `RESUMED <peer id>` and the session
 * carries on, the peer connection untouched (`onresumed`); a plain `HELLO`
 * (the hold ran out, or a server that holds none) starts a new session as
 * after any drop.
 *
 * A failed or dropped connection retries RETRY_FIRST_MS later, each further
 * failure twice as far out up to RETRY_MAX_MS; the fourth consecutive failure
 * hands over to `onfatalretry` (or reloads the page) so the browser re-runs
 * HTTP authentication.
 * @module
 */

import { browserId, pageTabId, randomId, recalledCcStart } from './util.ts';
import { type Fields, fields, isRecord, numberOr, oneOf, stringOr } from './narrow.ts';


/** First signaling retry after a failure, doubled per failure up to RETRY_MAX_MS. */
const RETRY_FIRST_MS = 400;
/** The description types a peer sends. */
const SDP_TYPES: readonly RTCSdpType[] = ['offer', 'answer', 'pranswer', 'rollback'];
const RETRY_MAX_MS = 1000;

/**
 * Connection to the signaling server, delivering SDP and ICE to callbacks.
 *
 * Callbacks are assigned as properties: `onstatus`, `ondebug`, and `onerror`
 * receive messages, `onsdp` an `RTCSessionDescription`, `onice` an
 * `RTCIceCandidate`, `ondisconnect` whether the app should reconnect,
 * `onshowalert` a reason to show the user and whether it is a verdict on this
 * client (4000) rather than another's connection, `onfatalretry` replaces the
 * page reload after repeated failures, `resumable` says whether a cut
 * socket's session is worth resuming, and `onresumed` follows a resume.
 */
export class WebRTCSignaling {
    /**
     * Answers, before the hello, which codec names this engine decodes at
     * 4:4:4, so the server offers 4:2:0 to a client without them rather
     * than a profile it paints nothing of; unset, the hello says nothing
     * and the server takes the client at its word.
     */
    capabilities: (() => Promise<string[]>) | null = null;

    /**
     * Answers, before the hello, which formats this engine decodes at 10
     * bits, a codec name for 4:2:0 and the name with `444` after it for
     * 4:4:4, so the server offers 8 bits to a client without them; unset,
     * the hello says nothing.
     */
    tenBitCapabilities: (() => Promise<string[]>) | null = null;

    /**
     * Returns the [width, height] the page's first resize will ask for,
     * which the server starts the primary's capture at, or null where the
     * page sends none; unset, the hello says nothing.
     */
    pageSize: (() => [number, number] | null) | null = null;

    /** Local peer id, set by the WebRTC client before `connect`. */
    peer_id = 1;

    _ws_conn: WebSocket | null = null;

    /** Signaling WebSocket URL. */
    _server: URL;

    onstatus: ((message: string) => void) | null = null;

    /**
     * Called instead of the page reload after repeated connect failures,
     * so the app may inspect the endpoint before reloading.
     */
    onfatalretry: (() => void | Promise<void>) | null = null;

    onerror: ((message: string) => void) | null = null;

    ondebug: ((message: string) => void) | null = null;

    onice: ((ice: RTCIceCandidate) => void) | null = null;

    onsdp: ((sdp: RTCSessionDescription) => void) | null = null;

    /** Called with whether the app should reconnect. */
    ondisconnect: ((reconnect: boolean) => void) | null = null;

    /** Whether the session of a cut socket is worth resuming (its media runs on). */
    resumable: (() => boolean) | null = null;

    /** Called once the session of a cut socket carries on over a new one. */
    onresumed: (() => void) | null = null;

    /** The key the hello names; a new session gets a new one. */
    resume_key = randomId();

    /** A resume under way, and the lines it holds back until the server answers it. */
    _resuming = false;
    _resume_lines: string[] = [];

    /** `'disconnected'`, `'connecting'`, or `'connected'`. */
    state = 'disconnected';

    retry_count = 0;

    /**
     * Pending retry timer; a failed handshake fires both `error` and
     * `close`, and both funnel into this one scheduled retry.
     */
    _retry_timer: ReturnType<typeof setTimeout> | null = null;

    /** Failures since the socket last opened, which set the next retry's delay. */
    _backoff = 0;

    /** Stops the current socket's events reaching this client (`reconnect`). */
    _forget_socket: () => void = () => {};

    /**
     * Set by `disconnect` so a locally requested close is not treated as
     * a server-side drop needing recovery.
     */
    _intentional_close = false;

    currRes: number[] | null = null;

    peer_type = "client";

    /** `'viewer'` or `'controller'`. */
    client_type: string | null;

    server_peer_id: string | null = null;

    client_slot: number | number[] | null;

    client_strict_viewer: boolean;

    client_token: string | undefined;

    display_id: string;

    display_position: string;

    onshowalert: ((message: string, verdict: boolean) => void) | null = null;

    /**
     * @param server Signaling WebSocket URL.
     * @param client_type `'controller'` or `'viewer'`.
     * @param client_slot Client slot the server assigns per display.
     * @param client_strict_viewer Whether a viewer may never gain control.
     * @param client_token Secure-mode session token; the server matches
     *     it against the active mouse+keyboard token to grant a viewer
     *     read-write collaboration.
     * @param display_id Display this client drives, `'primary'` by
     *     default; the server scopes controller and slot uniqueness per display
     *     so a secondary display never evicts the primary.
     * @param display_position Where a secondary display sits relative
     *     to the primary in the extended desktop, `'right'` by default.
     */
    constructor(server: URL, client_type: string | null, client_slot: number | number[] | null, client_strict_viewer: boolean, client_token: string | undefined, display_id: string, display_position: string) {
        this._server = server;
        this.client_type = client_type;
        this.client_slot = client_slot;
        this.client_strict_viewer = client_strict_viewer;
        this.client_token = client_token;
        this.display_id = display_id || 'primary';
        this.display_position = display_position || 'right';

        // The network coming back retries at once rather than at the next rung.
        window.addEventListener('online', () => {
            if (!this._retry_timer) return;
            clearTimeout(this._retry_timer);
            this._retry_timer = null;
            this._backoff = 0;
            this.retry_count--;
            this._scheduleRetry();
        });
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

    /** Forwards a remote description to `onsdp`. */
    _setSDP(sdp: RTCSessionDescription): void {
        if (this.onsdp !== null) {
            this.onsdp(sdp);
        }
    }

    /** Forwards a remote ICE candidate to `onice`. */
    _setICE(icecandidate: RTCIceCandidate): void {
        if (this.onice !== null) {
            this.onice(icecandidate);
        }
    }

    /**
     * Registers with the server once the socket opens: sends `HELLO` with
     * the client metadata and resets the retry count. The request for a
     * session follows at once, as the server reads the lines in turn and its
     * answer to the first decides nothing here, except where it resumes. The
     * codec probes can finish after a reconnect, so both lines belong to the
     * socket that opened.
     */
    async _onServerOpen(): Promise<void> {
        const socket = this._ws_conn;
        this.state = 'connected';
        const meta: Record<string, unknown> = {
            'client_type': this.client_type,
            'client_slot': this.client_slot,
            'client_strict_viewer': this.client_strict_viewer,
            'client_token': this.client_token,
            'display_id': this.display_id,
            'display_position': this.display_position,
            'client_tab_id': pageTabId(),
            'client_browser_id': browserId(),
            'cc_start_kbps': recalledCcStart(this.display_id),
            'resume_key': this.resume_key,
        };
        if (this.capabilities) {
            try { meta.fullcolor_codecs = await this.capabilities(); } catch (e) { /* the server takes silence as decodable */ }
        }
        if (this.tenBitCapabilities) {
            try { meta.tenbit_codecs = await this.tenBitCapabilities(); } catch (e) { /* the server takes silence as decodable */ }
        }
        if (this.pageSize) {
            try {
                const size = this.pageSize();
                if (size) meta.page_size = size;
            } catch (e) { /* the server then waits for the first resize */ }
        }
        if (!socket || socket !== this._ws_conn || socket.readyState !== WebSocket.OPEN) return;
        socket.send(`HELLO ${this.peer_type} ${JSON.stringify(meta)}`);
        this._setStatus("Registering with server, peer type: " + this.peer_type + ", client type: " + this.client_type);
        this.retry_count = 0;
        this._backoff = 0;
        if (!this._resuming) this._setupCall();
    }

    /**
     * Schedules one reconnect, RETRY_FIRST_MS after the first failure and
     * twice as far out after each further one up to RETRY_MAX_MS; a timer
     * already pending absorbs the second of the paired `error` and `close`
     * events.
     *
     * After three failed retries the credentials have most likely expired and
     * the upgrade is being rejected, so the page reloads for the browser to
     * re-run HTTP authentication, unless `onfatalretry` is set to let the app
     * probe the endpoint first (for a server-side transport mode change, say).
     */
    _scheduleRetry(): void {
        if (this._retry_timer) return;
        this.retry_count++;
        const delay = Math.min(RETRY_FIRST_MS * 2 ** this._backoff, RETRY_MAX_MS);
        this._backoff++;
        this._retry_timer = setTimeout(() => {
            this._retry_timer = null;
            if (this.retry_count > 3) {
                if (this.onfatalretry !== null) {
                    void this.onfatalretry();
                } else {
                    window.location.reload();
                }
            } else {
                this.connect();
            }
        }, delay);
    }

    /**
     * Starts the retry cycle over, for an app whose `onfatalretry` found the
     * server not answering: the next connect on the delay the failures so far
     * set, and the next cycle ending in `onfatalretry` again.
     */
    retry(): void {
        this.retry_count = 0;
        this._scheduleRetry();
    }

    /**
     * Socket error: retries a handshake that failed with the socket already
     * closed. Any other is followed by the close event, which decides, and a
     * retry beside the reconnect it makes would open a second socket.
     */
    _onServerError(): void {
        this._setStatus("Connection error, retrying.");
        if (this.state === 'connecting' && this._ws_conn!.readyState === this._ws_conn!.CLOSED) {
            this._scheduleRetry();
        }
    }

    /** Asks the server for a session with its server peer. */
    _setupCall(): void {
        this._setStatus("Initiating session with server.");
        this._ws_conn!.send(`SESSION server`);
    }

    /**
     * Dispatches a server line: `HELLO` (registered; during a resume, the
     * server held none, so a new one starts), `RESUMED <peer id>` (the
     * session carries on), `SESSION_OK <peer id>` (session established),
     * `ERROR ...` (the missing server peer is retried after a second), and
     * otherwise a `<peer id> {"sdp": ...}` or `<peer id> {"ice": ...}` line.
     * @param event
     */
    _onServerMessage(event: MessageEvent): void {
        if (typeof event.data !== 'string') {
            this._setError("server message is not text");
            return;
        }
        const data = event.data;
        this._setDebug("server message: " + data);

        if (data === "HELLO") {
            if (this._resuming) {
                this._setStatus("Session not resumed; starting a new one.");
                this.reconnect();
                return;
            }
            this._setStatus("Registered with server.");
            return;
        }

        if (data.startsWith("RESUMED ")) {
            this._setStatus("Session resumed.");
            this.server_peer_id = data.split(" ")[1];
            this._resuming = false;
            for (const line of this._resume_lines.splice(0)) this._ws_conn!.send(line);
            if (this.onresumed !== null) this.onresumed();
            return;
        }

        if (data.startsWith("SESSION_OK")) {
            this._setStatus("Session established with server.");
            this.server_peer_id = data.split(" ")[1];
            return;
        }

        if (data.startsWith("ERROR")) {
            if (data === "ERROR peer server not found") {
                this._setError("Server not found. Retrying...");
                const socket = this._ws_conn;
                setTimeout(() => {
                    if (this._ws_conn === socket && socket?.readyState === WebSocket.OPEN) this._setupCall();
                }, 1000);
            }
            return;
        }

        let msg: Fields;
        try {
            msg = fields(JSON.parse(data.substring(data.indexOf(' ') + 1)));
        } catch (e) {
            if (e instanceof SyntaxError) {
                this._setError("error parsing message as JSON: " + data);
            } else {
                this._setError("failed to parse message: " + data);
            }
            return;
        }

        const sdp = fields(msg.sdp);
        const sdpType = oneOf(sdp.type, SDP_TYPES);
        if (msg.sdp != null && sdpType) {
            this._setSDP(new RTCSessionDescription({ type: sdpType, sdp: stringOr(sdp.sdp) }));
        } else if (msg.ice != null && isRecord(msg.ice)) {
            const ice = msg.ice;
            const icecandidate = new RTCIceCandidate({
                candidate: stringOr(ice.candidate),
                sdpMid: stringOr(ice.sdpMid),
                sdpMLineIndex: numberOr(ice.sdpMLineIndex),
                usernameFragment: stringOr(ice.usernameFragment),
            });
            this._setICE(icecandidate);
        } else {
            this._setError("unhandled JSON message: " + msg);
        }
    }

    /**
     * Socket closed. A close during the handshake (the upgrade was rejected,
     * say) schedules the retry itself, since the paired `error` event is not
     * guaranteed to observe `readyState` CLOSED. Afterwards the close code
     * decides: 4000 is a verdict on this client and shows the server's
     * reason; 4001 means another live connection superseded this session,
     * and auto-reconnecting would make the two pages evict each other
     * forever, so it stays down and tells the user; a clean close that
     * `disconnect` requested reports `ondisconnect(false)`; any other close
     * the server made, the 1001 of a server going away (stopping,
     * restarting, or switching transport) among them, reports
     * `ondisconnect(true)` so the app recovers like the WebSocket transport
     * (reconnect, and repeated failures reload for re-authentication), unless
     * the app's media runs on (`resumable`): then the socket reopens at once
     * to resume the session.
     * @param event
     */
    _onServerClose(event: CloseEvent): void {
        if (this.state === 'connecting') {
            this.state = 'disconnected';
            this._scheduleRetry();
            return;
        }
        this.state = 'disconnected';
        this._setError("Server closed connection.");
        const intentional = this._intentional_close;
        this._intentional_close = false;
        if (this.ondisconnect !== null) {
            if (event.code === 4000) {
                if (this.onshowalert !== null) this.onshowalert(event.reason, true);
            } else if (event.code === 4001) {
                if (this.onshowalert !== null) {
                    this.onshowalert(event.reason || 'Session superseded by a new connection. Reload to take over.', false);
                }
            } else if ((event.code === 1000 || event.code === 1001) && intentional) {
                this.ondisconnect(false);
            } else if (this.resumable !== null && this.resumable()) {
                console.log("Signaling socket cut; resuming the session.");
                this._resuming = true;
                this.connect();
            } else {
                console.log("Reconnecting due to server-side connection closure.");
                this.resume_key = randomId();
                this.ondisconnect(true);
            }
        }
    }

    /**
     * Opens the signaling socket; registration, the session request, and the
     * SDP and ICE exchange follow from the socket events.
     */
    connect(): void {
        this.state = 'connecting';
        this._setStatus("Connecting to server.");

        this._ws_conn = new WebSocket(this._server);
        let live = true;
        this._forget_socket = () => { live = false; };
        const own = <E extends Event>(handler: (event: E) => void) => (event: E): void => { if (live) handler.call(this, event); };

        this._ws_conn.addEventListener('open', own(this._onServerOpen as (event: Event) => void));
        this._ws_conn.addEventListener('error', own(this._onServerError as (event: Event) => void));
        this._ws_conn.onmessage = (event: MessageEvent): void => { if (live) this._onServerMessage(event); };
        this._ws_conn.addEventListener('close', own(this._onServerClose));
    }

    /**
     * Starts a new session, under a new resume key, in place of one whose
     * media path failed while this socket stayed up, or one whose hold on the
     * server ran out before a resume: the socket is closed without waiting for its close
     * (which a dead path can hold back for a long time), whatever it still
     * reports is ignored, among it the 4001 the server's newest-wins sends a
     * holder it had not reaped yet, and `ondisconnect(true)` has the app
     * reconnect as after a server-side drop.
     */
    reconnect(): void {
        this.leave();
        this.resume_key = randomId();
        this._resuming = false;
        this._resume_lines = [];
        if (this.ondisconnect !== null) this.ondisconnect(true);
    }

    /** Closes the socket for good and reports nothing more, its close included. */
    leave(): void {
        this._forget_socket();
        if (this._retry_timer) {
            clearTimeout(this._retry_timer);
            this._retry_timer = null;
        }
        try { if (this._ws_conn) this._ws_conn.close(); } catch (e) { /* already closing */ }
        this.state = 'disconnected';
    }

    /** Closes the socket; the close is reported as `ondisconnect(false)`, not as a drop. */
    disconnect(): void {
        this._intentional_close = true;
        this._ws_conn!.close();
    }

    /**
     * Sends a local ICE candidate to the server peer.
     * @param ice
     */
    sendICE(ice: RTCIceCandidate): void {
        this._setDebug("sending ice candidate: " + JSON.stringify(ice));
        this._send(`${this.server_peer_id} ${JSON.stringify({ 'ice': ice })}`);
    }

    /**
     * Sends the local description (the answer) to the server peer.
     * @param sdp
     */
    sendSDP(sdp: RTCSessionDescriptionInit): void {
        this._setDebug("sending local sdp: " + JSON.stringify(sdp));
        this._send(`${this.server_peer_id} ${JSON.stringify({ 'sdp': sdp })}`);
    }

    /** Sends a session line, or holds it for the server's answer to a resume under way. */
    _send(line: string): void {
        if (this._resuming) this._resume_lines.push(line);
        else this._ws_conn!.send(line);
    }
}
