/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Bulk messages out of datagrams: the shards of each put together, the lost
 * ones rebuilt from its parity, and what the parity does not cover asked for
 * again (`crates/selkies-wt/src/repair.rs` has the code and the header).
 *
 * The socket worker holds this module by source (`?raw`), so it imports
 * nothing and declares every name it uses.
 * @module
 */

/** First byte of a datagram that carries a shard. */
export const SHARD_OPCODE = 0x0A;
/** Bytes ahead of a shard's own. */
const SHARD_HEADER_BYTES = 19;
/** The code's x of parity shard 0, past every data shard's. */
const SHARD_PARITY_X = 160;
/** How long a shard may run behind those sent after it before it counts as lost, in ms. */
const SHARD_REORDER_MS = 4;
/** The largest message taken in shards. */
const SHARD_MESSAGE_MAX = 32 * 1024 * 1024;
/** The messages put together at once; past it a peer sends nonsense. */
const SHARD_MESSAGES_MAX = 512;

/** Powers and logarithms of GF(2^8) modulo 0x11D. */
const SHARD_EXP = new Uint8Array(512);
const SHARD_LOG = new Uint8Array(256);
for (let i = 0, x = 1; i < 255; i++) {
    SHARD_EXP[i] = SHARD_EXP[i + 255] = x;
    SHARD_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11D;
}

/** The inverse of an element that is not 0. */
function shardInverse(a: number): number {
    return SHARD_EXP[255 - SHARD_LOG[a]];
}

/** What data shard `data` counts toward parity shard `parity`. */
function shardCoefficient(parity: number, data: number): number {
    return shardInverse((SHARD_PARITY_X + parity) ^ data);
}

/** Adds `factor` times `from` to `to`; `from` may be shorter, its rest zeros. */
function shardAdd(to: Uint8Array, from: Uint8Array, factor: number): void {
    if (!factor) return;
    const by = SHARD_LOG[factor];
    for (let i = 0; i < from.length; i++) if (from[i]) to[i] ^= SHARD_EXP[by + SHARD_LOG[from[i]]];
}

/**
 * Fills in a block's lost data shards from as many of its parity shards.
 * @param data The data shards by place, null where lost; filled in.
 * @param parity The parity shards that came, with their numbers; used up.
 * @param size A shard's bytes.
 * @returns Whether they were enough.
 */
export function rebuildShards(data: (Uint8Array | null)[], parity: { number: number; bytes: Uint8Array }[], size: number): boolean {
    const gone = data.flatMap((shard, place) => (shard ? [] : [place]));
    if (gone.length === 0) return true;
    if (parity.length < gone.length) return false;
    const rows = parity.slice(0, gone.length).map(({ number, bytes }) => {
        const sum = new Uint8Array(size);
        sum.set(bytes);
        data.forEach((shard, place) => { if (shard) shardAdd(sum, shard, shardCoefficient(number, place)); });
        return { of: Uint8Array.from(gone, (place) => shardCoefficient(number, place)), sum };
    });
    for (let i = 0; i < gone.length; i++) {
        const pivot = rows.findIndex((row, at) => at >= i && row.of[i] !== 0);
        if (pivot < 0) return false;
        [rows[i], rows[pivot]] = [rows[pivot], rows[i]];
        const by = SHARD_LOG[shardInverse(rows[i].of[i])];
        for (const part of [rows[i].of, rows[i].sum]) {
            for (let j = 0; j < part.length; j++) if (part[j]) part[j] = SHARD_EXP[by + SHARD_LOG[part[j]]];
        }
        rows.forEach((row, at) => {
            const factor = row.of[i];
            if (at === i || !factor) return;
            shardAdd(row.of, rows[i].of, factor);
            shardAdd(row.sum, rows[i].sum, factor);
        });
    }
    gone.forEach((place, i) => { data[place] = rows[i].sum; });
    return true;
}

