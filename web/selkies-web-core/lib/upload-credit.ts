/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/**
 * An upload sent on the server's credit, over a WebSocket of its own.
 *
 * A body posted over HTTP is the browser's to send: megabytes of it stand in
 * the client's kernel and first hop, and everything else the page sends waits
 * behind them. Here the page has no more on the way than the server last told
 * it to, so an upload fills the path and leaves no queue in it, on any server
 * kernel and whatever would buffer a body between them
 * (`crates/selkies/src/files/upload_socket.rs`, which has the messages, and
 * `credit.rs`, which has what the server reads from them).
 *
 * It runs in a worker (`upload-worker.ts`): credit comes back every few
 * milliseconds, and answered on the page it would wait for a frame's decode or
 * a dashboard's render and leave the path idle meanwhile. The file is read
 * ahead in blocks, never whole, and no more than BUFFERED_BYTES of it wait in
 * the socket: on a path that loses packets the server lifts the limit, and the
 * browser would take in all the page has. Files one after the other share a socket, and
 * with it the window the last one found.
 * @module
 */

import { refusalOf } from './upload-answer.ts';

/** What the page asks the worker to upload. */
export interface CreditUpload {
    /** The socket's URL. */
    url: string;
    /** Destination path. */
    path: string;
    /** The file. */
    file: Blob;
}

/**
 * What the worker reports: the bytes of the file the server has, that it has
 * them all and hands them on, the end, a failure, or that no socket opened,
 * which leaves the upload to a POST.
 */
export type CreditReport =
    | { type: 'progress'; arrived: number }
    | { type: 'delivering'; waits: boolean }
    | { type: 'done' }
    | { type: 'error'; message: string }
    | { type: 'refused' };

/** Bytes read from the file at a time. */
const BLOCK_BYTES = 1024 * 1024;
/** Blocks held read ahead of what is sent. */
const BLOCKS_AHEAD = 4;
/** Bytes the browser may hold unsent, past which the page waits, and how long until it looks again. */
const BUFFERED_BYTES = 4 * 1024 * 1024;
const BUFFERED_MS = 5;
/** Bytes of the page's clock ahead of each message's. */
const STAMP_BYTES = 8;
/** A socket the server has not spoken on by then is one a proxy holds. */
const OPEN_TIMEOUT_MS = 5000;
/** How long of its pace the page may send at once after a time with nothing to send. */
const PACE_BURST_MS = 5;
/**
 * How long of it the page may make up for where a timer that held bytes back
 * was late, as a busy client's are: what is not made up for is sent slower
 * than the path carries, and the server takes that for the path's rate.
 */
const PACE_LATE_MS = 25;
/** The least time between two progress reports. */
const PROGRESS_MS = 100;

/**
 * A number field of a server message.
 * @param message The message.
 * @param field The field's name.
 * @returns Its value, 0 where it has none.
 */
function numberOf(message: object, field: string): number {
    const value: unknown = Reflect.get(message, field);
    return typeof value === 'number' ? value : 0;
}

/** An upload under way: its file, read in blocks ahead of what is sent. */
interface Sending {
    upload: CreditUpload;
    blocks: Uint8Array[];
    /** Bytes of the first block already sent. */
    taken: number;
    read: number;
    sent: number;
    reading: boolean;
}

/**
 * Creates the sender of one page's uploads, which takes them one at a time.
 * @param report Receives each report; an upload's last is one of `done`,
 *     `error`, and `refused`, and the next may follow it.
 * @returns Starts an upload.
 */
