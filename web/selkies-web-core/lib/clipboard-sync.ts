/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Client/server clipboard synchronization, shared by both transports.
 *
 * The pieces are factories the cores compose: `createClipboardSync` owns the
 * server-clipboard cache and the change-only signature (unchanged content
 * never re-crosses the transport in either direction), `createIncomingClipboard`
 * is the server-to-client path (reassembly through `createMultipartClipboardState`,
 * the cache, and the local write, issued when a payload is announced),
 * `createSecretClipboardGuard` takes a secret the session copied back off the
 * local clipboard, `createTaggedClipboardFetch` marks the connect-time
 * cache-only fetch,
 * `createLocalClipboardSender` is the focus-driven local-to-server path,
 * `createDeferredClipboardWriter` keeps a write the engine refused (no focus,
 * no user activation) for the next gesture, `localClipboardBlocker` names what
 * stops a local write at all, and `createClipboardGestures` wires the copy and
 * paste keystrokes. The transports differ only in the hooks they inject: how
 * a request or payload is sent and the enablement gates, which are closures
 * re-read per event so runtime settings changes apply immediately.
 * @module
 */

import type { ClipboardDecodeStream, ClipboardWorkerBridge, DecodedClipboard } from './clipboard-worker-bridge.ts';
import type { ServerSettingEntry } from './conditional-settings.ts';
import { hashBytes } from './clipboard-codec.ts';
import { errorName, fields, messageOf, stringOr } from './narrow.ts';

export type LocalClipboardContent = { kind: 'text'; text: string } | { kind: 'image'; blob: Blob; mime: string } | { kind: 'flavours'; html: string; text: string };

/** A payload's size and digest, standing in for bytes hashed off the main thread (`digestedPayload`). */
export interface ClipboardDigest {
    /** Marks the object as a digest rather than content. */
    __clipDigest: true;
    /** The payload's size in bytes. */
    byteLength: number;
    /** The djb2 digest of the payload. */
    hash: number;
}

/** What a signature is taken of: text, bytes in one buffer or several, a blob (by its size alone), or a digest. */
export type ClipboardPayload = string | Uint8Array | ArrayBuffer | Blob | ClipboardDigest | (Uint8Array | ArrayBuffer)[];

/** Told why a send did nothing: a reason for the console and the notice code the dashboards translate. */
export type ClipboardSkip = (reason: string, code: string) => void;

/** Sends clipboard content to the session. */
export type ClipboardSend = (data: string | ArrayBuffer, mime?: string, onSkip?: ClipboardSkip | null) => Promise<unknown>;

/** A promise with its settlers, for a clipboard item part issued before its content arrives. */
interface Deferred {
    /** Settles with the part's content. */
    promise: Promise<Blob>;
    /** Fulfills the part. */
    resolve: (value: Blob) => void;
    /** Fails the part. */
    reject: (reason: Error) => void;
}

/** One write of session content to the local clipboard, issued as a `ClipboardItem` of deferred parts. */
interface Landing {
    /** The item's parts by MIME type. */
    parts: Record<string, Deferred>;
    /** Whether every part has its content. */
    settled: boolean;
    /** Whether the write was given up. */
    withdrawn: boolean;
    /** Why a part could not be produced. */
    failed: Error | null;
    /** The signature of the text that landed. */
    localSig: string | null;
    /** The text that landed. */
    text?: string;
    /** The text or markup it carries, once it arrived. */
    copy: WaitingCopy | null;
}

/** One transfer from the session, from its first message to its landing. */
interface IncomingTransfer {
    /** What the content is. */
    kind: 'text' | 'flavours' | 'image';
    /** The MIME type the session named. */
    mime: string;
    /** Whether the content only refreshes the cache and never reaches the local clipboard. */
    cacheOnly: boolean;
    /** Whether the text is a secret. */
    secret: boolean;
    /** Whether someone copied it in the session just now. */
    copied: boolean;
    /** The transfer's generation. */
    gen: number;
    /** The write issued ahead of the content, if one was. */
    landing: Landing | null;
}

/** What a transfer decoded to, by kind: text, HTML with its text, or an image. */
interface LandingContent {
    /** Plain text. */
    text?: string;
    /** Markup. */
    html?: string;
    /** An image. */
    blob?: Blob;
    /** The image's MIME type. */
    mime?: string;
}

/** Text a write carries, for another way to the local clipboard to deliver in its place. */
export interface WaitingCopy {
    /** The text `ClipboardSync` keeps for this content. */
    of: string;
    /** Its plain text. */
    text: string;
    /** Its markup, where it has any. */
    html?: string;
}

/** A write waiting for the engine to take it (`createDeferredClipboardWriter`). */
interface PendingWrite {
    /** Performs the write. */
    attempt: () => Promise<void>;
    /** Runs once the write landed. */
    onSuccess?: () => Promise<unknown> | void;
    /** Told why the write failed for good. */
    onFailure?: (err: Error) => void;
    /** Settles once the content of the write is complete. */
    settled?: Promise<unknown>;
    /** The text it carries, once known; an image has none. */
    copy?: () => WaitingCopy | null;
    /** The write's sequence number. */
    seq: number;
}

/** The secret the local clipboard holds until it is taken back. */
interface HeldSecret {
    /** The secret text. */
    text: string;
    /** Whether its time is up. */
    due: boolean;
    /** Whether a take-back is running. */
    busy: boolean;
    /** The timer that makes it due. */
    timer: ReturnType<typeof setTimeout> | null;
}

/** A dashboard's wait for the session's clipboard (`ClipboardSync.request`). */
interface ClipboardRequest {
    /** Whether an image is wanted rather than text. */
    wantBinary: boolean;
    /** Settles the wait. */
    resolve: (val: string | Blob) => void;
    /** Whether the wait is over. */
    settled: boolean;
    /** The text held when the wait began. */
    baselineText: string;
    /** The image held when the wait began. */
    baselineBlob: Blob | null;
}

/**
 * A payload the clipboard worker has already digested, standing in for its
 * bytes wherever a signature is taken.
 *
 * The worker walks every byte of a clipboard payload anyway, to decode or
 * encode it, and digests it on the way through; passing the result here is
 * what keeps the page from running the same per-byte loop over a payload of
 * any size, several times per transfer.
 * @param byteLength Size of the payload.
 * @param hash Its digest, seeded and computed as `hashBytes` does.
 * @returns
 */
export function digestedPayload(byteLength: number, hash: number): ClipboardDigest {
    return { __clipDigest: true, byteLength, hash };
}

/**
 * Re-encodes a raster blob as PNG.
 *
 * Chromium's async clipboard accepts only `image/png` on write, but a source
 * may offer only JPEG, BMP, or WebP, so the blob is decoded with the browser's
 * own decoders and re-encoded first.
 * @param blob The image.
 * @returns The PNG.
 * @throws When the blob is undecodable (a dimensionless SVG) or the encode fails.
 */
export async function reencodeBlobAsPng(blob: Blob): Promise<Blob> {
    const bmp = await createImageBitmap(blob);
    try {
        const canvas = document.createElement('canvas');
        canvas.width = bmp.width;
        canvas.height = bmp.height;
        canvas.getContext('2d')!.drawImage(bmp, 0, 0);
        return await new Promise((resolve: (value: Blob) => void, reject: (reason: Error) => void) =>
            canvas.toBlob((b: Blob | null) => (b ? resolve(b) : reject(new Error('PNG encode failed'))), 'image/png'));
    } finally {
        bmp.close();
    }
}

/**
 * Why the browser cannot be asked to write the local clipboard, or `null`
 * when it can.
 *
 * Both engines expose `navigator.clipboard` in a secure context only, so a
 * deployment served over http:// on anything but localhost has no clipboard
 * API at all: a server image then lands nowhere, and saying so is the
 * difference between a bug report and a certificate.
 * @returns The reason, ready to show.
 */
export function localClipboardBlocker(): string | null {
    if (typeof navigator !== 'undefined' && navigator.clipboard) return null;
    return (typeof window !== 'undefined' && window.isSecureContext === false)
        ? 'this page is not a secure context, so the browser exposes no clipboard (serve it over https, or from localhost)'
        : 'this browser exposes no clipboard API';
}

/**
 * Wire type for a copy carrying more than one flavour: the markup and the plain
 * text its source wrote for it, as a JSON object of mime to content. It never
 * reaches a clipboard itself; the flavours inside it do.
 */
export const CLIPBOARD_FLAVOURS_MIME = 'application/x-selkies-clipboard-flavours';

/** The wire payload for one copy's flavours. */
export function packClipboardFlavours({ html, text }: { html: string; text?: string }): ArrayBuffer {
    const flavours: Record<string, string> = { 'text/html': html };
    if (text) flavours['text/plain'] = text;
    return new TextEncoder().encode(JSON.stringify(flavours)).buffer;
}

/** Decoded content as bytes; text, which a byte flavour never decodes to, as its UTF-8. */
function bytesOf(result: string | ArrayBuffer): ArrayBuffer | Uint8Array<ArrayBuffer> {
    return typeof result === 'string' ? new TextEncoder().encode(result) : result;
}

/** The flavours a wire payload carries, as `{html, text}`. */
export function unpackClipboardFlavours(bytes: ArrayBuffer | Uint8Array): { html: string; text: string } {
    const flavours = fields(JSON.parse(new TextDecoder().decode(bytes)));
    return { html: stringOr(flavours['text/html']) || '', text: stringOr(flavours['text/plain']) || '' };
}

/**
 * The text a markup flavour reads as, for a copy whose source wrote no plain
 * text beside it: the item's types are declared before its data arrive, so it
 * carries a plain flavour either way, and an empty one would paste nothing
 * into a plain field.
 * @param html The markup.
 * @returns
 */
function textOfMarkup(html: string): string {
    try {
        return new DOMParser().parseFromString(html, 'text/html').body.textContent || '';
    } catch (_) {
        return '';
    }
}

/** Whether the session takes CRLF line ends (`keepClipboardCrlf`). */
let keepsCrlf = false;

/**
 * Follows the server's `clipboard_crlf`: whether text copied on Windows goes to
 * the session with its CRLF line ends, as a Windows guest's programs need them.
 * @param serverSettings The `server_settings` payload.
 */
export function keepClipboardCrlf(serverSettings: Record<string, ServerSettingEntry>): void {
    keepsCrlf = serverSettings.clipboard_crlf?.value === true;
}

/**
 * Plain text read from the local clipboard, with the line ends the session's
 * programs write: Windows keeps text with CRLF line ends whatever was copied,
 * and Blink hands them to the page as they are, where Gecko already gives LF.
 * A terminal in the session would run an empty line after each, and an
 * editor show the carriage returns. On any other platform a CRLF is part of
 * the text and stays, as a carriage return alone does everywhere, and so does
 * Windows' own for a session that asks for it (`keepClipboardCrlf`).
 * @param text
 * @returns
 */
function localLines(text: string): string {
    return !keepsCrlf && /Win/.test(navigator.platform) ? text.replaceAll('\r\n', '\n') : text;
}