/** One block of a message being put together. */
interface ShardBlock {
    data: (Uint8Array | null)[];
    parity: { number: number; bytes: Uint8Array }[];
    /** Data shards that came, and the parity shards that were sent. */
    came: number;
    extra: number;
    /** The furthest place that came: what is missing before it is lost or late. */
    last: number;
    whole: boolean;
}

/** A message being put together. */
interface ShardMessage {
    number: number;
    controls: number;
    length: number;
    blocks: (ShardBlock | undefined)[];
    /** When its last shard came, and when what is missing was last asked for. */
    at: number;
    asked: number;
    asks: number;
}

/** What is missing of a message: the block and the shard's place, for each. */
export interface ShardsMissing {
    number: number;
    /** Empty to ask for all of the message. */
    places: [number, number][];
}

/** Puts messages together from their shards, in whatever order these come. */
export class ShardJoiner {
    /** Shards a parity shard stood in for, and shards asked for again. */
    rebuilt = 0;
    again = 0;
    /** The path's round trip in ms, as the server's QUIC last measured it. */
    roundTrip = 100;
    _messages = new Map<number, ShardMessage>();
    /** The first number nothing was seen of. */
    _next = 0;
    /** The first number not known to be sent whole: of those under it nothing is on its way any more. */
    _sent = 0;
    _onMessage: (number: number, controls: number, data: ArrayBuffer) => void;

    /** Whether a message is on its way or missing. */
    get waits(): boolean {
        return this._messages.size > 0;
    }

    /** @param onMessage Takes each message once it is whole. */
    constructor(onMessage: (number: number, controls: number, data: ArrayBuffer) => void) {
        this._onMessage = onMessage;
    }

    /**
     * Takes one datagram.
     * @param datagram Its bytes, `SHARD_OPCODE` first; kept, not copied.
     * @param now The time in ms.
     * @returns False once more messages went missing in a row than are put together: nothing would come of those behind.
     */
    push(datagram: Uint8Array, now: number): boolean {
        if (datagram.byteLength <= SHARD_HEADER_BYTES) return true;
        const view = new DataView(datagram.buffer, datagram.byteOffset, SHARD_HEADER_BYTES);
        const number = view.getUint32(1);
        const length = view.getUint32(9);
        const [place, have, extra] = [view.getUint8(14), view.getUint8(15), view.getUint8(16)];
        if (!have || place >= have + extra || length > SHARD_MESSAGE_MAX) return true;
        if (!this._upTo(number, now)) return false;
        this._take(number, view, datagram.subarray(SHARD_HEADER_BYTES), now);
        return true;
    }

    /** Takes one shard of a message expected. */
    _take(number: number, view: DataView, bytes: Uint8Array, now: number): void {
        const [blockAt, place, have, extra] = [view.getUint8(13), view.getUint8(14), view.getUint8(15), view.getUint8(16)];
        const message = this._messages.get(number);
        if (!message) return;
        message.at = now;
        message.length = view.getUint32(9);
        message.controls = view.getUint32(5);
        this.roundTrip = view.getUint16(17);
        const block = message.blocks[blockAt] ??= { data: new Array<Uint8Array | null>(have).fill(null), parity: [], came: 0, extra, last: -1, whole: false };
        if (block.whole || block.data.length !== have) return;
        block.last = Math.max(block.last, place);
        if (place < have) {
            if (block.data[place]) return;
            block.data[place] = bytes;
            block.came++;
        } else {
            if (block.parity.some((p) => p.number === place - have)) return;
            block.parity.push({ number: place - have, bytes });
        }
        if (block.came + block.parity.length < have) return;
        this.rebuilt += have - block.came;
        // Only a message's last shard is shorter than the rest, and a parity shard never is.
        const size = Math.max(...block.data.map((s) => s?.byteLength ?? 0), ...block.parity.map((p) => p.bytes.byteLength));
        if (!rebuildShards(block.data, block.parity, size)) return;
        block.whole = true;
        this._finish(message, size);
    }

