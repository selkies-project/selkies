/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session socket over WebTransport, with a WebSocket's face.
 *
 * The messages are the WebSocket's own; only what carries them differs
 * (`crates/selkies-wt/src/frame.rs` has the framing, `wt/link.rs` what goes
 * where). Control messages, both ways, share one stream this end opens. Each
 * bulk message (a video frame, a JPEG stripe, padding) comes in datagrams with
 * parity (`webtransport-repair.ts`) or on a stream of its own, and audio in
 * datagrams, so a lost packet holds up the frame it was part of at most.
 *
 * A WebSocket hands everything over in the order it was sent, and the page
 * relies on that where one message changes how the next is read. `LaneOrder`
 * keeps that much of it: bulk messages in their own order, each after the
 * control messages sent before it, and control messages after the bulk ones
 * sent before them, but for those the server marked as standing alone. A ping
 * is answered in its place in that order, so its pong says what a WebSocket's
 * does: everything sent before it arrived.
 *
 * The socket worker holds this module by source (`?raw`) behind the one it
 * imports from, whose names it finds there.
 * @module
 */
import { ShardJoiner, SHARD_OPCODE } from './webtransport-repair.ts';

/** What a framed message is, its first byte (`wt::frame::Kind`). */
const WT_TEXT = 1;
const WT_BINARY = 2;
const WT_PING = 3;
const WT_PONG = 4;
const WT_CLOSE = 5;
const WT_AGAIN = 6;
const WT_QUIET = 7;
/**
 * Bytes ahead of a framed message: the kind, a u32 length, and a u32 mark. This
 * end's mark is the bulk messages it has handed over, which the server then
 * keeps no longer to send again.
 */
const WT_HEADER = 9;
/** Bytes ahead of a bulk message on its stream: the lane and two u32 counts. */
const WT_LANE_HEADER = 9;
/** The lane byte of a message handed over as it comes: audio over a datagram's size. */
const WT_LANE_LOOSE = 1;
/** The largest message taken, as the server sends none near it. */
const WT_MESSAGE_MAX = 64 * 1024 * 1024;
/**
 * Datagrams the browser keeps for this end to read; Chromium keeps one by
 * default, and the server sends a few at once after any pause of the path.
 */
const WT_DATAGRAMS_KEPT = 4096;
/** How often lost shards are looked for, in ms, and for how long after the last message came whole: a still screen sends none. */
const WT_ASK_MS = 4;
const WT_ASK_IDLE_MS = 1000;
/** The most shards one request names (`wt::frame::AGAIN_MAX`); missing more, all are asked for. */
const WT_AGAIN_MAX = 1024;
/** A ping and its answer, a datagram of this byte: on a stream either would wait behind messages not read yet. */
const WT_OPCODE_HERE = 0x0B;
/** What the session is closed with where the page means to come back, so the server keeps its keys down for it (`CODE_CUT`). */
const WT_CODE_CUT = 1;
/** How long nothing may come before the server is pinged, how often it is then, and how long before the session counts as silent, in ms. */
const WT_QUIET_MS = 1000;
const WT_LOOK_MS = 250;
const WT_SILENT_MS = 2000;
/** The pings a trial sends, and how many of them have to be answered: a path that lets a handshake through may carry little after it. */
const WT_TRIAL_PINGS = 8;
const WT_TRIAL_ANSWERS = 5;
/** How long the server has for its offer, in ms. */
const WT_OFFER_MS = 3000;
/** First bytes of the messages that leave another way than the control stream. */
const WT_OPCODE_MIC = 0x02;
const WT_OPCODE_WEBCAM = 0x06;

/** What `/api/webtransport` answers. */
export interface WebTransportOffer {
    /** The UDP port, null for the page's own. */
    port: number | null;
    /** SHA-256 hashes, in hex, of the certificates the server may present. */
    hashes: string[];
    /** The one-time path that stands for this page. */
    ticket: string;
}

/**
 * The server's answer as an offer.
 * @param answer The parsed answer.
 * @returns The offer, or null for anything else.
 */
function wtOffer(answer: unknown): WebTransportOffer | null {
    if (typeof answer !== 'object' || answer === null) return null;
    const port = 'port' in answer && typeof answer.port === 'number' ? answer.port : null;
    const hashes = 'hashes' in answer && Array.isArray(answer.hashes) ? answer.hashes.filter((hash) => typeof hash === 'string') : [];
    const ticket = 'ticket' in answer && typeof answer.ticket === 'string' ? answer.ticket : '';
    return ticket ? { port, hashes, ticket } : null;
}