/**
 * Reads the local clipboard for the focus and gesture send path.
 *
 * Chromium's `read()`/`getType()` throw `DataError` on large text and some
 * images while `readText()` still returns the text, so every such failure
 * falls back to it rather than dropping the sync.
 * @param binaryEnabled Whether images may be read.
 * @returns The content, or `null` when empty.
 * @throws Only genuinely unexpected errors, for the caller to log.
 */
export async function readLocalClipboard(binaryEnabled: boolean): Promise<LocalClipboardContent | null> {
    const textFallback = async (): Promise<LocalClipboardContent | null> => {
        const t = localLines(await navigator.clipboard.readText().catch((): string => ''));
        return t ? { kind: 'text', text: t } : null;
    };
    if (!binaryEnabled) {
        const text = localLines(await navigator.clipboard.readText());
        return text ? { kind: 'text', text } : null;
    }
    let items: ClipboardItems;
    try {
        items = await navigator.clipboard.read();
    } catch (err) {
        if (errorName(err) === 'DataError') return textFallback();
        throw err;
    }
    if (!items || items.length === 0) return null;
    const item = items[0];
    const imageType = item.types.find((t: string): boolean => t.startsWith('image/'));
    try {
        // A copy whose markup carries text is text: an office application's
        // text selection offers a picture of itself beside the markup (Word's
        // bitmap), where a copied picture's markup is only an img tag.
        const html = item.types.includes('text/html')
            ? await (await item.getType('text/html')).text() : '';
        if (imageType && !textOfMarkup(html).trim()) {
            const blob = await item.getType(imageType);
            return { kind: 'image', blob, mime: imageType };
        }
        if (html) {
            const text = item.types.includes('text/plain')
                ? localLines(await (await item.getType('text/plain')).text()) : '';
            return { kind: 'flavours', html, text };
        }
        if (item.types.includes('text/plain')) {
            const blob = await item.getType('text/plain');
            const text = localLines(await blob.text());
            return text ? { kind: 'text', text } : null;
        }
    } catch (err) {
        if (errorName(err) === 'DataError') return textFallback();
        throw err;
    }
    return null;
}

export interface MultipartClipboardState {
  /** Arms a transfer. */
  begin: (mime: string, total: number) => void;
  /** Hands one base64 chunk to the worker. */
  push: (b64: string) => void;
  /** Resolves with the decoded payload and resets; rejects when no transfer */
  finish: () => Promise<DecodedClipboard>;
  /** Drops the transfer. */
  reset: () => void;
  /** @property inProgress */
  inProgress: boolean;
  /** @property mimeType */
  mimeType: string | null;
  /** @property totalSize Declared size in bytes. */
  totalSize: number;
  /** Decoded bytes accumulated so far. */
  receivedSize: number;
}

/**
 * Multipart server-to-client clipboard download state.
 *
 * Chunks go straight to the worker as they arrive and the decoded byte count
 * is tracked from their base64 lengths, so a multi-MB clipboard is never held
 * on the main thread, let alone joined into one string there and copied again
 * into the message carrying it off. A truncated stream must never be
 * delivered as content: callers compare `receivedSize` against `totalSize`
 * before finishing, or the decoded byte length after, and discard on a
 * mismatch.
 * @param openStream
 *     Opens the worker-side accumulation for one transfer.
 * @returns
 */
export function createMultipartClipboardState(openStream: (mime: string) => ClipboardDecodeStream): MultipartClipboardState {
    let stream: ClipboardDecodeStream | null = null;
    let mimeType: string | null = null;
    let totalSize = 0;
    let receivedSize = 0;
    let inProgress = false;

    function base64DecodedSize(b64: string): number {
        if (!b64) return 0;
        const pad = b64.endsWith('==') ? 2 : (b64.endsWith('=') ? 1 : 0);
        return (b64.length / 4) * 3 - pad;
    }

    function clear(): void {
        stream = null;
        mimeType = null;
        totalSize = 0;
        receivedSize = 0;
        inProgress = false;
    }

    return {
        begin(mime: string, total: number): void {
            this.reset();
            mimeType = mime;
            totalSize = total;
            stream = openStream(mime);
            inProgress = true;
        },
        push(b64: string): void {
            if (!inProgress) return;
            stream!.push(b64);
            receivedSize += base64DecodedSize(b64);
        },
        finish(): Promise<DecodedClipboard> {
            if (!inProgress) return Promise.reject(new Error('no transfer in progress'));
            const pending = stream!.finish();
            clear();
            return pending;
        },
        reset(): void {
            if (stream) stream.abort();
            clear();
        },
        get inProgress(): boolean { return inProgress; },
        get mimeType(): string | null { return mimeType; },
        get totalSize(): number { return totalSize; },
        get receivedSize(): number { return receivedSize; },
    };
}

export interface TaggedClipboardFetch {
  /** Records that the server tags the reply. */
  arm: () => void;
  /** Starts the timed fallback */
  armLegacyWindow: (ms: number) => void;
  /** Whether the next payload is the fetch reply. */
  consume: () => boolean;
}

/**
 * Tracker for the connect-time cache-only clipboard fetch (`cr`).
 *
 * The reply must populate the sync cache and preview but never be written to
 * the local clipboard, which would clobber whatever the user copied just
 * before connecting. A tagging server marks the answering payload
 * deterministically; for a server that never tags, a short timed window
 * stands in, so a dropped reply cannot swallow a later genuine push.
 * @returns
 */
export function createTaggedClipboardFetch(): TaggedClipboardFetch {
    let deadline = 0;
    let serverTags = false;
    let pending = false;
    return {
        arm(): void {
            serverTags = true;
            pending = true;
            deadline = 0;
        },
        armLegacyWindow(ms: number): void {
            deadline = Date.now() + ms;
        },
        consume(): boolean {
            if (pending) {
                pending = false;
                return true;
            }
            if (serverTags) return false;
            if (!deadline) return false;
            const isInit = Date.now() < deadline;
            deadline = 0;
            return isInit;
        },
    };
}

/**
 * How long a push the user asked for keeps precedence over a focus read once
 * it has settled: long enough to cover the refocus the file picker raises as
 * it closes, far too short to contain a trip to another window and back.
 */
const EXPLICIT_PRECEDENCE_MS = 1000;

/** Whether a skipped send left the session without the content for want of a connection. */
const neverLeft = (code: string | null): boolean => code === 'clipboardSkipNotConnected' || code === 'clipboardSkipSendFailed';

/** What the local clipboard is known to hold right after a push the user asked for. */
const PREDATES_EXPLICIT = Symbol('predates an explicit push');

/** Longest a focus read waits for a server value still landing locally. */
const SERVER_WRITE_WAIT_MS = 10000;

/**
 * Longest a server payload may go without a chunk before it is dropped: well
 * past the server's own per-chunk bound, after which it leaves a client out
 * of the rest of a payload.
 */
const INCOMING_STALL_MS = 30000;

export interface LocalClipboardSender {
  /** Reads the local clipboard and */
  readAndSend: () => Promise<void>;
  /** Pushes content the user named, outranking a concurrent `readAndSend`. */
  sendExplicit: (data: string|ArrayBuffer|Blob, mime?: string, onSkip?: ClipboardSkip) => Promise<void>;
  /** The connect-time send: once a page, */
  maybeInitial: () => Promise<void>;
  /** Settles with every send under way; `null` where there is none. */
  getSendInFlight: () => (Promise<void>|null);
}

/**
 * Focus and gesture driven local-to-server clipboard sync.
 *
 * The paste-ordering hold holds Ctrl/Cmd+V until every send under way has
 * settled, not only the last one started: the chord's own read finds nothing
 * new and ends at once while the focus read's send is still on its way.
 *
 * `maybeInitial` covers a focused Chromium tab, which gets no `focus` event
 * after connect and would otherwise leave the server on its stale clipboard
 * until the first alt-tab; it runs only when clipboard read is already
 * granted, since it must never raise a prompt at load.
 *
 * `sendExplicit` carries the dashboard's own pushes -- the clipboard box and
 * the image upload -- and outranks a read while it runs and briefly after:
 * choosing a file blurs the page and refocuses it, and the read that refocus
 * fires would put the local clipboard straight back over the upload; it ends
 * a send still under way, as a copy does. It reads a Blob itself, so the push is on record from the call rather than from
 * whenever its bytes arrive; a copy made later reaches the session on the next
 * focus or paste.
 * @param hooks
 * @param hooks.isChromium Engine flag.
 * @param hooks.isSharedMode Viewer sessions never send.
 * @param hooks.canSync Clipboard sync enabled.
 * @param hooks.canRead Local-to-server direction enabled.
 * @param hooks.binaryEnabled Whether images are sent.
 * @param hooks.sendClipboardData
 *     Transport send.
 * @param hooks.clipboardSync The clipboard state, which knows
 *     what the local clipboard last held.
 * @param [hooks.getDeferredWriteInFlight]
 *     The deferred writer's pending write, awaited before reading.
 * @returns
 */
