/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * When a session copy is written to the local clipboard. Engines decide
 * whether a clipboard write may happen at the moment it is asked for --
 * Chromium wants the page focused, Firefox and WebKit a recent user
 * activation -- and a multi-megabyte image is still crossing the link by the
 * time the user has gone to paste it, so the write is asked for at the
 * payload's first frame with its data still to come. A payload that repeats
 * what the client holds, or that a newer one supersedes, withdraws its write
 * and leaves the local clipboard as it was, and a write the engine refused
 * waits for the next gesture only while nothing newer was asked for since.
 *
 * The engine is modeled by its rule alone: a write asked for while the page is
 * not allowed to is refused; one asked for while it is lands once its data
 * settle and it has encoded them, allowed or not by then. Decoding and digests
 * run in the real worker.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { ClipboardWorkerBridge } from '../../web/selkies-web-core/lib/clipboard-worker-bridge.ts';
import { readDecoded, readDigest } from '../../web/selkies-web-core/lib/clipboard-replies.ts';
import type { ClipboardSync, IncomingClipboard } from '../../web/selkies-web-core/lib/clipboard-sync.ts';
import type { Waiter, WorkerReply, WorkerRequest, WorkerScope } from './clipboard_worker.ts';
import type { StandIn } from './stand_in.ts';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';

const pending = new Map<number, Waiter>();
let nextId = 0;
const workerScope: WorkerScope = {
    postMessage: (msg) => {
        const waiter = pending.get(msg.id);
        if (!waiter) return;
        pending.delete(msg.id);
        if (msg.success) waiter.resolve(msg);
        else waiter.reject(new Error(msg.error));
    },
};
Object.assign(globalThis, { self: workerScope });
// A classic script with no exports, loaded for the handler it leaves on `self`.
const WORKER: string = '../../web/selkies-web-core/clipboard-worker.ts';
await import(WORKER);

/** The worker bridge's surface, answered in-process by the real worker. */
function ask(action: string, payload: WorkerRequest['payload'], extra: Partial<WorkerRequest> = {}): Promise<WorkerReply> {
    const id = ++nextId;
    return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject });
        workerScope.onmessage!({ data: { id, action, payload, ...extra } });
    });
}
const worker: Pick<ClipboardWorkerBridge, 'decode' | 'hashBytes' | 'decodeStream'> = {
    decode: (b64, mimeType) => ask('DECODE_FROM_B64', b64, { mimeType }).then(readDecoded),
    hashBytes: (buf) => ask('HASH_BYTES', buf).then(readDigest),
    decodeStream(mimeType) {
        const id = ++nextId;
        workerScope.onmessage!({ data: { id, action: 'DECODE_BEGIN', mimeType } });
        return {
            push: (b64) => workerScope.onmessage!({ data: { id, action: 'DECODE_CHUNK', payload: b64 } }),
            finish: () => new Promise<WorkerReply>((resolve, reject) => {
                pending.set(id, { resolve, reject });
                workerScope.onmessage!({ data: { id, action: 'DECODE_END' } });
            }).then(readDecoded),
            abort: () => workerScope.onmessage!({ data: { id, action: 'DECODE_ABORT' } }),
        };
    },
};

/** A listener as the stand-in window calls it. */
type Listener = (event: StandIn<Event>) => void;

/** A clipboard item as the module builds one: the data of each type, awaited when written. */
class FakeClipboardItem {
    items: Record<string, Blob | Promise<Blob>>;
    types: string[];
    constructor(items: Record<string, Blob | Promise<Blob>>) { this.items = items; this.types = Object.keys(items); }
}

const listeners: Record<string, Listener[]> = {};
Object.assign(globalThis, {
    window: {
        isSecureContext: true,
        addEventListener: (type: string, fn: Listener) => { (listeners[type] ||= []).push(fn); },
    } satisfies StandIn<Window>,
    document: { hidden: false, addEventListener: () => {} } satisfies StandIn<Document>,
    ClipboardItem: FakeClipboardItem,
});
/** A user gesture on the page. */
function gesture(type = 'keydown'): void {
    for (const fn of listeners[type] || []) fn({ type });
}