/**
 * A signal that aborts after `ms`, without `AbortSignal.timeout`: Chrome has
 * that from 103, and WebTransport to a certificate named by its hash from 100.
 * @param ms How long the signal waits.
 * @returns The signal.
 */
function wtWithin(ms: number): AbortSignal {
    const controller = new AbortController();
    setTimeout(() => controller.abort(), ms);
    return controller.signal;
}

/**
 * Opens the line kept beside a session: a WebSocket that says nothing. The
 * system closes it for a browser that is killed and tells nobody of the
 * session, so by its end the server knows to let go of the keys that were down
 * (`crates/selkies/src/wt/line.rs`).
 * @param offerUrl The server's `/api/webtransport`.
 * @param ticket The ticket the session was opened with.
 * @returns The line, or null where none can be had.
 */
function wtLine(offerUrl: string, ticket: string): WebSocket | null {
    const url = new URL(offerUrl);
    url.protocol = url.protocol === 'http:' ? 'ws:' : 'wss:';
    url.pathname += '/line';
    url.search = '';
    try {
        return new WebSocket(url.href, ['selkies', `selkies.line.${ticket}`]);
    } catch (e) {
        return null;
    }
}

/** A control message waiting for its turn, or handed over ahead of it. */
interface WaitingControl {
    kind: number;
    mark: number;
    data: Uint8Array | null;
}

/** Whether count `a` has reached count `b`, both u32 that wrap. */
function wtReached(a: number, b: number): boolean {
    return ((a - b) | 0) >= 0;
}

/** Puts what the streams bring back into the order the page needs. */
export class LaneOrder {
    /** The bulk and the control messages handed over. */
    bulks = 0;
    controls = 0;
    _bulk = new Map<number, { controls: number; data: ArrayBuffer }>();
    _control: WaitingControl[] = [];
    _onBulk: (data: ArrayBuffer) => void;
    _onControl: (kind: number, data: Uint8Array) => void;

    /**
     * @param onBulk Takes each bulk message in its turn.
     * @param onControl Takes each control message in its turn.
     */
    constructor(onBulk: (data: ArrayBuffer) => void, onControl: (kind: number, data: Uint8Array) => void) {
        this._onBulk = onBulk;
        this._onControl = onControl;
    }

    /**
     * Takes a bulk message as its stream ends.
     * @param number Its number in the lane.
     * @param controls The control messages sent before it.
     * @param data The message.
     */
    bulk(number: number, controls: number, data: ArrayBuffer): void {
        this._bulk.set(number, { controls, data });
        this._drain();
    }

    /**
     * Whether a bulk message is waiting for its turn.
     * @param number Its number in the lane.
     */
    holds(number: number): boolean {
        return this._bulk.has(number);
    }

    /**
     * Takes a control message as it comes off its stream.
     * @param kind What it is.
     * @param mark The bulk messages sent before it; 0 waits for nothing.
     * @param data Its payload.
     */
    control(kind: number, mark: number, data: Uint8Array): void {
        const alone = mark === 0;
        this._control.push({ kind, mark, data: alone ? null : data });
        if (alone) this._onControl(kind, data);
        this._drain();
    }

    /** Hands over every control message still waiting: no more bulk will come. */
    flush(): void {
        const left = this._control;
        this._control = [];
        for (const { kind, data } of left) if (data) this._onControl(kind, data);
    }

    /** Hands over all that waits for nothing any more. */
    _drain(): void {
        for (;;) {
            const control = this._control[0];
            if (control && (!control.data || wtReached(this.bulks, control.mark))) {
                this._control.shift();
                if (control.kind === WT_TEXT || control.kind === WT_BINARY) this.controls = (this.controls + 1) >>> 0;
                if (control.data) this._onControl(control.kind, control.data);
                continue;
            }
            const bulk = this._bulk.get(this.bulks);
            if (bulk && wtReached(this.controls, bulk.controls)) {
                this._bulk.delete(this.bulks);
                this.bulks = (this.bulks + 1) >>> 0;
                this._onBulk(bulk.data);
                continue;
            }
            return;
        }
    }
}

/** Joins a stream's bytes into its framed messages. */
export class FrameJoiner {
    _chunks: Uint8Array[] = [];
    _held = 0;