export function createLocalClipboardSender({
    isChromium,
    isSharedMode,
    canSync,
    canRead,
    binaryEnabled,
    sendClipboardData,
    clipboardSync,
    getDeferredWriteInFlight = null,
}: { isChromium: boolean; isSharedMode: () => boolean; canSync: () => boolean; canRead: () => boolean; binaryEnabled: () => boolean; sendClipboardData: ClipboardSend; clipboardSync: ClipboardSync; getDeferredWriteInFlight?: (() => Promise<boolean> | null) | null }): LocalClipboardSender {
    let sendInFlight: Promise<void> | null = null;
    let initialAttempted = false;
    // A read whose push found no connection, or lost it mid-send, is made again
    // when the next connection's settings arrive (`maybeInitial`).
    let readAgainOnConnect = false;
    // How many reads began, and the newest of them that found a copy.
    let reads = 0;
    let newestFound = 0;
    let explicitRunning = 0;
    let explicitSettledAt = -Infinity;

    /** Whether a push the user asked for is still the session's latest word. */
    function explicitHasPrecedence(): boolean {
        return explicitRunning > 0
            || Date.now() - explicitSettledAt < EXPLICIT_PRECEDENCE_MS;
    }

    /** Runs `work` as a send the paste-ordering hold waits on, beside those already under way. */
    async function asSendInFlight(work: Promise<void>): Promise<void> {
        const tracker: Promise<void> = Promise.allSettled([sendInFlight, work]).then((): void => {
            if (sendInFlight === tracker) sendInFlight = null;
        });
        sendInFlight = tracker;
        await work;
    }

    /**
     * Reads the local clipboard and sends it when it holds something the page
     * has not seen there before.
     *
     * Content already read or written here is older than whatever the session
     * took since -- an upload, or a session copy whose local write the
     * browser refused -- so sending it again would put a stale value over a
     * newer one; only a change is the user's latest copy. A read while a push
     * the user asked for has precedence still records what it found, so the
     * clipboard the user had before the upload never counts as a change.
     *
     * A read that ends after one begun later found its copy is out of date,
     * as a large image's is that is still being read when text is copied.
     *
     * A server push still settling through the deferred writer must land
     * before this read: reading around it returns the pre-push content, which
     * would then read as a change. The wait is bounded, since a push whose
     * bytes stopped arriving never settles.
     */
    async function readAndSend(): Promise<void> {
        // navigator.clipboard is undefined on insecure origins.
        if (!window.isSecureContext || !navigator.clipboard) return;
        if (isSharedMode() || !canSync() || !canRead()) return;

        if (getDeferredWriteInFlight) {
            const giveUpAt = Date.now() + SERVER_WRITE_WAIT_MS;
            for (let i = 0; i < 2; i++) {
                const w = getDeferredWriteInFlight();
                const remaining = giveUpAt - Date.now();
                if (!w || remaining <= 0) break;
                await Promise.race([w.catch((): void => {}),
                    new Promise((r: (value: unknown) => void) => { setTimeout(r, remaining); })]);
                if (!getDeferredWriteInFlight()) break;
            }
        }

        const work = (async (): Promise<void> => {
            try {
                const turn = ++reads;
                const res = await readLocalClipboard(binaryEnabled());
                if (!res) return;
                let payload: string | ArrayBuffer | undefined = (res as typeof res & { text?: string }).text;
                let mime = 'text/plain';
                if (res.kind === 'image') {
                    payload = await res.blob.arrayBuffer();
                    mime = res.mime;
                } else if (res.kind === 'flavours') {
                    payload = packClipboardFlavours(res);
                    mime = CLIPBOARD_FLAVOURS_MIME;
                }
                const localSig = await clipboardSync.localSig(payload!, mime);
                if (turn < newestFound) return;
                newestFound = turn;
                const changed = clipboardSync.noteLocal(localSig);
                if (!changed || explicitHasPrecedence()) return;
                clipboardSync.startSend();
                if (res.kind !== 'image' && clipboardSync.echoes(res.text)) return;
                let skipped = null as string | null;
                await sendClipboardData(payload!, mime, (reason: string, code: string): void => { skipped = code || reason; });
                if (neverLeft(skipped)) {
                    clipboardSync.forgetLocal(localSig);
                    readAgainOnConnect = true;
                    return;
                }
                if (skipped) return;
                console.log(`Sent the local clipboard (${mime}) to the session`);
            } catch (err) {
                const name = errorName(err), message = messageOf(err);
                if (name !== 'NotFoundError' && name !== 'DataError' && name !== 'NotAllowedError'
                    && !(message && message.includes('not focused'))) {
                    console.warn(`Could not read clipboard: ${String(name)} - ${String(message)}`);
                }
            }
        })();
        await asSendInFlight(work);
    }

    /**
     * Pushes content the user named. A Blob is read here, so the push counts
     * from this call rather than from whenever its bytes arrive.
     */
    async function sendExplicit(data: string | ArrayBuffer | Blob, mime?: string, onSkip?: ClipboardSkip): Promise<void> {
        explicitRunning++;
        clipboardSync.noteExplicit();
        // A send of the user's still under way is out of date, also where this one sends nothing.
        clipboardSync.startSend();
        await asSendInFlight((async (): Promise<void> => {
            try {
                const payload = typeof data === 'string' || data instanceof ArrayBuffer ? data : await data.arrayBuffer();
                await sendClipboardData(payload, mime, onSkip);
            } finally {
                explicitRunning--;
                explicitSettledAt = Date.now();
            }
        })());
    }

    async function maybeInitial(): Promise<void> {
        if (initialAttempted && !readAgainOnConnect) return;
        initialAttempted = true;
        readAgainOnConnect = false;
        if (!isChromium || isSharedMode() || !document.hasFocus()) return;
        if (!navigator.permissions || !navigator.permissions.query) return;
        try {
            const st = await navigator.permissions.query({ name: 'clipboard-read' });
            if (st.state === 'granted') void readAndSend();
        } catch (_) { /* permission name unsupported (non-Chromium engines) */ }
    }

    return { readAndSend, sendExplicit, maybeInitial, getSendInFlight: (): Promise<void> | null => sendInFlight };
}

export interface DeferredClipboardWriter {
  /** Runs an async clipboard write now, stashing it for the next gesture on */
  write: (attempt: () => Promise<void>, options?: {onSuccess?: () => (Promise<unknown>|void), onFailure?: (err: Error) => void, settled?: Promise<unknown>, copy?: () => (WaitingCopy|null)}) => Promise<boolean>;
  /** Retries the stashed write. */
  flush: () => void;
  /** The most recent */
  getInFlight: () => (Promise<boolean>|null);
  /** The most recent */
  getLanding: () => (Promise<boolean>|null);
  /** Whether a write is stashed or in flight. */
  hasPending: () => boolean;
  /** The number of the newest write, which `supersede` counts on as well. */
  issued: () => number;
  /** The number of the newest write that landed. */
  landed: () => number;
  /** The text the stashed write carries, `null` where it is an image or nothing is stashed. */
  waiting: () => (WaitingCopy|null);
  /** Forgets every write not landed yet; `delivered` where the stashed one's content got there another way. */
  supersede: (delivered?: boolean) => void;
}

/**
 * Deferred local-clipboard writer for server pushes.
 *
 * Engines decide whether a clipboard write may happen when `write()` is
 * called: Chromium rejects it from an unfocused document, Firefox and WebKit
 * without a user activation a few seconds old at most, and a server push
 * handler holds neither once the user has moved on. On such a rejection the
 * write is stashed and retried on the next real gesture instead of being
 * lost. Only the newest write is kept, since the clipboard is
 * last-value-wins: issuing a write drops any older stash whatever becomes of
 * it, and a write refused after a newer one was issued is dropped rather than
 * stashed, so no retry can land an older value over a newer one. An attempt
 * rejected with `AbortError` was withdrawn by its caller and is neither
 * stashed nor reported. The paste-ordering hold awaits the landing attempt
 * (`getLanding`) so a server-to-client write lands before a paste reads the
 * local clipboard; otherwise the stash flushes on the paste's own keydown and
 * lands just after the read, and the first paste is one behind. The flush
 * rides keydown and pointerdown, which carry a user activation, and focus and
 * visibilitychange, which land the write the instant Chromium accepts it
 * again, well before the user's next paste.
 *
 * A stash must never land over a newer local copy, and the page cannot see
 * one made elsewhere: Firefox and WebKit show it the local clipboard only as
 * a paste delivers it. So a stash the page still holds when the user leaves
 * it (it loses the focus, or is hidden, which is all a phone may tell) is
 * dropped, since whatever they copy from there on is newer, while one
 * refused because they were already away waits for their return. A copy made
 * in the page, or a stashed value delivered another way, retires the stash
 * through `supersede`, and with it a write still under way, which a refusal
 * would otherwise stash after the fact.
 * @returns
 */
export function createDeferredClipboardWriter(): DeferredClipboardWriter {
    let pending: PendingWrite | null = null;
    let writeSeq = 0;
    let landedSeq = 0;
    let away = false;
    let inFlight: { promise: Promise<boolean>; settled: boolean; } | null = null;

    function isActivationError(err: Error | null): boolean {
        return !!err && (err.name === 'NotAllowedError' || err.name === 'SecurityError');
    }

    function track(promise: Promise<boolean>, w: PendingWrite): void {
        const entry = { promise, settled: !w.settled };
        if (w.settled) w.settled.then((): void => { entry.settled = true; }, (): void => { entry.settled = true; });
        inFlight = entry;
        void promise.finally((): void => { if (inFlight === entry) inFlight = null; });
    }

    /**
     * Runs one write. An activation rejection (a synthetic event, or a
     * blurred tab) stashes it for the next gesture unless a newer write was
     * issued meanwhile, which the stash would otherwise land over once
     * flushed; any other error but a withdrawal reaches `onFailure`. The
     * attempt settles only after `onSuccess` has, so whoever waits on it
     * also waits for what the landing set off.
     *
     * The attempt is started inside a promise chain so that a caller passing
     * a plain expression -- `navigator.clipboard.write(...)`, which throws
     * outright where the browser exposes no clipboard -- fails the same way
     * an async one does, instead of throwing past `onFailure`.
     */
    function attemptOnce(w: PendingWrite): Promise<boolean> {
        return Promise.resolve().then((): Promise<void> => w.attempt()).then(
            (): Promise<boolean> => {
                landedSeq = Math.max(landedSeq, w.seq);
                return Promise.resolve(w.onSuccess && w.onSuccess()).then((): boolean => true, (): boolean => true);
            },
            (err: Error): boolean => {
                if (isActivationError(err)) {
                    if (w.seq === writeSeq) pending = w;
                    return false;
                }
                if (w.onFailure && !(err && err.name === 'AbortError')) w.onFailure(err);
                return false;
            });
    }

    function flush(): void {
        const w = pending;
        if (!w) return;
        pending = null;
        track(attemptOnce(w), w);
    }

    /**
     * The user turned to something else. Only the first sign of it counts: a
     * window losing the focus is often hidden a moment later, by when a copy
     * made while they are away may be waiting.
     */
    function leave(): void {
        if (!away) pending = null;
        away = true;
    }

    for (const type of ['pointerdown', 'keydown', 'focus']) {
        window.addEventListener(type, (): void => {
            away = false;
            flush();
        }, true);
    }
    document.addEventListener('visibilitychange', (): void => {
        if (document.hidden) {
            leave();
            return;
        }
        if (document.hasFocus()) away = false;
        flush();
    }, true);
    // An element losing the focus to another leaves the user in the page.
    window.addEventListener('blur', (ev: Event): void => { if (ev.target === window) leave(); });

    /**
     * Runs `attempt` now; on an activation or focus rejection queues it for
     * the next gesture. `onSuccess` fires whenever the write eventually lands,
     * `onFailure` only for errors that are neither activation nor withdrawal.
     */
    function write(attempt: () => Promise<void>, { onSuccess, onFailure, settled, copy }: Omit<PendingWrite, 'attempt' | 'seq'> = {}): Promise<boolean> {
        const w = { attempt, onSuccess, onFailure, settled, copy, seq: ++writeSeq };
        pending = null;
        const p = attemptOnce(w);
        track(p, w);
        return p;
    }

    function supersede(delivered: boolean = false): void {
        const w = pending;
        pending = null;
        writeSeq++;
        if (!delivered) return;
        landedSeq = writeSeq;
        if (w && w.onSuccess) void w.onSuccess();
    }

    return {
        write,
        flush,
        getInFlight: (): Promise<boolean> | null => (inFlight ? inFlight.promise : null),
        getLanding: (): Promise<boolean> | null => (inFlight && inFlight.settled ? inFlight.promise : null),
        hasPending: (): boolean => !!pending || !!inFlight,
        issued: (): number => writeSeq,
        landed: (): number => landedSeq,
        waiting: (): WaitingCopy | null => pending?.copy?.() ?? null,
        supersede,
    };
}

/** How long a secret the session copied may stay on the local clipboard. */
export const SECRET_CLIPBOARD_TTL_MS = 60000;

export interface SecretClipboardGuard {
  /** A secret reached the local */
  landed: (text: string) => void;
  /** Whether `text` is the secret */
  holds: (text: string) => boolean;
  /** The session's clipboard moved on: the secret */
  retract: () => void;
}