const engine: { allowed: boolean; encode: (values: Record<string, Blob>) => Promise<void> } = {
    allowed: true, encode: () => Promise.resolve(),
};
const local: { value: string | Record<string, Blob> } = { value: 'what the user had' };
const writes: Array<{ outcome: string }> = [];
Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
        clipboard: {
            async write(items) {
                const entry = { outcome: 'pending' };
                writes.push(entry);
                if (!engine.allowed) {
                    entry.outcome = 'refused';
                    throw new DOMException('Document is not focused.', 'NotAllowedError');
                }
                // The module builds its items from the class installed above.
                const item = items[0];
if (!(item instanceof FakeClipboardItem)) throw new Error('the module wrote an item of another class');
                const values: Record<string, Blob> = {};
                try {
                    for (const type of item.types) values[type] = await item.items[type];
                } catch (_) {
                    entry.outcome = 'rejected';
                    // Chromium reports data that never came as an activation error.
                    throw new DOMException('Promises were rejected.', 'NotAllowedError');
                }
                await engine.encode(values);
                entry.outcome = 'landed';
                local.value = values;
            },
        },
    } satisfies StandIn<Navigator>,
});

const {
    createClipboardSync, createDeferredClipboardWriter, createIncomingClipboard, digestedPayload,
} = await import('../../web/selkies-web-core/lib/clipboard-sync.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [clip-incoming] ${label}  ${String(detail)}`);
}

const tick = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 20));

/** `bytes` in base64. */
function base64(bytes: Uint8Array): string {
    let s = '';
    for (const b of bytes) s += String.fromCharCode(b);
    return btoa(s);
}

/** `length` bytes that differ by `seed`. */
function bytesOf(seed: number, length: number): Uint8Array {
    const out = new Uint8Array(length);
    for (let i = 0; i < length; i++) out[i] = (seed * 31 + i * 7) & 0xff;
    return out;
}

/** The image on the local clipboard, or null where it holds none. */
async function localBytes(): Promise<Uint8Array | null> {
    const blob = fields(local.value)['image/png'];
    return blob instanceof Blob ? new Uint8Array(await blob.arrayBuffer()) : null;
}

/** Whether two byte runs are there and equal. */
function same(a: Uint8Array | null, b: Uint8Array | null): boolean {
    return !!a && !!b && a.length === b.length && a.every((v, i) => v === b[i]);
}

/** A client: the shared clipboard state, the writer, and the receive path. */
function client({ toPng = (blob: Blob): Promise<Blob> => Promise.resolve(blob) } = {}):
    { incoming: IncomingClipboard; clipboardSync: ClipboardSync; failures: Error[] } {
    const clipboardSync = createClipboardSync({
        sendRequest: () => {},
        digestBytes: async (buf) => {
            const { byteLength, hash } = await worker.hashBytes(buf);
            return digestedPayload(byteLength, hash);
        },
    });
    const failures: Error[] = [];
    const incoming = createIncomingClipboard({
        worker,
        clipboardSync,
        writer: createDeferredClipboardWriter(),
        toPng,
        canWriteLocal: () => true,
        binaryEnabled: () => true,
        onPreview: () => {},
        onImageWritten: () => {},
        onImageWriteFailed: (err) => failures.push(err),
    });
    return { incoming, clipboardSync, failures };
}

/**
 * One payload over the multipart frames, `between` running before its end.
 * Frames are separate messages, so what runs in the first frame's microtasks
 * has run before anything else can happen.
 */