    /**
     * Takes the stream's next bytes.
     * @param chunk The bytes.
     * @param onFrame Called with each message they complete.
     * @throws On a length no message has.
     */
    push(chunk: Uint8Array, onFrame: (kind: number, mark: number, data: Uint8Array) => void): void {
        this._chunks.push(chunk);
        this._held += chunk.byteLength;
        while (this._held >= WT_HEADER) {
            const head = this._peek(WT_HEADER);
            const view = new DataView(head.buffer, head.byteOffset, WT_HEADER);
            const size = view.getUint32(1);
            if (size > WT_MESSAGE_MAX) throw new Error(`a message of ${size} bytes`);
            if (this._held < WT_HEADER + size) return;
            const kind = view.getUint8(0);
            const mark = view.getUint32(5);
            const whole = this._peek(WT_HEADER + size);
            this._chunks = [whole.subarray(WT_HEADER + size)];
            this._held -= WT_HEADER + size;
            onFrame(kind, mark, whole.subarray(WT_HEADER, WT_HEADER + size));
        }
    }

    /** The first `size` bytes held, and all else of the chunks joined for them, as one array. */
    _peek(size: number): Uint8Array {
        if (this._chunks[0].byteLength >= size) return this._chunks[0];
        const joined = new Uint8Array(this._held);
        let at = 0;
        for (const chunk of this._chunks) { joined.set(chunk, at); at += chunk.byteLength; }
        this._chunks = [joined];
        return joined;
    }
}

/**
 * Bytes of a hex string.
 * @param hex Two digits a byte.
 * @returns The bytes.
 */
function wtFromHex(hex: string): Uint8Array<ArrayBuffer> {
    const out = new Uint8Array(hex.length >> 1);
    for (let i = 0; i < out.length; i++) out[i] = Number.parseInt(hex.slice(2 * i, 2 * i + 2), 16);
    return out;
}

/** The datagram stream as engines name its parts: the newer names, then those they replaced. */
interface WtDatagrams {
    readonly readable: ReadableStream<Uint8Array>;
    readonly writable?: WritableStream<Uint8Array>;
    createWritable?(): WritableStream<Uint8Array>;
    readonly maxDatagramSize: number;
    incomingMaxBufferedDatagrams?: number;
    incomingHighWaterMark?: number;
}