/**
 * Takes a secret the session copied back off the local clipboard.
 *
 * A password manager marks what it copies so that no clipboard history keeps
 * it, and empties its own clipboard after a while. A page can put no such mark
 * on what it writes, so a secret written here is taken back instead:
 * `SECRET_CLIPBOARD_TTL_MS` after it landed, or as soon as the session's
 * clipboard moves on, whichever comes first -- and only while the local
 * clipboard still holds it, since anything else there is a copy made since.
 * The check waits a task, so the write of the payload that retracted the
 * secret is issued first; a write issued before the check lands before it,
 * and one issued during it cancels the clear, since either replaces the
 * secret itself.
 *
 * Only Chromium lets a page read and write the clipboard without a user
 * gesture, and only with the clipboard-read permission granted (asking from a
 * timer would raise the prompt) and the document focused, so an unfocused page
 * takes the secret back when it is focused again. Firefox and WebKit refuse
 * both outside a gesture, and a read inside one raises their paste prompt
 * whenever another application's copy is on the clipboard, so there nothing is
 * watched and the secret stays until something replaces it.
 * @param hooks
 * @param hooks.isChromium Engine flag.
 * @param hooks.writer The local writer, whose writes
 *     settle first.
 * @param hooks.onCleared The secret was taken back.
 * @returns
 */
export function createSecretClipboardGuard({ isChromium, writer, onCleared }: { isChromium: boolean; writer: DeferredClipboardWriter; onCleared: () => void }): SecretClipboardGuard {
    let secret: HeldSecret | null = null;

    async function takeBack(): Promise<void> {
        const s = secret;
        if (!s || !s.due || s.busy) return;
        s.busy = true;
        try {
            for (let w = writer.getInFlight(); w; w = writer.getInFlight()) await w.catch((): void => {});
            // A write the engine refused lands at the next gesture, over the secret.
            if (secret !== s || writer.hasPending() || !document.hasFocus()) return;
            const permission = await navigator.permissions.query({ name: 'clipboard-read' });
            if (permission.state === 'denied') secret = null;
            if (secret !== s || permission.state !== 'granted') return;
            const issued = writer.issued();
            const held = await navigator.clipboard.readText();
            if (secret !== s) return;
            if (sameLines(held) !== sameLines(s.text)) {
                secret = null;
                return;
            }
            if (writer.issued() !== issued) return;
            await navigator.clipboard.writeText('');
            if (secret === s) secret = null;
            onCleared();
        } catch (_) {
            // Unfocused again or refused: the next focus tries again.
        } finally {
            s.busy = false;
        }
    }

    function due(s: HeldSecret): void {
        clearTimeout(s.timer);
        s.due = true;
        setTimeout(takeBack, 0);
    }

    if (isChromium && typeof window !== 'undefined') {
        window.addEventListener('focus', (): void => { if (secret && secret.due) void takeBack(); });
    }

    return {
        landed(text: string): void {
            if (!isChromium) return;
            if (secret) clearTimeout(secret.timer);
            const s: HeldSecret = { text, due: false, busy: false, timer: null };
            s.timer = setTimeout((): void => due(s), SECRET_CLIPBOARD_TTL_MS);
            secret = s;
        },
        holds: (text: string): boolean => !!secret && secret.text === text,
        retract(): void {
            if (secret) due(secret);
        },
    };
}

export interface IncomingClipboard {
  /** Announces a multipart payload of `total` bytes. */
  begin: (mime: string, total: number, cacheOnly: boolean, secret?: boolean) => void;
  /** Hands one base64 chunk on. */
  push: (b64: string) => void;
  /** Ends the multipart payload. */
  finish: () => void;
  /** Takes a whole payload carried by one message. */
  single: (mime: string, b64: string, cacheOnly: boolean, secret?: boolean) => void;
  /** Marks the next payload secret, for a */
  markSecret: () => void;
  /** Marks the next payload as copied in the session just now, not merely repeated. */
  markCopied: () => void;
  /** Writes the session's secret to */
  copySecret: () => Promise<boolean>;
  /** Drops a payload in progress. */
  reset: () => void;
}

/**
 * The server-to-client clipboard, shared by both transports: reassembly, the
 * cache and preview, and the local write.
 *
 * The local write of a multipart payload is issued the moment the payload is
 * announced, with its bytes still crossing, as a ClipboardItem whose data are
 * Promises. Engines decide whether a write may happen when `write()` is
 * called -- Chromium wants the document focused, Firefox and WebKit a user
 * activation a few seconds old at most -- and let the data settle long
 * after, while a multi-megabyte image takes seconds to arrive: a write issued
 * only then finds the user already back in the application they copied for,
 * is refused, and lands on their next gesture, one copy behind. Whether the
 * payload repeats what the client already holds is known only once its bytes
 * are digested, so a repeat, a payload that arrived broken, and one a newer
 * payload superseded all withdraw the write by rejecting its data, which
 * leaves the local clipboard as it was. A whole payload in one message is
 * written as soon as it is decoded. Every write goes through `writer`, which
 * stashes one the engine refuses until the next gesture, and an older write
 * still waiting for its data is withdrawn when a newer one is issued, so a
 * slow conversion can never land an older value over a newer one. One that
 * has its data can no longer be withdrawn, and Chromium encodes an image before
 * it lands: the newer write is asked for at once, and its data wait for that.
 *
 * A payload superseded before it landed is dropped whole, its cache update
 * included: the newer one carries the session's clipboard, and a repeat of the
 * dropped content would otherwise read as already held and never land.
 * `cacheOnly` marks the reply to the connect-time fetch, which fills the cache
 * and preview but never the local clipboard. The same content copied in the
 * session afterwards (`markCopied`) does land, though the cache holds it
 * already; content the session merely repeats, for a Ctrl+C that copied
 * nothing or a page that just came, does not, as the user may have copied
 * something else here since.
 *
 * A `secret` payload is text a password manager copied in the session. Its
 * preview reaches the dashboards masked, never as the text, and nothing of it
 * is stored anywhere but this module's memory; written locally, it is watched
 * by `createSecretClipboardGuard`, which takes it back when its time is up or
 * when any later payload shows the session's clipboard moved on. An empty
 * secret is that retraction without a replacement: the session's clipboard no
 * longer holds the secret, so nothing is written, and the local copy is taken
 * back where it is still there.
 * @param hooks
 * @param hooks.worker The
 *     clipboard worker bridge.
 * @param hooks.clipboardSync The server-clipboard state.
 * @param hooks.writer The local writer.
 * @param hooks.toPng Off-thread PNG conversion.
 * @param hooks.canWriteLocal Whether server content may reach
 *     the local clipboard now.
 * @param hooks.binaryEnabled Whether images are taken.
 * @param hooks.onPreview Shows server
 *     text to the dashboards, a secret masked.
 * @param hooks.onImageWritten An image landed
 *     locally; what it returns is awaited before the landing counts as done.
 * @param hooks.onImageWriteFailed An image write failed for good.
 * @param [hooks.isChromium] Engine flag, for the secret guard.
 * @returns
 */