export function createCreditSender(report: (report: CreditReport) => void): (upload: CreditUpload) => void {
    let socket: WebSocket | null = null;
    let current: Sending | null = null;
    /** Credit and bytes sent, both since the socket opened. */
    let limit = 0;
    let out = 0;
    let messageBytes = 0;
    /** Bytes a millisecond the server has the page send at most, 0 for no limit. */
    let pace = 0;
    /** Bytes the pace allows now, and when that was counted. */
    let allowed = 0;
    let allowedAt = 0;
    let paced = 0;
    /** Whether the pace is what holds the page back. */
    let held = false;
    let reportedAt = 0;

    const end = (last: CreditReport): void => {
        if (!current) return;
        current = null;
        report(last);
    };

    /** Lets go of the socket, whose events no longer count. */
    const drop = (last: CreditReport): void => {
        const old = socket;
        socket = null;
        old?.close();
        end(last);
    };

    /**
     * Takes the next bytes of the read blocks.
     * @param from The upload.
     * @param into Filled with them.
     */
    const take = (from: Sending, into: Uint8Array): void => {
        for (let filled = 0; filled < into.length;) {
            const block = from.blocks[0];
            const part = block.subarray(from.taken, from.taken + into.length - filled);
            into.set(part, filled);
            filled += part.length;
            from.taken += part.length;
            if (from.taken === block.length) {
                from.blocks.shift();
                from.taken = 0;
            }
        }
    };

    /**
     * Sends what the credit, the read blocks, the browser's buffer, and the
     * pace allow, and comes back for what the last two hold. All of the credit
     * goes, in a short message where it is no whole number of them: what is
     * kept back the server waits for.
     */
    const send = (): void => {
        const from = current;
        if (!from || !socket || messageBytes <= 0) return;
        clearTimeout(paced);
        const now = performance.now();
        const most = pace * (held ? PACE_LATE_MS : PACE_BURST_MS);
        allowed = Math.min(Math.max(most, 2 * messageBytes), allowed + (now - allowedAt) * pace);
        allowedAt = now;
        held = false;
        while (out < limit && from.sent < from.upload.file.size) {
            const bytes = Math.min(messageBytes, limit - out, from.upload.file.size - from.sent);
            if (from.sent + bytes > from.read) break;
            if (socket.bufferedAmount >= BUFFERED_BYTES) {
                paced = self.setTimeout(resume, BUFFERED_MS);
                break;
            }
            if (pace > 0 && allowed < bytes) {
                held = true;
                paced = self.setTimeout(resume, (bytes - allowed) / pace);
                break;
            }
            const message = new Uint8Array(STAMP_BYTES + bytes);
            take(from, message.subarray(STAMP_BYTES));
            new DataView(message.buffer).setFloat64(0, performance.now(), true);
            socket.send(message);
            from.sent += bytes;
            allowed -= bytes;
            out += bytes;
        }
    };

    /**
     * Reads a file ahead of what is sent, a block at a time.
     * @param from The upload.
     */
    const readAhead = async (from: Sending): Promise<void> => {
        if (from.reading) return;
        from.reading = true;
        const { file, path } = from.upload;
        try {
            while (current === from && from.read < file.size && from.blocks.length < BLOCKS_AHEAD) {
                const block = new Uint8Array(await file.slice(from.read, from.read + BLOCK_BYTES).arrayBuffer());
                if (block.length === 0) throw new Error('the file ended early');
                from.blocks.push(block);
                from.read += block.length;
                send();
            }
        } catch (error) {
            if (current === from) drop({ type: 'error', message: `cannot read ${path}: ${error instanceof Error ? error.message : String(error)}` });
        } finally {
            from.reading = false;
        }
    };

    /** Goes on with what a timer held, and reads what that makes room for. */
    const resume = (): void => {
        send();
        if (current) void readAhead(current);
    };

    /**
     * Opens the upload on the socket, which the server has spoken on.
     * @param from The upload.
     */
    const open = ({ upload: { path, file } }: Sending): void => {
        socket?.send(JSON.stringify({ path, size: file.size, at: performance.now() }));
        send();
    };

    /**
     * Opens a socket for the current upload.
     * @param url Its URL.
     */
    const connect = (url: string): void => {
        const opened = new WebSocket(url);
        const opening = setTimeout((): void => {
            if (socket === opened) drop({ type: 'refused' });
        }, OPEN_TIMEOUT_MS);
        socket = opened;
        limit = 0;
        out = 0;
        messageBytes = 0;
        pace = 0;
        opened.onmessage = (event: MessageEvent<unknown>): void => {
            if (socket !== opened) return;
            const message: unknown = JSON.parse(String(event.data));
            if (typeof message !== 'object' || message === null) return;
            if ('error' in message) {
                drop({ type: 'error', message: refusalOf({ status: numberOf(message, 'status'), body: JSON.stringify({ message: message.error }) }) });
                return;
            }
            if ('delivering' in message) {
                if (current) report({ type: 'delivering', waits: 'waits' in message && message.waits === true });
                return;
            }
            if ('done' in message) {
                end({ type: 'done' });
                return;
            }
            const greeting = limit === 0;
            limit = numberOf(message, 'limit');
            messageBytes = numberOf(message, 'message');
            pace = numberOf(message, 'pace') / 1000;
            if (!current) return;
            if (greeting) {
                clearTimeout(opening);
                open(current);
            } else {
                send();
            }
            void readAhead(current);
            const now = performance.now();
            if (now - reportedAt >= PROGRESS_MS) {
                reportedAt = now;
                // What was out before this file is the server's already.
                report({ type: 'progress', arrived: Math.max(0, numberOf(message, 'arrived') - (out - current.sent)) });
            }
        };
        opened.onclose = (): void => {
            clearTimeout(opening);
            if (socket !== opened) return;
            drop(limit > 0 ? { type: 'error', message: `network error uploading ${current?.upload.path ?? ''}` } : { type: 'refused' });
        };
    };

    return (upload: CreditUpload): void => {
        current = { upload, blocks: [], taken: 0, read: 0, sent: 0, reading: false };
        if (socket) open(current);
        else connect(upload.url);
        void readAhead(current);
    };
}