/** A session socket on a WebTransport session, driven as a WebSocket is. */
export class WebTransportSocket {
    /** `WebSocket.CONNECTING`, `OPEN`, `CLOSING` or `CLOSED`. */
    readyState = 0;
    binaryType = 'arraybuffer';
    /** Bytes handed over and not yet taken by the browser's QUIC. */
    bufferedAmount = 0;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: string | ArrayBuffer }) => void) | null = null;
    onerror: ((ev: object) => void) | null = null;
    onclose: ((ev: { code: number; reason: string; wasClean: boolean }) => void) | null = null;
    /**
     * Called as a bulk message has arrived whole, ahead of its turn, with
     * whether it is the newest to: what the path delivered, which the frame
     * acks and the byte count are to say, where the turn also waits for a
     * lost packet of an earlier one.
     */
    onarrival: ((data: ArrayBuffer, newest: boolean) => void) | null = null;
    /**
     * Called with true where an open session went silent, and with false where
     * it speaks again. A session outlives an outage, so its owner ends it, once
     * another connection has opened where this one says nothing.
     */
    onsilence: ((silent: boolean) => void) | null = null;
    /** Called as a trial's connection stands, whose control stream waits for `begin`. */
    onready: (() => void) | null = null;
    /** The line kept beside the session (`wtLine`). */
    line: WebSocket | null = null;
    _session: WebTransport;
    _order: LaneOrder;
    _control: WritableStreamDefaultWriter<Uint8Array> | null = null;
    _datagrams: WritableStreamDefaultWriter<Uint8Array> | null = null;
    _webcam: Promise<WritableStreamDefaultWriter<Uint8Array>> | null = null;
    _newest = -1;
    _shards = new ShardJoiner((number, controls, data) => this._arrived(number, controls, data));
    _asking: ReturnType<typeof setInterval> | null = null;
    /** When a message was last on its way. */
    _waited = 0;
    _closing: { code: number; reason: string } | null = null;
    /** Reads what the open session brings, until `listen` has started it. */
    _read: (() => void) | null = null;
    /** When anything last came, when that was last looked at, and whether the session was silent then. */
    _heard = 0;
    _looked = 0;
    _silent = false;
    _watching: ReturnType<typeof setInterval> | null = null;
    _trial: boolean;
    /** The answers a trial's pings had. */
    _answers = 0;

    /**
     * @param session The session, open or opening, none of it read yet.
     * @param trial Whether the path is tried first (`holds`): the server takes a
     *     session for a page's connection from its control stream on, which is
     *     then opened by `begin`.
     */
    constructor(session: WebTransport, trial = false) {
        this._trial = trial;
        this._session = session;
        this._order = new LaneOrder((data) => this._deliver(data), (kind, data) => this._onControl(kind, data));
        this._session.closed.then(
            () => this._end(true),
            () => this._end(false),
        );
        this._session.ready.then(() => this._open()).catch(() => this._fail());
    }

    /**
     * Queues one message. Text and most binary ones share the control stream,
     * in order; a microphone packet goes as a datagram, and webcam frames on a
     * stream of their own, so neither holds up input.
     * @param data The message.
     */
    send(data: string | ArrayBuffer | ArrayBufferView): void {
        if (this.readyState !== 1) return;
        if (typeof data === 'string') {
            this._write(WT_TEXT, new TextEncoder().encode(data));
            return;
        }
        const bytes = data instanceof ArrayBuffer ? new Uint8Array(data)
            : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
        if (bytes[0] === WT_OPCODE_MIC && this._datagrams && bytes.byteLength <= this._session.datagrams.maxDatagramSize) {
            this._datagrams.write(bytes).catch(() => {});
            return;
        }
        if (bytes[0] === WT_OPCODE_WEBCAM) {
            this._webcam ??= this._session.createUnidirectionalStream().then((stream: WritableStream<Uint8Array>) => stream.getWriter());
            const framed = this._framed(WT_BINARY, bytes);
            this._count(framed.byteLength, this._webcam.then((writer) => writer.write(framed)));
            return;
        }
        this._write(WT_BINARY, bytes);
    }

    /**
     * Ends the session once what was sent before has gone.
     * @param code Close code, 1000 by default.
     * @param reason Close reason.
     */
    close(code = 1000, reason = ''): void {
        if (this.readyState >= 2) return;
        const opened = this.readyState === 1;
        this.readyState = 2;
        this._closing = { code, reason };
        const text = new TextEncoder().encode(reason);
        const payload = new Uint8Array(2 + text.byteLength);
        new DataView(payload.buffer).setUint16(0, code);
        payload.set(text, 2);
        const end = (): void => { try { this._session.close(); } catch (e) { /* it never opened */ } };
        if (!opened || !this._control) { end(); return; }
        this._control.write(this._framed(WT_CLOSE, payload)).then(end, end);
    }

    /** Sets the datagrams up, and opens the control stream unless this is a trial. */
    async _open(): Promise<void> {
        const datagrams: WtDatagrams = this._session.datagrams;
        if ('incomingMaxBufferedDatagrams' in datagrams) datagrams.incomingMaxBufferedDatagrams = WT_DATAGRAMS_KEPT;
        else datagrams.incomingHighWaterMark = WT_DATAGRAMS_KEPT;
        const writable = datagrams.createWritable ? datagrams.createWritable() : datagrams.writable;
        this._datagrams = writable ? writable.getWriter() : null;
        if (!this._trial) { await this.begin(); return; }
        this._readDatagrams(datagrams.readable).catch(() => {});
        if (this.onready) this.onready();
    }

    /**
     * Whether the path of a trial carries what is sent on it, both ways.
     * @returns True where enough of its pings were answered, after two seconds.
     */
    async holds(): Promise<boolean> {
        for (let sent = 0; sent < WT_TRIAL_PINGS && this.readyState === 0; sent++) {
            this._ping();
            await new Promise((resolve) => { setTimeout(resolve, WT_LOOK_MS); });
        }
        return this.readyState === 0 && this._answers >= WT_TRIAL_ANSWERS;
    }

    /** Opens the control stream, and leaves the reading of what comes to `listen`. */
    async begin(): Promise<void> {
        const datagrams: WtDatagrams = this._session.datagrams;
        const control: { readable: ReadableStream<Uint8Array>; writable: WritableStream<Uint8Array> } = await this._session.createBidirectionalStream();
        this._control = control.writable.getWriter();
        // The server learns of the stream from its first bytes, and speaks first on it.
        this._write(WT_PONG, new Uint8Array(0));
        if (this.readyState !== 0) return;
        this.readyState = 1;
        this._heard = this._looked = performance.now();
        this._watching = setInterval(() => this._look(performance.now()), WT_LOOK_MS);
        this._read = () => {
            this._readControl(control.readable).catch(() => this._fail());
            this._readStreams().catch(() => {});
            if (!this._trial) this._readDatagrams(datagrams.readable).catch(() => {});
        };
        if (this.onopen) this.onopen();
    }

    /**
     * Starts reading an open session, once its owner has set its handlers: the
     * server speaks first, and what it said waits in the streams until then.
     */
    listen(): void {
        const read = this._read;
        this._read = null;
        if (read) read();
    }

    /** Asks the server for a sign of life. */
    _ping(): void {
        if (this._datagrams) this._datagrams.write(Uint8Array.of(WT_OPCODE_HERE)).catch(() => {});
    }

    /**
     * Says so where the path died without a word, which QUIC itself takes the
     * idle limit to say. A still screen is quiet too, so the server is pinged
     * first, more often than a lossy path loses.
     * @param now The time in ms.
     */
    _look(now: number): void {
        // Not looked at for a while, the machine having slept: the server gets its time anew.
        if (now - this._looked > WT_SILENT_MS / 2) this._heard = now;
        this._looked = now;
        const quiet = now - this._heard;
        if (this.readyState !== 1) return;
        if (quiet >= WT_QUIET_MS) this._ping();
        const silent = quiet >= (this._silent ? WT_QUIET_MS : WT_SILENT_MS);
        if (silent === this._silent) return;
        this._silent = silent;
        if (this.onsilence) this.onsilence(silent);
    }

    /** Reads the control stream to its end, which is the session's. */
    async _readControl(readable: ReadableStream<Uint8Array>): Promise<void> {
        const reader = readable.getReader();
        const joiner = new FrameJoiner();
        for (;;) {
            const { value, done } = await reader.read();
            if (done) return;
            this._heard = performance.now();
            joiner.push(value, (kind, mark, data) => {
                if (kind === WT_QUIET) {
                    if (this._shards.sent(mark, performance.now())) this._startAsking();
                    else this._fail();
                } else if (kind === WT_CLOSE) {
                    this._order.flush();
                    this._onControl(kind, data);
                } else {
                    this._order.control(kind, mark, data);
                }
            });
        }
    }

    /** Reads each stream the server opens to its end, all at once. */
    async _readStreams(): Promise<void> {
        const streams: ReadableStream<unknown> = this._session.incomingUnidirectionalStreams;
        const reader = streams.getReader();
        for (;;) {
            const { value, done } = await reader.read();
            if (done) return;
            if (value instanceof ReadableStream) this._readBulk(value).catch(() => {});
        }
    }

    /** Reads one message off a stream of its own. */
    async _readBulk(stream: ReadableStream<unknown>): Promise<void> {
        const reader = stream.getReader();
        const chunks: Uint8Array[] = [];
        let size = 0;
        for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            if (!(value instanceof Uint8Array)) continue;
            this._heard = performance.now();
            chunks.push(value);
            size += value.byteLength;
        }
        if (size < WT_LANE_HEADER) return;
        const whole = new Uint8Array(size);
        let at = 0;
        for (const chunk of chunks) { whole.set(chunk, at); at += chunk.byteLength; }
        const data = whole.buffer.slice(WT_LANE_HEADER);
        if (whole[0] === WT_LANE_LOOSE) { this._deliver(data); return; }
        const head = new DataView(whole.buffer, 1, 8);
        this._arrived(head.getUint32(0), head.getUint32(4), data);
    }

    /** Takes a bulk message that came whole, once however often it did. */
    _arrived(number: number, controls: number, data: ArrayBuffer): void {
        this._shards.done(number, performance.now());
        if (wtReached(number, this._order.bulks) && !this._order.holds(number)) {
            const newest = this._newest < 0 || !wtReached(this._newest, number);
            if (newest) this._newest = number;
            if (this.onarrival) this.onarrival(data, newest);
            this._order.bulk(number, controls, data);
        }
    }

    /** Looks for lost shards from now on, until none has been on its way for a while: the server sends some. */
    _startAsking(): void {
        if (this._asking !== null || this.readyState === 3) return;
        this._waited = performance.now();
        this._asking = setInterval(() => this._ask(), WT_ASK_MS);
    }

    /** Asks the server for the shards that are due to be asked for. */
    _ask(): void {
        const now = performance.now();
        if (this._shards.waits) this._waited = now;
        else if (this._asking !== null && now - this._waited > WT_ASK_IDLE_MS) {
            clearInterval(this._asking);
            this._asking = null;
        }
        for (const missing of this._shards.missing(now)) {
            const { number } = missing;
            const places = missing.places.length > WT_AGAIN_MAX ? [] : missing.places;
            const payload = new Uint8Array(4 + 2 * places.length);
            new DataView(payload.buffer).setUint32(0, number);
            places.forEach(([block, place], i) => { payload[4 + 2 * i] = block; payload[5 + 2 * i] = place; });
            this._write(WT_AGAIN, payload);
        }
    }

    /** Reads audio and shards, in whatever order they come. */
    async _readDatagrams(readable: ReadableStream<Uint8Array>): Promise<void> {
        const reader = readable.getReader();
        for (;;) {
            const { value, done } = await reader.read();
            if (done) return;
            const now = this._heard = performance.now();
            if (value[0] === SHARD_OPCODE) {
                this._startAsking();
                if (!this._shards.push(value, now)) this._fail();
                continue;
            }
            if (value[0] === WT_OPCODE_HERE) { this._answers++; continue; }
            const copy = new Uint8Array(value.byteLength);
            copy.set(value);
            this._deliver(copy.buffer);
        }
    }

    /** Hands the page one binary message. */
    _deliver(data: ArrayBuffer): void {
        if (this.onmessage && this.readyState === 1) this.onmessage({ data });
    }

    /** Runs one control message. */
    _onControl(kind: number, data: Uint8Array): void {
        if (kind === WT_TEXT) {
            const text = new TextDecoder().decode(data);
            if (this.onmessage && this.readyState === 1) this.onmessage({ data: text });
        } else if (kind === WT_BINARY) {
            const copy = new Uint8Array(data.byteLength);
            copy.set(data);
            this._deliver(copy.buffer);
        } else if (kind === WT_PING) {
            this._write(WT_PONG, data);
        } else if (kind === WT_CLOSE) {
            const code = data.byteLength >= 2 ? new DataView(data.buffer, data.byteOffset, 2).getUint16(0) : 1005;
            this._closing ??= { code, reason: new TextDecoder().decode(data.subarray(2)) };
            this._end(true);
        }
    }

    /** One framed message as the control stream takes it. */
    _framed(kind: number, payload: Uint8Array): Uint8Array {
        const framed = new Uint8Array(WT_HEADER + payload.byteLength);
        framed[0] = kind;
        const head = new DataView(framed.buffer);
        head.setUint32(1, payload.byteLength);
        head.setUint32(5, this._order.bulks);
        framed.set(payload, WT_HEADER);
        return framed;
    }

    /** Writes one message to the control stream. */
    _write(kind: number, payload: Uint8Array): void {
        if (!this._control) return;
        const framed = this._framed(kind, payload);
        this._count(framed.byteLength, this._control.write(framed));
    }

    /** Counts `size` bytes as buffered until `written` settles. */
    _count(size: number, written: Promise<void>): void {
        this.bufferedAmount += size;
        const gone = (): void => { this.bufferedAmount -= size; };
        written.then(gone, gone);
    }

    /** Gives up a session that did not open, or whose streams broke. */
    _fail(): void {
        this._end(false);
    }

    /** Tells the socket's end once. */
    _end(clean: boolean): void {
        if (this.readyState === 3) return;
        this.readyState = 3;
        if (this._asking !== null) clearInterval(this._asking);
        if (this._watching !== null) clearInterval(this._watching);
        const close = this._closing;
        try { this._session.close(close ? undefined : { closeCode: WT_CODE_CUT, reason: '' }); } catch (e) { /* it never opened */ }
        if (this.line) this.line.close();
        if (this.onclose) this.onclose({ code: close ? close.code : 1006, reason: close ? close.reason : '', wasClean: clean && !!close });
    }
}