export function createIncomingClipboard({
    worker, clipboardSync, writer, toPng, canWriteLocal, binaryEnabled,
    onPreview, onImageWritten, onImageWriteFailed, isChromium = false,
}: { worker: Pick<ClipboardWorkerBridge, 'decode' | 'decodeStream'>; clipboardSync: ClipboardSync; writer: DeferredClipboardWriter; toPng: (blob: Blob) => Promise<Blob>; canWriteLocal: () => boolean; binaryEnabled: () => boolean; onPreview: (text: string, secret?: boolean) => void; onImageWritten: (mime: string) => void; onImageWriteFailed: (err: Error) => void; isChromium?: boolean }): IncomingClipboard {
    const multipart = createMultipartClipboardState((mime: string): ClipboardDecodeStream => worker.decodeStream(mime));
    let current: IncomingTransfer | null = null;
    let generation = 0;
    let lastLanding: Landing | null = null;
    let stallTimer: ReturnType<typeof setTimeout> | null = null;
    let secretNext = false;
    /** The session's clipboard text while it is a secret, for the copy the user asks for. */
    let sessionSecret: string | null = null;
    /** Settles once every write asked of the browser so far is over. */
    let writesOver: Promise<unknown> = Promise.resolve();
    let copiedNext = false;
    /** The signature of content the cache was given and the local clipboard was not. */
    let onlyCached: string | null = null;
    const guard = createSecretClipboardGuard({
        isChromium,
        writer,
        onCleared: (): void => clipboardSync.forget(),
    });

    /**
     * A payload whose chunks stopped arriving is dropped, so its write settles
     * rather than holding every later paste decision on a value that is never
     * coming.
     */
    function armStallTimer(): void {
        clearTimeout(stallTimer);
        stallTimer = setTimeout((): void => {
            if (!current) return;
            console.warn('Session clipboard transfer stalled; dropping it.');
            withdraw(current.landing, 'stalled');
            multipart.reset();
            current = null;
        }, INCOMING_STALL_MS);
    }

    function kindOf(mime: string): "text" | "flavours" | "image" | null {
        if (mime === 'text/plain') return 'text';
        if (mime === CLIPBOARD_FLAVOURS_MIME) return 'flavours';
        if (typeof mime === 'string' && mime.startsWith('image/')) return 'image';
        return null;
    }

    function wanted(kind: string, cacheOnly: boolean): boolean {
        return !cacheOnly && canWriteLocal() && (kind !== 'image' || binaryEnabled());
    }

    function canWriteItems(): boolean {
        return typeof ClipboardItem !== 'undefined'
            && typeof navigator !== 'undefined' && !!navigator.clipboard && !!navigator.clipboard.write;
    }

    function withdrawal(reason: string): DOMException {
        return new DOMException(reason, 'AbortError');
    }

    function settleable(): Deferred {
        let resolve!: (value: Blob) => void;
        let reject!: (reason: Error) => void;
        const promise = new Promise((res: (value: Blob) => void, rej: (reason: Error) => void): void => { resolve = res; reject = rej; });
        // Rejection is how a write is withdrawn, not an error anyone must see.
        promise.catch((): void => {});
        return { promise, resolve, reject };
    }

    /** Withdraws a write still waiting for its data; the local clipboard keeps its value. */
    function withdraw(landing: Landing | null, reason: string): void {
        if (!landing || landing.settled || landing.withdrawn) return;
        landing.withdrawn = true;
        for (const part of Object.values(landing.parts)) part.reject(withdrawal(reason));
    }

    /**
     * Issues a local write whose data settle later: one Promise per type the
     * item carries, declared now because a ClipboardItem cannot add a type.
     * A secret is handed to the guard once it landed.
     */
    function issue(kind: string, mime: string, secret: boolean): Landing {
        withdraw(lastLanding, 'superseded');
        const types = kind === 'image' ? ['image/png']
            : kind === 'text' ? ['text/plain'] : ['text/html', 'text/plain'];
        const landing: Landing = { parts: {}, settled: false, withdrawn: false, failed: null, localSig: null, copy: null };
        for (const type of types) landing.parts[type] = settleable();
        const settled = Promise.all(types.map((t: string): Promise<Blob> => landing.parts[t].promise));
        settled.then((): void => { landing.settled = true; }, (): void => {});
        lastLanding = landing;
        void writer.write(async (): Promise<void> => {
            const before = writesOver;
            const item: Record<string, Promise<Blob>> = {};
            for (const type of types) {
                item[type] = before.then((): Promise<Blob> => landing.parts[type].promise);
                // A write refused outright leaves its data to nobody.
                item[type].catch((): void => {});
            }
            try {
                const write = navigator.clipboard.write([new ClipboardItem(item)]);
                writesOver = Promise.allSettled([before, write]);
                await write;
            } catch (err) {
                // Engines report data that never came under names of their own
                // choosing, an activation error's among them.
                if (landing.withdrawn) throw withdrawal('withdrawn');
                if (landing.failed) throw landing.failed;
                throw err;
            }
        }, {
            settled,
            copy: (): WaitingCopy | null => landing.copy,
            onSuccess: kind === 'image' ? (): void => onImageWritten(mime)
                : (): void => {
                    clipboardSync.noteLocal(landing.localSig);
                    if (secret) guard.landed(landing.text!);
                },
            onFailure: kind === 'image' ? onImageWriteFailed
                : (err: Error): void => console.error(`Could not copy the session clipboard to the local one: ${err && err.name} - ${err && err.message}`),
        });
        return landing;
    }

    /**
     * Hands a landing its data. A conversion still running when a newer write
     * withdraws this one resolves nothing: the part was rejected first.
     */
    function fulfill(landing: Landing, kind: string, content: LandingContent): void {
        if (kind === 'image') {
            const part = landing.parts['image/png'];
            if (content.mime === 'image/png') {
                part.resolve(content.blob!);
            } else {
                toPng(content.blob!).catch((): Promise<Blob> => reencodeBlobAsPng(content.blob!)).then(part.resolve, (err: Error): void => {
                    landing.failed = err;
                    part.reject(err);
                });
            }
        } else if (kind === 'text') {
            landing.localSig = clipboardSync.sig(content.text!);
            landing.text = content.text;
            landing.copy = { of: content.text!, text: content.text! };
            landing.parts['text/plain'].resolve(new Blob([content.text!], { type: 'text/plain' }));
        } else {
            const text = content.text || textOfMarkup(content.html!);
            landing.copy = { of: content.text || content.html!, text, html: content.html! };
            landing.parts['text/html'].resolve(new Blob([content.html!], { type: 'text/html' }));
            landing.parts['text/plain'].resolve(new Blob([text], { type: 'text/plain' }));
        }
    }

    /**
     * Caches a complete payload, shows its preview, and lands it locally
     * through the write already issued for it or a new one. New content
     * copied in the session ends a send of this page's still under way.
     */
    function land(t: IncomingTransfer, decoded: DecodedClipboard): void {
        if (t.gen !== generation && t.landing && t.landing.withdrawn) return;
        let fresh: boolean;
        let sig: string;
        let content: LandingContent;
        if (t.kind === 'text') {
            const text = typeof decoded.result === 'string' ? decoded.result : new TextDecoder().decode(decoded.result);
            fresh = clipboardSync.shouldSend(text, 'text/plain');
            sig = clipboardSync.sig(text);
            clipboardSync.resolveServer(text, null, 'text/plain');
            sessionSecret = t.secret && text ? text : null;
            onPreview(text, !!sessionSecret);
            content = { text };
            if (guard.holds(text) && t.secret) {
                // The session copied the secret again: it stays for a full term.
                if (!fresh) guard.landed(text);
            } else {
                guard.retract();
            }
            if (t.secret && !text) {
                withdraw(t.landing, 'retracted');
                return;
            }
        } else {
            sessionSecret = null;
            guard.retract();
            const digest = digestedPayload(decoded.byteLength, decoded.hash!);
            fresh = clipboardSync.shouldSend(digest, t.mime);
            sig = clipboardSync.sig(digest, t.mime);
            if (t.kind === 'flavours') {
                const flavours = unpackClipboardFlavours(bytesOf(decoded.result));
                clipboardSync.resolveServer(flavours.text || flavours.html, null, t.mime, digest);
                onPreview(flavours.text || flavours.html);
                content = flavours;
            } else {
                const blob = new Blob([bytesOf(decoded.result)], { type: t.mime });
                clipboardSync.resolveServer(undefined, blob, t.mime, digest);
                content = { blob, mime: t.mime };
            }
        }
        const news = fresh || (t.copied && onlyCached === sig);
        const lands = wanted(t.kind, t.cacheOnly);
        if (news) onlyCached = lands ? null : sig;
        if (news && !t.cacheOnly) clipboardSync.startSend();
        if (!news || !lands) {
            withdraw(t.landing, 'unchanged');
            return;
        }
        if (t.landing) {
            fulfill(t.landing, t.kind, content);
        } else if (canWriteItems()) {
            fulfill(issue(t.kind, t.mime, t.secret), t.kind, content);
        } else if (t.kind === 'image') {
            onImageWriteFailed(new Error('the local clipboard takes no images here'));
        } else if (typeof navigator !== 'undefined' && navigator.clipboard) {
            void writeText((t.kind === 'text' ? content.text : (content.text || content.html))!, t.secret);
        }
    }

    /** Writes text locally through the writer, a secret into the guard's care. */
    function writeText(text: string, secret: boolean): Promise<boolean> {
        return writer.write((): Promise<void> => navigator.clipboard.writeText(text), {
            copy: (): WaitingCopy => ({ of: text, text }),
            onSuccess: (): void => {
                clipboardSync.noteLocal(clipboardSync.sig(text));
                if (secret) guard.landed(text);
            },
            onFailure: (err: Error): void => console.error(`Could not copy the session clipboard to the local one: ${err && err.name}`),
        });
    }

    /** Opens a payload, superseding whatever was still arriving. */
    function open(mime: string, cacheOnly: boolean, secret?: boolean): IncomingTransfer | null {
        const marked = secretNext;
        secretNext = false;
        const copied = copiedNext;
        copiedNext = false;
        if (current) {
            withdraw(current.landing, 'superseded');
            multipart.reset();
            current = null;
        }
        const kind = kindOf(mime);
        if (!kind || (kind === 'image' && !binaryEnabled())) return null;
        return { kind, mime, cacheOnly, secret: kind === 'text' && !!(secret || marked), copied,
                 gen: ++generation, landing: null };
    }

    return {
        begin(mime: string, total: number, cacheOnly: boolean, secret?: boolean): void {
            const t = open(mime, cacheOnly, secret);
            if (!t) return;
            multipart.begin(mime, total);
            if (wanted(t.kind, cacheOnly) && canWriteItems() && !(t.secret && !total)) {
                t.landing = issue(t.kind, mime, t.secret);
            }
            current = t;
            armStallTimer();
        },
        push(b64: string): void {
            if (!current) return;
            multipart.push(b64);
            armStallTimer();
        },
        finish(): void {
            const t = current;
            current = null;
            clearTimeout(stallTimer);
            if (!t || !multipart.inProgress) return;
            const declared = multipart.totalSize;
            if (multipart.receivedSize !== declared) {
                console.error(`Multipart clipboard size mismatch: received ${multipart.receivedSize} of ${declared} bytes.`);
                multipart.reset();
                withdraw(t.landing, 'incomplete');
                return;
            }
            multipart.finish().then((decoded: DecodedClipboard): void => {
                if (decoded.byteLength !== declared) {
                    withdraw(t.landing, 'incomplete');
                    return;
                }
                land(t, decoded);
            }).catch((err: unknown): void => {
                withdraw(t.landing, 'undecodable');
                console.error('Error assembling final clipboard content:', err);
            });
        },
        single(mime: string, b64: string, cacheOnly: boolean, secret?: boolean): void {
            const t = open(mime, cacheOnly, secret);
            if (!t) return;
            worker.decode(b64, t.kind === 'text' ? 'text/plain' : mime).then(
                (decoded: DecodedClipboard): void => land(t, decoded),
                (err: unknown): void => console.error('Error processing clipboard data from the session:', err));
        },
        markSecret(): void {
            secretNext = true;
        },
        markCopied(): void {
            copiedNext = true;
        },
        copySecret(): Promise<boolean> {
            if (!sessionSecret || typeof navigator === 'undefined' || !navigator.clipboard) {
                return Promise.resolve(false);
            }
            return writeText(sessionSecret, true);
        },
        reset(): void {
            if (current) withdraw(current.landing, 'dropped');
            secretNext = false;
            copiedNext = false;
            clearTimeout(stallTimer);
            multipart.reset();
            current = null;
        },
    };
}

/** Longest server clipboard text the dashboards are shown, in characters. */
export const CLIPBOARD_PREVIEW_LIMIT = 256 * 1024;

/**
 * The `clipboardContentUpdate` message carrying server clipboard text to the
 * dashboards.
 *
 * A multi-MB payload structured-clones through `postMessage` and lands in a
 * controlled textarea, freezing the page, while the UI only needs a bounded
 * preview. The `truncated` flag tells the dashboard to render it read-only so
 * a blur cannot echo the cut-down text back over the real server clipboard.
 * A secret travels as the `secret` flag alone, never as its text or length:
 * the dashboards show it masked, read-only for the same reason, with a button
 * that posts `clipboardCopySecret` for the core to write it locally.
 * @param text The server clipboard text.
 * @param [secret] Whether the text is a secret.
 * @returns
 */
export function clipboardPreviewMessage(text: string, secret: boolean = false): { type: string; text: string; truncated: boolean; totalLength: number; secret: boolean } {
    const truncated = !secret && text.length > CLIPBOARD_PREVIEW_LIMIT;
    return {
        type: 'clipboardContentUpdate',
        text: secret ? '' : (truncated ? text.slice(0, CLIPBOARD_PREVIEW_LIMIT) : text),
        truncated,
        totalLength: secret ? 0 : text.length,
        secret,
    };
}

export interface ClipboardSync {
  /** Content signature. */
  sig: (data: ClipboardPayload, mime?: string) => string;
  /** Change-only gate. */
  shouldSend: (data: ClipboardPayload, mime?: string) => boolean;
  /** Makes a send the newest; the result tells whether it still is. */
  startSend: () => () => boolean;
  /** Records content as synced, on transfer success. */
  markSynced: (data: ClipboardPayload, mime?: string) => void;
  /** Signature of content read from the local clipboard. */
  localSig: (data: string|ArrayBuffer, mime?: string) => Promise<string>;
  /** Records what the local */
  noteLocal: (s: string|null) => boolean;
  /** Records that a push the user asked for */
  noteExplicit: () => void;
  /** Forgets the synced value and what the local */
  forget: () => void;
  /** Forgets that the local */
  forgetLocal: (s: string) => void;
  /** Whether a local read's */
  echoes: (text: string|undefined) => boolean;
  /** Caches fresh server data and settles pending requests. */
  resolveServer: (text?: string, blob?: Blob | null, mime?: string, bytes?: Uint8Array | ClipboardDigest) => void;
  /** Records the browser's */
  captureLocalImageSig: () => Promise<void>;
  /** Requests */
  request: (wantBinary: boolean) => Promise<string|Blob>;
  /** Last-resort copy through `execCommand`. */
  copyViaExecCommand: (text: string, html?: string) => boolean;
  /** @property {Blob|null} lastBlob */
  lastText: string;
  /** @property {string} lastMime */
  lastBlob: Blob | null;
  lastMime: string;
}