async function multipart(incoming: IncomingClipboard, mime: string, bytes: Uint8Array,
    { cacheOnly = false, between = null }: { cacheOnly?: boolean; between?: (() => void) | null } = {}): Promise<void> {
    incoming.begin(mime, bytes.length, cacheOnly);
    await new Promise((resolve) => setTimeout(resolve, 0));
    const size = 3 * 1024;
    for (let at = 0; at < bytes.length; at += size) incoming.push(base64(bytes.subarray(at, at + size)));
    if (between) between();
    incoming.finish();
}

// The write is asked for at the first frame, while the page may still write.
{
    const { incoming } = client();
    writes.length = 0;
    const image = bytesOf(1, 20000);
    incoming.begin('image/png', image.length, false);
    await Promise.resolve();
    await Promise.resolve();
    check('a payload\'s local write is asked for at its first frame', writes.length === 1,
          `${writes.length} writes before any data`);
    incoming.reset();
    await tick();
}

// The user leaves before the bytes are in: the write asked for earlier lands.
{
    const { incoming } = client();
    writes.length = 0;
    engine.allowed = true;
    const image = bytesOf(2, 20000);
    await multipart(incoming, 'image/png', image, { between: () => { engine.allowed = false; } });
    await tick();
    check('an image lands although the page lost focus while it was arriving',
          same(await localBytes(), image) && writes.length === 1, JSON.stringify(writes));
    engine.allowed = true;

    // The same content again: the client holds it, and nothing is written.
    const before = local.value;
    writes.length = 0;
    await multipart(incoming, 'image/png', image);
    await tick();
    check('a payload the client already holds withdraws its write and leaves the local clipboard as it was',
          local.value === before && writes.length === 1 && writes[0].outcome === 'rejected',
          JSON.stringify(writes));
}

// A newer copy made while an older one is still arriving is the one that lands.
{
    const { incoming, failures } = client();
    writes.length = 0;
    const older = bytesOf(3, 30000);
    const newer = bytesOf(4, 9000);
    incoming.begin('image/png', older.length, false);
    incoming.push(base64(older.subarray(0, 3072)));
    await multipart(incoming, 'image/png', newer);
    await tick();
    check('a newer payload withdraws an older one still arriving, and lands',
          same(await localBytes(), newer) && writes.length === 2
          && writes[0].outcome === 'rejected' && writes[1].outcome === 'landed' && failures.length === 0,
          JSON.stringify(writes));
}

// A small copy written while the engine still encodes the larger one before it, at the first try or on the user's return.
for (const away of [false, true]) {
    const { incoming } = client();
    writes.length = 0;
    const older = bytesOf(8, 30000);
    const newer = bytesOf(9, 900);
    const { encode } = engine;
    let encoded!: () => void;
    const held = new Promise<void>((resolve) => { encoded = resolve; });
    engine.encode = (values) => (values['image/png'].size === older.length ? held : Promise.resolve());
    engine.allowed = !away;
    await multipart(incoming, 'image/png', older);
    await tick();
    engine.allowed = true;
    if (away) gesture();
    await tick();
    const tries = writes.length;
    const encoding = writes.at(-1)?.outcome === 'pending';
    incoming.single('image/png', base64(newer), false);
    await tick();
    const asked = writes.length - tries;
    encoded();
    for (let i = 0; i < 50 && writes.some((w) => w.outcome === 'pending'); i++) await tick();
    engine.encode = encode;
    const which = away ? 'one that waited for the user' : 'an older one';
    check(`a newer payload is asked for while the engine encodes ${which}, and lands after it`,
          encoding && asked === 1 && same(await localBytes(), newer), JSON.stringify(writes));
}

// Refused outright (the page had lost focus already): kept for the next gesture.
{
    const { incoming } = client();
    writes.length = 0;
    engine.allowed = false;
    const image = bytesOf(5, 12000);
    await multipart(incoming, 'image/png', image);
    await tick();
    const refused = writes.length === 1 && writes[0].outcome === 'refused';
    engine.allowed = true;
    gesture('keydown');
    await tick();
    check('a write refused at the time is written on the next gesture',
          refused && same(await localBytes(), image), JSON.stringify(writes));
}