/**
 * What became of asking for a session: it is open; the server offers none; it
 * made its offer and nothing came of it, the network carrying no UDP; or the
 * server was not reached at all.
 */
export type WebTransportOutcome = 'opened' | 'none' | 'blocked' | 'unreached';

/** A session the entry page began before the core was here, and when, by this worker's clock. */
export interface EarlySession {
    at: number;
    session: Promise<WebTransport | null>;
    /** The ticket it was opened with, once the server gave one. */
    ticket?: string;
}

/**
 * Waits for a session to open.
 * @param socket The session's socket.
 * @param patience How long it may take, in ms.
 * @returns Whether it opened, ended, or was given up late.
 */
function wtOpens(socket: WebTransportSocket, patience: number): Promise<'opened' | 'ended' | 'late'> {
    return new Promise((resolve) => {
        const late = setTimeout(() => {
            socket.onopen = socket.onready = socket.onclose = null;
            socket.close();
            resolve('late');
        }, patience);
        socket.onopen = socket.onready = () => { clearTimeout(late); socket.onopen = socket.onready = null; resolve('opened'); };
        socket.onclose = () => { clearTimeout(late); resolve('ended'); };
    });
}

/**
 * Asks the page's server for a session and opens it.
 * @param offerUrl The server's `/api/webtransport` with the page's query.
 * @param headers The credentials the page's API calls carry.
 * @param patience How long the session may take to open once offered, in ms;
 *     up to twice as long where the offer was long in coming, as a handshake
 *     that lost a packet takes more round trips.
 * @param trial Whether the session has to show first that its path carries it (`WebTransportSocket.holds`).
 * @param early A session begun already, taken where it opens; one the server let go of meanwhile is asked for anew.
 * @returns The open socket, which hands over nothing until `listen`, a trial's to be begun before that, or none, and why.
 */