/**
 * Server-clipboard cache, change-only signature, and the Ctrl/Cmd+C request
 * queue with its one-behind guard.
 *
 * The server reads its clipboard the instant REQUEST_CLIPBOARD arrives,
 * racing ahead of the application writing the new selection, so a request
 * stays open until an incoming value differs from the value cached when it
 * was made. The wire protocol carries no request id, so any server push can
 * settle the oldest pending request; the timeout plus the cache bound the
 * impact.
 *
 * Exactly one value is current at a time, the latest synced in either
 * direction: remembering older signatures would suppress legitimately
 * re-copying content copied before an intervening value. Beside it lives the
 * browser's re-encoded form of the latest inbound image, since writing a
 * pushed image recompresses it and the focus read-back would otherwise read
 * as new and echo once; it follows the synced signature's lifetime.
 * @param hooks
 * @param hooks.sendRequest Emits REQUEST_CLIPBOARD on the transport.
 * @param [hooks.isChromium] Engine flag; the image read-back is Chromium-only.
 * @param [hooks.canRead] Local-to-server direction enabled.
 * @returns
 */
/**
 * Text as the session and the browser both mean it: line ends are LF.
 * Chromium on Windows keeps plain text with CRLF line ends whatever was
 * written, so the session's own text reads back from the local clipboard
 * with its line ends changed, which must not read as a copy.
 * @param text
 * @returns
 */
export function sameLines(text: string): string {
    return text.replace(/\r\n?/g, '\n');
}

export function createClipboardSync({ sendRequest, digestBytes, isChromium = true, canRead = (): boolean => true }: { sendRequest: () => void; digestBytes?: ((buf: ArrayBuffer) => Promise<ClipboardDigest>) | null; isChromium?: boolean; canRead?: () => boolean }): ClipboardSync {
    let lastText = '';
    let lastBlob: Blob | null = null;
    let lastMime = 'text/plain';
    let lastSyncedSig: string | null = null;
    let lastReencodeSig: string | null = null;
    let lastLocalSig: string | typeof PREDATES_EXPLICIT | null = null;
    /** What the local clipboard was last seen to hold before a push the user asked for. */
    let seenBeforeExplicit: string | null = null;
    // The text of the value last synced, either way, when it is known: a local read whose text is that is
    // the same value come back in the engine's own form (its markup rewrapped, an image beside it), no copy.
    let lastSyncedText: string | null = null;
    let pending: ClipboardRequest[] = [];
    let newestSend = 0;
    function noteSynced(s: string | null, text: string | null = null): void {
        lastSyncedSig = s;
        lastReencodeSig = null;
        lastSyncedText = typeof text === 'string' && text ? sameLines(text) : null;
    }

    /**
     * Both signature forms of a value. Text and byte-backed values are
     * content-hashed so two distinct payloads of equal size still differ; a
     * bare Blob, whose bytes are not in hand, gets the size-only `legacy`
     * form, which also rides along with hashed binary signatures so the two
     * can be cross-matched.
     * @returns
     */
    function sigOf(data: ClipboardPayload, mime?: string): { full: string; legacy: string | null } {
        if (typeof data === 'string') {
            const text = sameLines(data);
            let h = 5381;
            for (let i = 0; i < text.length; i++) h = Math.imul(h, 33) + text.charCodeAt(i);
            return { full: `t:${text.length}:${h}`, legacy: null };
        }
        if ('__clipDigest' in data) {
            const dm = mime || '';
            return { full: `b:${dm}:${data.byteLength}:${data.hash}`, legacy: `b:${dm}:${data.byteLength}` };
        }
        let parts: Uint8Array[] | null = null;
        if (data instanceof Uint8Array) parts = [data];
        else if (data instanceof ArrayBuffer) parts = [new Uint8Array(data)];
        else if (Array.isArray(data)) parts = data.map((p: Uint8Array | ArrayBuffer): Uint8Array => (p instanceof Uint8Array ? p : new Uint8Array(p)));
        const m = mime || '';
        if (parts) {
            let h = 5381, size = 0;
            for (const p of parts) { size += p.length; h = hashBytes(h, p); }
            return { full: `b:${m}:${size}:${h}`, legacy: `b:${m}:${size}` };
        }
        const size = 'byteLength' in data ? data.byteLength : 'size' in data ? data.size : undefined;
        return { full: `b:${m}:${size}`, legacy: null };
    }

    function sig(data: ClipboardPayload, mime?: string): string { return sigOf(data, mime).full; }

    /**
     * Change-only gate: true while this content and mime differ from the last
     * synced value. Read-only: the caller marks the content synced through
     * `markSynced` only after the transfer completes, so a failed transfer
     * never permanently suppresses re-sending the same content. The legacy
     * compare suppresses echoes of content whose receive-side signature was
     * stored without bytes.
     */
    function shouldSend(data: ClipboardPayload, mime?: string): boolean {
        const { full, legacy } = sigOf(data, mime);
        if (full === lastSyncedSig || full === lastReencodeSig) return false;
        return !(legacy !== null && (legacy === lastSyncedSig || legacy === lastReencodeSig));
    }

    /**
     * Makes this send the newest and returns whether it still is. An older
     * one stops: a small copy overtakes a transfer in chunks, which would
     * otherwise end on top of it. A new local copy ends it as well where
     * nothing is sent for it, the session holding the same content already,
     * and so does new content copied in the session, over which the session
     * lands nothing of the older send.
     */
    function startSend(): () => boolean {
        const mine = ++newestSend;
        return (): boolean => mine === newestSend;
    }

    /** Records content as synced; called on transfer success. */
    function markSynced(data: ClipboardPayload, mime?: string): void {
        noteSynced(sig(data, mime), typeof data === 'string' ? data : null);
    }

    /**
     * Whether text read from the local clipboard is the value last synced,
     * come back in another form: what the session sent, or what this page
     * sent it, so sending it would only take the session's clipboard from
     * its owner (a file manager's cut is the owner's alone).
     * @param text The read's plain text.
     */
    function echoes(text: string | undefined): boolean {
        return typeof text === 'string' && !!text && lastSyncedText !== null && sameLines(text) === lastSyncedText;
    }

    /**
     * Signature of content read from the local clipboard, in the form
     * `shouldSend` compares. Bytes are digested by the worker where the
     * caller supplied one, from a copy, since they are still to be sent.
     */
    async function localSig(data: string | ArrayBuffer, mime?: string): Promise<string> {
        if (typeof data === 'string' || !digestBytes) return sig(data, mime);
        return sig(await digestBytes(data.slice(0)), mime);
    }

    /**
     * Records what the local clipboard holds now, from a read or from a write
     * made here (`null` when its form there is unknown).
     * @returns Whether that differs from what it held last time. The
     *     first look after a push the user asked for is a change only where
     *     it differs from what the clipboard was last seen to hold before
     *     the push: unseen until then, it is taken to predate the push.
     */
    function noteLocal(s: string | null): boolean {
        const changed = lastLocalSig === PREDATES_EXPLICIT
            ? seenBeforeExplicit !== null && s !== null && s !== seenBeforeExplicit
            : s === null || s !== lastLocalSig;
        lastLocalSig = s;
        return changed;
    }

    /**
     * A push the user asked for (an upload, the clipboard box) made the
     * session's clipboard newer than whatever the local one holds, seen here
     * or not: an engine that reads the local clipboard only as a paste
     * delivers it has never seen it.
     */
    function noteExplicit(): void {
        if (lastLocalSig !== PREDATES_EXPLICIT) seenBeforeExplicit = lastLocalSig;
        lastLocalSig = PREDATES_EXPLICIT;
    }

    /**
     * After this page emptied the local clipboard (a secret taken back), the
     * session's next copy of the same content has to land again, and whatever
     * the user copies next is a change.
     */
    function forget(): void {
        noteSynced(null);
        lastLocalSig = null;
    }

    /**
     * A push of the local clipboard that never left (no connection, or it
     * dropped mid-send) leaves the content still news to the session: the
     * next read finds it a change again. A newer reading, or a push the user
     * asked for since, stands.
     */
    function forgetLocal(s: string): void {
        if (lastLocalSig === s) lastLocalSig = null;
    }

    /**
     * Caches fresh server data and settles pending requests through the
     * one-behind guard. `bytes`, when the receive path has them, make the
     * stored signature content-hashed so it matches what `shouldSend`
     * computes for the same data.
     */
    function resolveServer(text?: string, blob?: Blob | null, mime?: string, bytes?: Uint8Array | ClipboardDigest): void {
        if (typeof text === 'string') { lastText = text; noteSynced(sig(text), text); }
        if (blob) { lastBlob = blob; noteSynced(sig(bytes != null ? bytes : blob, mime || blob.type)); }
        if (mime) { lastMime = mime; }
        if (pending.length === 0) return;
        const reqs = pending;
        pending = [];
        for (const req of reqs) {
            if (req.settled) continue;
            try {
                if (req.wantBinary) {
                    if (blob && blob !== req.baselineBlob) req.resolve(blob);
                    else pending.push(req);
                } else {
                    if (typeof text === 'string' && text !== req.baselineText) req.resolve(text);
                    else pending.push(req);
                }
            } catch (_) { /* ignore */ }
        }
    }

    /**
     * After a server image is written to the local clipboard, records the
     * browser's re-encoded representation so the next focus read is
     * recognized as the same content instead of echoed back. Needs clipboard
     * read permission and focus and is silently skipped otherwise; the worst
     * case is one redundant round trip, never a loop. The capture is anchored
     * to the synced signature at entry: a sync in either direction landing
     * mid-read makes it stale, and storing it would suppress a legitimate
     * later copy.
     */
    async function captureLocalImageSig(): Promise<void> {
        // Firefox and WebKit raise a paste prompt on a read outside a paste
        // gesture, and this one follows a write, so only Chromium reads back.
        // It reads the local clipboard, so the local-to-server direction has
        // to be enabled for it as much as for the focus read.
        if (!isChromium || !canRead()) return;
        const anchor = lastSyncedSig;
        try {
            const items = await navigator.clipboard.read();
            for (const it of items) {
                const m = it.types.find((t: string): boolean => t !== 'text/plain');
                if (!m) continue;
                const b = await it.getType(m);
                const buf = await b.arrayBuffer();
                const digest = digestBytes ? await digestBytes(buf) : null;
                const reencoded = sig(digest || new Uint8Array(buf), m);
                if (lastSyncedSig === anchor) {
                    lastReencodeSig = reencoded;
                    lastLocalSig = reencoded;
                }
                return;
            }
        } catch (_) { /* unfocused or permission denied */ }
    }

    /**
     * Requests the server clipboard and resolves with the next fresh value.
     *
     * After two seconds the request settles so the ClipboardItem promise, and
     * the browser's transient-activation window, can never hang: with a
     * cached value that differs from the baseline recorded at request time it
     * resolves, otherwise it rejects, since resolving with the baseline-equal
     * cache would settle the copy with stale content exactly when the
     * session-start cache is empty or stale.
     * @param wantBinary Whether an image is wanted rather than text.
     * @returns
     */
    function request(wantBinary: boolean): Promise<string | Blob> {
        try { sendRequest(); } catch (_) { /* transport not ready */ }
        return new Promise((resolve: (value: string | Blob) => void, reject: (reason: Error) => void): void => {
            const req: ClipboardRequest = { wantBinary: !!wantBinary, resolve, settled: false,
                baselineText: lastText, baselineBlob: lastBlob };
            const settle = <V>(fn: (val: V) => void, val: V): void => {
                if (req.settled) return;
                req.settled = true;
                const idx = pending.indexOf(req);
                if (idx !== -1) pending.splice(idx, 1);
                fn(val);
            };
            req.resolve = (val: string | Blob): void => settle(resolve, val);
            pending.push(req);
            setTimeout((): void => {
                if (wantBinary && lastBlob && lastBlob !== req.baselineBlob) {
                    settle(resolve, lastBlob);
                } else if (!wantBinary && lastText && lastText !== req.baselineText) {
                    settle(resolve, lastText);
                } else {
                    settle(reject, new Error('Server clipboard request timed out with no fresh value'));
                }
            }, 2000);
        });
    }

    /**
     * Last-resort copy where `navigator.clipboard.write` is refused or absent:
     * `execCommand('copy')` from a hidden textarea, whose copy event takes the
     * markup beside the text. Needs a user activation as well.
     * @param text The plain text.
     * @param [html] Its markup.
     * @returns Whether the local clipboard took it.
     */
    function copyViaExecCommand(text: string, html?: string): boolean {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.setAttribute('readonly', '');
        ta.style.position = 'fixed';
        ta.style.top = '-9999px';
        ta.style.left = '-9999px';
        ta.style.opacity = '0';
        ta.addEventListener('copy', (ev: ClipboardEvent): void => {
            // The page's own listeners take a copy event for one of the user's.
            ev.stopPropagation();
            if (!html || !ev.clipboardData) return;
            ev.clipboardData.setData('text/html', html);
            ev.clipboardData.setData('text/plain', text);
            ev.preventDefault();
        });
        document.body.appendChild(ta);
        try {
            ta.focus();
            ta.select();
            ta.setSelectionRange(0, ta.value.length);
            const ok = document.execCommand('copy');
            if (!ok) console.warn('execCommand("copy") fallback returned false.');
            return ok;
        } catch (err) {
            console.warn(`execCommand("copy") fallback threw: ${String(err && errorName(err))} - ${String(err && messageOf(err))}`);
            return false;
        } finally {
            document.body.removeChild(ta);
        }
    }

    return {
        sig,
        shouldSend,
        startSend,
        markSynced,
        localSig,
        noteLocal,
        noteExplicit,
        forget,
        forgetLocal,
        resolveServer,
        captureLocalImageSig,
        request,
        copyViaExecCommand,
        get lastText(): string { return lastText; },
        echoes,
        get lastBlob(): Blob | null { return lastBlob; },
        get lastMime(): string { return lastMime; },
    };
}