// A refusal that arrives after a newer write was asked for is not kept: a
// retry would land the older value over the newer one.
{
    const writer = createDeferredClipboardWriter();
    let refuse = null as ((reason: Error) => void) | null;
    // Refused the first time, slowly; written if it is ever tried again.
    const older = writer.write(() => (refuse === null
        ? new Promise<void>((_, reject) => { refuse = reject; })
        : Promise.resolve().then(() => { local.value = 'older'; })));
    await writer.write(() => { local.value = 'newer'; return Promise.resolve(); });
    refuse!(new DOMException('Document is not focused.', 'NotAllowedError'));
    await older;
    gesture('keydown');
    await tick();
    check('a write refused after a newer one was asked for is dropped, not retried over it',
          local.value === 'newer', JSON.stringify(local.value));
}

// The connect-time reply only fills the cache.
{
    const { incoming, clipboardSync } = client();
    writes.length = 0;
    const image = bytesOf(6, 7000);
    await multipart(incoming, 'image/png', image, { cacheOnly: true });
    await tick();
    check('the connect-time reply is cached and never written locally',
          writes.length === 0 && clipboardSync.lastBlob !== null, `${writes.length} writes`);
}

// A page that opened onto a copy holds it in its cache alone. The same copied again
// is written locally, once; merely repeated by the session, it is not.
for (const [mime, bytes] of [['image/png', bytesOf(8, 7000)],
    ['text/plain', new TextEncoder().encode('there already')]] as const) {
    const { incoming } = client();
    writes.length = 0;
    await multipart(incoming, mime, bytes, { cacheOnly: true });
    await tick();
    await multipart(incoming, mime, bytes);
    await tick();
    check(`${mime} the page only cached at its start is not written when the session repeats it`,
          writes.every((w) => w.outcome === 'rejected'), writes.map((w) => w.outcome).join());
    writes.length = 0;
    incoming.markCopied();
    await multipart(incoming, mime, bytes);
    await tick();
    const blob = fields(local.value)[mime];
    const held = blob instanceof Blob ? new Uint8Array(await blob.arrayBuffer()) : null;
    check(`${mime} the page only cached at its start is written once it is copied again`,
          writes.map((w) => w.outcome).join() === 'landed' && same(held, bytes),
          writes.map((w) => w.outcome).join());
    incoming.markCopied();
    await multipart(incoming, mime, bytes);
    await tick();
    check(`${mime} copied once more changes nothing`,
          writes.filter((w) => w.outcome === 'landed').length === 1, writes.map((w) => w.outcome).join());
}

// Text is written as it came, and the client then knows the local clipboard holds it.
{
    const { incoming, clipboardSync } = client();
    writes.length = 0;
    incoming.single('text/plain', base64(new TextEncoder().encode('from the session')), false);
    await tick();
    const blob = fields(local.value)['text/plain'];
    const text = blob instanceof Blob ? await blob.text() : null;
    check('session text lands, and a read of it afterwards is no local change',
          text === 'from the session'
          && clipboardSync.noteLocal(clipboardSync.sig('from the session')) === false, text);
}

// An image the browser cannot convert is reported, never retried as refused.
{
    const { incoming, failures } = client({ toPng: () => Promise.reject(new Error('undecodable')) });
    writes.length = 0;
    await multipart(incoming, 'image/bmp', bytesOf(7, 6000));
    await tick();
    gesture('keydown');
    await tick();
    check('an image that cannot be converted is reported once and not retried on a gesture',
          failures.length === 1 && writes.length === 1, `${failures.length} reports, ${writes.length} writes`);
}

console.log(`[clip-incoming] ${failed === 0 ? 'all checks passed' : failed + ' failed'}`);
process.exit(failed === 0 ? 0 : 1);