export async function openWebTransport(offerUrl: string, headers: Record<string, string>, patience: number, trial = false, early?: EarlySession): Promise<{ session: WebTransportSocket | null; outcome: WebTransportOutcome }> {
    if (typeof WebTransport === 'undefined') return { session: null, outcome: 'blocked' };
    let expired = false;
    const begun = early ? await Promise.race([
        early.session.then((session) => {
            if (expired && session) session.close();
            return session;
        }),
        new Promise<null>((resolve) => { setTimeout(() => { expired = true; resolve(null); }, WT_OFFER_MS); }),
    ]) : null;
    if (early && begun) {
        const socket = new WebTransportSocket(begun);
        // Its patience ran while the core loaded.
        const came = await wtOpens(socket, Math.max(early.at + patience - performance.now(), WT_LOOK_MS));
        if (came === 'opened') {
            if (early.ticket) socket.line = wtLine(offerUrl, early.ticket);
            return { session: socket, outcome: 'opened' };
        }
        // One that stood until the server let it go for want of the core says nothing against the network.
        const stood = came === 'ended' && await begun.ready.then(() => true, () => false);
        if (!stood) return { session: null, outcome: 'blocked' };
    }
    const asked = performance.now();
    let offer: WebTransportOffer | null;
    try {
        // A POST: browsers name the page's origin on it, which the session's request has to match.
        const answer = await fetch(offerUrl, { method: 'POST', headers, cache: 'no-store', signal: wtWithin(WT_OFFER_MS) });
        offer = answer.status === 200 ? wtOffer(await answer.json()) : null;
    } catch (e) {
        return { session: null, outcome: 'unreached' };
    }
    if (!offer) return { session: null, outcome: 'none' };
    const took = performance.now() - asked;
    const page = new URL(offerUrl);
    const host = offer.port === null ? page.host : `${page.hostname}:${offer.port}`;
    try {
        const socket = new WebTransportSocket(new WebTransport(`https://${host}/${offer.ticket}`, {
            serverCertificateHashes: offer.hashes.map((hash) => ({ algorithm: 'sha-256', value: wtFromHex(hash) })),
            congestionControl: 'low-latency',
        }), trial);
        if (await wtOpens(socket, patience + Math.min(6 * took, patience)) !== 'opened') return { session: null, outcome: 'blocked' };
        if (trial && !await socket.holds()) {
            socket.onclose = null;
            socket.close();
            return { session: null, outcome: 'blocked' };
        }
        socket.line = wtLine(offerUrl, offer.ticket);
        return { session: socket, outcome: 'opened' };
    } catch (e) {
        return { session: null, outcome: 'blocked' };
    }
}