/**
 * Keyboard and paste gesture wiring for clipboard sync.
 *
 * Owns the three window-level pieces around the per-transport read and send
 * functions:
 *
 * - Paste-ordering hold: a Ctrl/Cmd+V arriving while the local clipboard is
 *   still being read or sent would depart the ordered channel before the
 *   clipboard content and paste the previous value on the server. The chord's
 *   key events are swallowed, held until the send flushes (bounded), then
 *   replayed in order for the input stack; outside Chromium every chord is
 *   held for the send its own paste event starts. In Chromium the chord
 *   starts a read of its own and is held for it, since the clipboard can
 *   change without the window losing focus: a copy in another tab or
 *   from a tool outside the page leaves the focus read's value stale. Where
 *   the page's clipboard-read permission is denied, that read is refused on
 *   every chord, so Chromium falls back to the paste event as elsewhere.
 * - Non-Chromium Ctrl/Cmd+C: Safari and Firefox reject `navigator.clipboard`
 *   from focus and message handlers, which have no transient activation, so
 *   the server clipboard is written inside the copy gesture through a
 *   ClipboardItem whose blob is a Promise, with `execCommand('copy')` as last
 *   resort.
 * - A copy the user makes in the page itself (the settings UI) is newer than
 *   any session value still waiting for a gesture, which it retires.
 * - Non-Chromium paste-to-server: driven by the `paste` event's synchronous
 *   `clipboardData`. There is deliberately no Ctrl/Cmd+V `navigator.clipboard`
 *   read: WebKit rejects it from keydown, Firefox re-raises its paste prompt,
 *   and it would double-send next to the paste event. While a session value is
 *   still on its way to the local clipboard the local one is older than the
 *   session's, so the paste sends nothing and the chord pastes the session's.
 *
 * Gestures in page form fields (the settings UI) are left alone; the stream's
 * overlay input is exempt. Consumed gestures are never `preventDefault`ed
 * outside the Chromium hold: the chord must still reach the remote session,
 * and outside Chromium its default action is the paste event itself. That
 * paste event is canceled once the stream takes it, so its text is not also
 * inserted into the stream's input.
 * @param hooks
 * @param hooks.isChromium Engine flag.
 * @param hooks.clipboardSync The server-clipboard state.
 * @param hooks.sendClipboardData
 *     Transport send.
 * @param hooks.canSync Clipboard sync enabled.
 * @param hooks.canRead Local-to-server direction enabled.
 * @param hooks.canWrite Server-to-local direction enabled.
 * @param hooks.binaryEnabled Whether images are sent.
 * @param hooks.getSendInFlight The local sender's
 *     pending sends.
 * @param hooks.getDeferredWriteLanding The
 *     deferred writer's write whose data are complete, still landing.
 * @param hooks.hasPendingServerWrite Whether a session
 *     value has yet to land in the local clipboard.
 * @param hooks.writer The local writer, whose write of a pushed copy a
 *     Ctrl/Cmd+C shares the engine with.
 * @param hooks.readLocalClipboard Chromium's read
 *     and send of the local clipboard, which a paste chord starts.
 * @param hooks.pasteHoldMaxMs How long a held V
 *     waits at most; a test shortens it.
 * @returns Listener registration.
 */