    /**
     * Drops a message that came whole another way.
     * @param number Its number.
     * @param now The time in ms.
     */
    done(number: number, now: number): void {
        this._upTo(number, now);
        this._messages.delete(number);
    }

    /**
     * The server has sent all messages under `mark`, and none since.
     * @param mark The number of the next one.
     * @param now The time in ms.
     * @returns False as `push` does.
     */
    sent(mark: number, now: number): boolean {
        if (((mark - this._sent) | 0) <= 0) return true;
        this._sent = mark;
        return this._upTo((mark - 1) >>> 0, now);
    }

    /** Expects every message up to `number`, which all were sent: those of which nothing comes are missing whole. */
    _upTo(number: number, now: number): boolean {
        if (((number - this._next) | 0) > SHARD_MESSAGES_MAX) return false;
        for (; ((number - this._next) | 0) >= 0; this._next = (this._next + 1) >>> 0) {
            this._messages.set(this._next, { number: this._next, controls: 0, length: -1, blocks: [], at: now, asked: 0, asks: 0 });
        }
        return true;
    }

    /** Hands a message over once every block of it is whole. */
    _finish(message: ShardMessage, size: number): void {
        let have = 0;
        for (let i = 0; i < message.blocks.length; i++) {
            const block = message.blocks[i];
            if (!block?.whole) return;
            have += block.data.length;
        }
        if (have * size < message.length) return;
        const whole = new Uint8Array(message.length);
        let at = 0;
        for (const block of message.blocks) for (const shard of block?.data ?? []) {
            if (!shard) return;
            whole.set(shard.subarray(0, Math.min(shard.byteLength, message.length - at)), at);
            at += Math.min(size, message.length - at);
        }
        this._messages.delete(message.number);
        this._onMessage(message.number, message.controls, whole.buffer);
    }

    /**
     * What to ask for again: of each message that later shards have passed for
     * longer than datagrams run out of order, the lost shards its parity does
     * not cover, and one to spare, twice as many the second time, and then all
     * that is missing. Asked again after a round trip and a half. Where nothing
     * of a message came, or of a block of it, all of it is asked for.
     * @param now The time in ms.
     * @returns The requests, empty where nothing is due.
     */
    missing(now: number): ShardsMissing[] {
        const due: ShardsMissing[] = [];
        const newest = (this._next - 1) >>> 0;
        for (const message of this._messages.values()) {
            if (now - message.at < SHARD_REORDER_MS) continue;
            if (message.asks && now - message.asked < 1.5 * this.roundTrip + 10) continue;
            const passed = message.number !== newest || ((this._sent - message.number) | 0) > 0;
            const places: [number, number][] = [];
            message.blocks.forEach((block, i) => {
                if (!block || block.whole) return;
                // Shards behind the furthest that came may still be on their way in the newest message.
                const sent = passed || i < message.blocks.length - 1 ? block.data.length + block.extra : block.last + 1;
                const late = block.data.length + block.extra - sent;
                const short = block.data.length - block.came - block.parity.length - late;
                if (short <= 0) return;
                // Some to spare, parity shards among them: what took these may take the answer.
                const came = new Set(block.parity.map((p) => block.data.length + p.number));
                for (let place = 0, left = message.asks > 1 ? sent : short * (message.asks + 1) + 1; place < sent && left > 0; place++) {
                    if (block.data[place] || came.has(place)) continue;
                    places.push([i, place]);
                    left--;
                }
            });
            // Whole blocks of it, or its end, of which nothing came.
            const blank = passed && (message.length < 0 || places.length === 0);
            if (!places.length && !blank) {
                // The newest message's end was lost: nothing came behind it to say so.
                if (passed || now - message.at < this.roundTrip / 2 + 30) continue;
            }
            message.asks++;
            message.asked = now;
            this.again += places.length;
            due.push({ number: message.number, places: blank ? [] : places });
        }
        return due;
    }
}