export function createClipboardGestures({
    isChromium,
    clipboardSync,
    sendClipboardData,
    canSync,
    canRead,
    canWrite,
    binaryEnabled,
    getSendInFlight,
    getDeferredWriteLanding,
    hasPendingServerWrite,
    writer,
    readLocalClipboard,
    pasteHoldMaxMs = 10000,
}: { isChromium: boolean; clipboardSync: ClipboardSync; sendClipboardData: ClipboardSend; canSync: () => boolean; canRead: () => boolean; canWrite: () => boolean; binaryEnabled: () => boolean; getSendInFlight: () => Promise<void> | null; getDeferredWriteLanding?: () => Promise<boolean> | null; hasPendingServerWrite?: () => boolean; writer: DeferredClipboardWriter; readLocalClipboard?: () => Promise<void>; pasteHoldMaxMs?: number }): { wire: () => void; unwire: () => void } {
    function inPageFormField(): boolean {
        const ae = document.activeElement;
        return !!(ae && ae.id !== 'overlayInput' &&
            (ae.tagName === 'INPUT' || ae.tagName === 'TEXTAREA' ||
             ae.tagName === 'SELECT' || ('isContentEditable' in ae && ae.isContentEditable === true)));
    }

    const heldPasteEvents: KeyboardEvent[] = [];
    let heldPasteReplayPending = false;
    /** The sends paste events started, which their chord's V waits on. */
    let pasteSendInFlight: Promise<void> | null = null;
    /** When the last paste event arrived. */
    let pasteSeenAt = -Infinity;
    /** The read and send the last Chromium paste chord started. */
    let chordReadInFlight: Promise<void> | null = null;
    /** Whether Chromium has denied this page clipboard-read, which every chord read would then fail on. */
    let readDenied = false;
    /** Whether the permission is already followed, so wiring again adds no second listener. */
    let readPermissionWatched = false;
    /**
     * Whether a paste chord reads the local clipboard itself rather than
     * waiting for its paste event. Chromium's read needs clipboard-read: on
     * `prompt` it asks, which the hold's bound outlasts, but on `denied` it
     * rejects at once and the chord, its default action canceled, would paste
     * nothing; the paste event carries the clipboard with no permission at all.
     * @returns
     */
    function chordReads(): boolean {
        return isChromium && !readDenied;
    }
    /**
     * Follows the clipboard-read permission, so a change in the page's site
     * settings takes effect on the next chord without a reload.
     */
    function watchReadPermission(): void {
        if (readPermissionWatched || !isChromium || typeof navigator === 'undefined'
            || !navigator.permissions || !navigator.permissions.query) return;
        readPermissionWatched = true;
        navigator.permissions.query({ name: 'clipboard-read' }).then((status: PermissionStatus): void => {
            readDenied = status.state === 'denied';
            status.addEventListener('change', (): void => { readDenied = status.state === 'denied'; });
        }, (): void => { /* permission name unsupported */ });
    }
    // How long a held chord waits for the paste event its keydown triggers,
    // which engines dispatch right after the keydown, in the same task.
    const PASTE_EVENT_WAIT_MS = 100;
    // Outlasts Chromium's first-use clipboard-read prompt, which keeps the read
    // pending well past 2s, yet bounds how long an abandoned prompt can hold V.
    const PASTE_HOLD_MAX_MS = pasteHoldMaxMs;
    function replayHeldPasteEvents(): void {
        heldPasteReplayPending = false;
        for (const ev of heldPasteEvents.splice(0)) {
            try {
                const replay = new KeyboardEvent(ev.type, ev);
                Object.defineProperty(replay, '__selkiesClipReplay', { value: true });
                window.dispatchEvent(replay);
            } catch (_) { /* never break the key stream */ }
        }
    }
    /**
     * The in-flight transfer failed or never settled: injecting the held V
     * now would paste stale content, so the held keydowns are dropped. The
     * swallowed keyups (V and the chord's modifiers) are still replayed, as
     * losing a modifier keyup would leave it stuck server-side.
     */
    function dropHeldPasteKeydowns(): void {
        for (let i = heldPasteEvents.length - 1; i >= 0; i--) {
            if (heldPasteEvents[i].type === 'keydown') heldPasteEvents.splice(i, 1);
        }
        replayHeldPasteEvents();
    }
    const PASTE_MOD_KEYS = ['Control', 'Meta'];
    /**
     * Whether a key event is a paste chord's V, as the input stack picks the
     * key it sends for a chord: by `key` where that is a Latin character, so
     * V wherever the layout puts it (Dvorak's is at `Period`) and with or
     * without a scan code (a key injected without one arrives with an empty
     * `code`); by position otherwise, as for a non-Latin layout's key or one
     * an IME holds as `Process`.
     * @param ev
     * @returns
     */
    function isPasteV(ev: KeyboardEvent): boolean {
        const key = ev.key || '';
        if (key.length === 1 && key.charCodeAt(0) <= 0x7f) return key === 'v' || key === 'V';
        return ev.code === 'KeyV';
    }
    /**
     * Capture-phase key listener implementing the paste-ordering hold.
     *
     * A paste chord is held while a send is in flight or a server-to-client
     * local-clipboard write is still landing, since the paste would otherwise
     * read the old value; any V event is held while a replay is queued, so
     * its keyup cannot overtake the held keydown, and so are the chord's
     * modifier keyups, since a Ctrl keyup overtaking the replayed V would
     * break the chord server-side and type a literal `v`. The hold waits for
     * the current read/send and deferred write, then re-checks, as a
     * follow-on transfer may have started meanwhile (the deferred write
     * flushed by this very keydown); replay happens only once nothing is
     * pending, and on failure or an expired bound the paste is dropped rather
     * than injected with stale content.
     *
     * Outside Chromium the local clipboard reaches the page only through the
     * chord's own paste event, which the engine dispatches once this keydown
     * has been, so every chord is held for it: its V would otherwise reach the
     * session ahead of what it pastes, and the first paste of every copy would
     * paste the one before. There the keydown keeps its default action, since
     * that action is the paste.
     *
     * In Chromium the chord's keydown starts the read and send itself and is
     * held for it, the counterpart of the paste event elsewhere.
     * @param ev
     */
    function holdPasteWhileClipboardInFlight(ev: KeyboardEvent): void {
        if (ev.__selkiesClipReplay) return;
        const modHold = heldPasteReplayPending && ev.type === 'keyup' && PASTE_MOD_KEYS.includes(ev.key);
        const pasteV = isPasteV(ev);
        if (!pasteV && !modHold) return;
        const chord = (ev.ctrlKey || ev.metaKey) && !ev.altKey;
        const writeInFlight = getDeferredWriteLanding ? getDeferredWriteLanding() : null;
        const readsClipboard = chord && ev.type === 'keydown' && !ev.isComposing
            && canSync() && canRead() && !inPageFormField();
        const reads = chordReads();
        const awaitsPasteEvent = !reads && readsClipboard;
        if (reads && readsClipboard && !ev.repeat && readLocalClipboard) {
            const read = readLocalClipboard().catch((): void => {});
            chordReadInFlight = read;
            void read.then((): void => { if (chordReadInFlight === read) chordReadInFlight = null; });
        }
        const hold = modHold || (pasteV &&
            ((chord && (getSendInFlight() || writeInFlight || awaitsPasteEvent || chordReadInFlight))
                || heldPasteReplayPending));
        if (!hold) return;
        if (reads) ev.preventDefault();
        ev.stopImmediatePropagation();
        heldPasteEvents.push(ev);
        if (!heldPasteReplayPending) {
            heldPasteReplayPending = true;
            const holdStart = performance.now();
            const awaitClipboardQuiet = (): void => {
                if (awaitsPasteEvent && pasteSeenAt < holdStart
                    && performance.now() - holdStart < PASTE_EVENT_WAIT_MS) {
                    setTimeout(awaitClipboardQuiet, 10);
                    return;
                }
                const inflight = [];
                const send = getSendInFlight();
                if (send) inflight.push(send);
                if (pasteSendInFlight) inflight.push(pasteSendInFlight);
                if (chordReadInFlight) inflight.push(chordReadInFlight);
                const dw = getDeferredWriteLanding ? getDeferredWriteLanding() : null;
                if (dw) inflight.push(dw);
                if (inflight.length === 0) { replayHeldPasteEvents(); return; }
                const remaining = PASTE_HOLD_MAX_MS - (performance.now() - holdStart);
                if (remaining <= 0) { dropHeldPasteKeydowns(); return; }
                void Promise.race([
                    Promise.all(inflight).then((): string => 'settled', (): string => 'failed'),
                    new Promise((r: (value: unknown) => void): void => { setTimeout((): void => r('timeout'), remaining); }),
                ]).then((outcome: unknown): void => {
                    if (outcome === 'settled') awaitClipboardQuiet();
                    else dropHeldPasteKeydowns();
                });
            };
            // A task later: the paste event this keydown triggers has run by then.
            if (awaitsPasteEvent) setTimeout(awaitClipboardQuiet, 0);
            else awaitClipboardQuiet();
        }
    }

    /**
     * Non-Chromium Ctrl/Cmd+C: writes the server clipboard inside the gesture.
     *
     * Only `text/plain` is advertised: a Ctrl/Cmd+C cannot synchronously know
     * whether the server's current clipboard is an image, and a stale cached
     * MIME type would build a malformed ClipboardItem. Server images are
     * delivered by the push handler instead. Autorepeat is ignored so it
     * cannot spam REQUEST_CLIPBOARD.
     * @param event
     */
    function onCopyKeydown(event: KeyboardEvent): void {
        if (!canSync()) return;
        if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
        if (event.repeat) return;
        if (inPageFormField()) return;
        const key = (event.key || '').toLowerCase();
        if (key === 'c' && canWrite()) {
            const before = writer.issued();
            const textPromise = clipboardSync.request(false);
            const items = {
                'text/plain': textPromise.then((t: string | Blob): Blob =>
                    new Blob([typeof t === 'string' ? t : (clipboardSync.lastText || '')], { type: 'text/plain' }))
            };
            let writePromise: Promise<void>;
            try {
                writePromise = navigator.clipboard.write([new ClipboardItem(items)]);
            } catch (err) {
                writePromise = Promise.reject(err instanceof Error ? err : new Error(String(err)));
            }
            void writePromise.then((): boolean => true, (err: Error | null): boolean => {
                console.warn(`navigator.clipboard.write rejected on Ctrl+C: ${err && err.name} - ${err && err.message}`);
                return false;
            }).then((landed: boolean): Promise<void> => finishCopy(textPromise, landed, before));
        }
    }

    /**
     * Sees a Ctrl/Cmd+C through once its own write has ended.
     *
     * The session pushes the copy as well, through the writer, and an engine
     * keeps one write at a time: the pushed one takes the place of the
     * gesture's, whose refusal then says nothing about the copy. So the pushed
     * write is waited for first, and `execCommand`, which would end it in
     * turn, runs only where neither landed. What the writer has stashed is
     * then this same copy, delivered: it is retired, or the next click would
     * put it over whatever the user has copied since. A stash that holds
     * anything else is newer and stays, and so does this copy's where the
     * fallback fails too, for the next gesture to land.
     * @param textPromise The session's text.
     * @param landed Whether the gesture's own write landed, with the plain text alone.
     * @param before The newest write issued before the gesture.
     */
    async function finishCopy(textPromise: Promise<string | Blob>, landed: boolean, before: number): Promise<void> {
        let text: string | Blob;
        try { text = await textPromise; } catch (_) { return; }
        if (typeof text !== 'string' || !text) return;
        for (let seen = -1; seen !== writer.issued();) {
            seen = writer.issued();
            await writer.getInFlight();
        }
        if (writer.landed() > before) return;
        const waiting = writer.waiting();
        if (waiting ? waiting.of !== text : writer.hasPending()) return;
        if ((landed && !waiting?.html) || clipboardSync.copyViaExecCommand(waiting ? waiting.text : text, waiting?.html)) {
            writer.supersede(true);
        }
    }

    /**
     * A copy or cut in the page that takes something puts a newer value on the
     * local clipboard than any session value the writer still holds.
     */
    function onLocalCopy(): void {
        const ae = document.activeElement;
        const field = ae instanceof HTMLInputElement || ae instanceof HTMLTextAreaElement;
        const takes = field ? ae.id !== 'overlayInput' && ae.selectionStart !== ae.selectionEnd
            : window.getSelection()?.isCollapsed === false;
        if (takes) writer.supersede();
    }

    /**
     * Non-Chromium paste-to-server from the event's synchronous clipboard
     * data, preferring an image when binary clipboard is on and the payload
     * carries one, except the picture an office application's text carries of
     * itself: where the markup has text the text goes, by the rule
     * `readLocalClipboard` follows. Only content the page has not seen on the local clipboard
     * is sent: what it has seen there is older than whatever the session took
     * since, an upload or a copy made in the session. A copy that found no
     * connection counts as unseen, so the next paste sends it.
     * @param event
     */
    function onPaste(event: ClipboardEvent): void {
        pasteSeenAt = performance.now();
        if (chordReads()) return;
        if (!canSync() || !canRead()) return;
        if (inPageFormField()) return;
        // The input stack never saw the held V, so it would take the text this
        // paste inserts into the stream's input for typing, not for the chord's
        // echo, and type it under the chord's modifier.
        event.preventDefault();
        if (hasPendingServerWrite && hasPendingServerWrite()) return;
        const cd = event.clipboardData;
        if (!cd) return;
        const text = localLines(cd.getData('text/plain'));
        let content: Promise<[string | ArrayBuffer, string]> | null = null;
        if (binaryEnabled() && cd.items && !(text && textOfMarkup(cd.getData('text/html')).trim())) {
            for (let i = 0; i < cd.items.length && !content; i++) {
                const it = cd.items[i];
                const file = it.kind === 'file' && it.type && it.type.startsWith('image/') ? it.getAsFile() : null;
                // Read now: the item is only valid while the event is dispatched.
                if (file) content = file.arrayBuffer().then((buf: ArrayBuffer): [string | ArrayBuffer, string] => [buf, file.type || it.type]);
            }
        }
        if (!content) {
            if (!text) return;
            content = Promise.resolve([text, 'text/plain']);
        }
        const earlier = pasteSendInFlight;
        const sending = content.then(async ([data, mime]: [string | ArrayBuffer, string]): Promise<void> => {
            const localSig = await clipboardSync.localSig(data, mime);
            if (!clipboardSync.noteLocal(localSig)) return;
            clipboardSync.startSend();
            if (typeof data === 'string' && clipboardSync.echoes(data)) return;
            await sendClipboardData(data, mime, (_reason: string, code: string): void => {
                if (neverLeft(code)) clipboardSync.forgetLocal(localSig);
            });
        }).catch((err: Error | null): void => console.warn(`Paste could not reach the session: ${err && err.name}`))
            .then(async (): Promise<void> => { await earlier; });
        pasteSendInFlight = sending;
        void sending.finally((): void => { if (pasteSendInFlight === sending) pasteSendInFlight = null; });
    }

    /** Registers the listeners; called before input attaches so the hold runs first. */
    function wire(): void {
        window.addEventListener('keydown', holdPasteWhileClipboardInFlight, true);
        window.addEventListener('keyup', holdPasteWhileClipboardInFlight, true);
        window.addEventListener('paste', onPaste, true);
        window.addEventListener('copy', onLocalCopy);
        window.addEventListener('cut', onLocalCopy);
        if (!isChromium) window.addEventListener('keydown', onCopyKeydown, true);
        watchReadPermission();
    }

    /** Removes the listeners `wire` registered. */
    function unwire(): void {
        window.removeEventListener('keydown', holdPasteWhileClipboardInFlight, true);
        window.removeEventListener('keyup', holdPasteWhileClipboardInFlight, true);
        window.removeEventListener('paste', onPaste, true);
        window.removeEventListener('copy', onLocalCopy);
        window.removeEventListener('cut', onLocalCopy);
        if (!isChromium) window.removeEventListener('keydown', onCopyKeydown, true);
    }

    return { wire, unwire };
}
