/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a Chromium Ctrl+V sends ahead of its V. The focus read covers a copy
 * made in another window, but the clipboard also changes while the window
 * keeps focus (a copy in another tab, a clipboard tool, a desktop shortcut
 * that does not move focus), and the chord would then paste the value the
 * last focus read sent. So the chord's keydown starts a read of its own and
 * its V waits for it, and for every send still under way: on a slow line the
 * focus read's own can take much longer than the chord's read, which finds
 * nothing new.
 *
 * A newer send ends an older one still under way, also where it sends nothing,
 * as a copy of what the session holds and a dashboard push of it do. A payload that fits one message is sent only if its send is still the newest
 * once the worker has encoded it, since on the server it would end the newer
 * transfer. A read of the local clipboard that ends after a newer one found its
 * copy sends nothing. A paste event's copy that no connection took is sent by the
 * next paste of it. The bridge is loaded with the worker module Vite inlines left
 * out, and encodes through a stand-in.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { registerHooks } from 'node:module';

import type { ClipboardSkip, ClipboardSync } from '../../web/selkies-web-core/lib/clipboard-sync.ts';
import type { ClipboardWorkerBridge } from '../../web/selkies-web-core/lib/clipboard-worker-bridge.ts';
import { type StandIn, standIn } from './stand_in.ts';

/** A key listener as the stand-in window calls it. */
type KeyListener = (event: StandIn<KeyboardEvent>) => void;

/** A key event as the gestures read one, with what they did to it. */
interface FakeKey {
    /** The marks Guacamole's keyboard leaves on an event it handled, as the page's key events carry. */
    [handled: `_GUAC_KEYBOARD_HANDLED_BY_${number}`]: boolean | undefined;
    type: string;
    code: string;
    key: string;
    ctrlKey: boolean;
    shiftKey?: boolean;
    keyCode?: number;
    metaKey: boolean;
    altKey: boolean;
    repeat: boolean;
    isComposing: boolean;
    prevented: boolean;
    stopped: boolean;
    preventDefault(): void;
    stopImmediatePropagation(): void;
}

const listeners: Array<{ type: string; fn: KeyListener }> = [];
const replayed: KeyboardEvent[] = [];
/** Whether a dispatched event is a key event: the module replays what it held back as one. */
const isKeyboardEvent = (ev: Event): ev is KeyboardEvent => 'code' in ev && 'key' in ev;
const page: { activeElement: Pick<Element, 'id' | 'tagName'> | null } = { activeElement: null };
Object.assign(globalThis, {
    window: {
        isSecureContext: true,
        addEventListener: (type: string, fn: KeyListener) => listeners.push({ type, fn }),
        removeEventListener: (type: string, fn: KeyListener) => {
            const i = listeners.findIndex((l) => l.type === type && l.fn === fn);
            if (i >= 0) listeners.splice(i, 1);
        },
        dispatchEvent: (ev: Event) => { if (isKeyboardEvent(ev)) replayed.push(ev); },
    } satisfies StandIn<Window>,
    document: page satisfies StandIn<Document>,
    KeyboardEvent: class {
        type: string;
        constructor(type: string, init: KeyboardEventInit) { Object.assign(this, init); this.type = type; }
    },
});

/** The clipboard-read state the stand-in permission reports; `null` leaves the Permissions API out. */
let readPermission: PermissionState | null = null;
/** What the local clipboard holds. */
const COPIED = 'a large copy';
/** Reads the local clipboard. */
let readText = (): Promise<string> => Promise.resolve(COPIED);
let platform = 'Linux x86_64';
Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    get: () => (readPermission === null ? { platform, clipboard: { readText: (): Promise<string> => readText() } } : {
        platform,
        permissions: {
            query: () => Promise.resolve({ state: readPermission, addEventListener: () => {} }),
        },
    }),
});

const {
    createClipboardGestures, createClipboardSync, createDeferredClipboardWriter, createLocalClipboardSender, keepClipboardCrlf,
} = await import(
    '../../web/selkies-web-core/lib/clipboard-sync.ts');
const { WebRTCClient } = await import('../../web/selkies-web-core/lib/webrtc.ts');
registerHooks({
    resolve(specifier, context, nextResolve) {
        if (specifier.endsWith('?worker&inline')) {
            return { url: `data:text/javascript,${encodeURIComponent('export default class {}')}`, shortCircuit: true };
        }
        return nextResolve(specifier, context);
    },
});
// The worker gate (`lib/worker-block.ts`) listens on the document for policy violations.
Object.assign(page, { addEventListener: () => {} });
const { sendClipboardChunked } = await import('../../web/selkies-web-core/lib/clipboard-worker-bridge.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [clip-paste-chord] ${label}  ${String(detail)}`);
}

/** A promise and the call that settles it. */
function gate(): { promise: Promise<void>; release: () => void } {
    let release!: () => void;
    const promise = new Promise<void>((r) => { release = r; });
    return { promise, release };
}

/** A Ctrl-held key event. */
function keyEvent(type: string, code: string, init: Partial<FakeKey> = {}): FakeKey {
    return {
        type, code, key: code === 'KeyV' ? 'v' : '', ctrlKey: true, metaKey: false, altKey: false,
        repeat: false, isComposing: false, prevented: false, stopped: false,
        preventDefault() { this.prevented = true; },
        stopImmediatePropagation() { this.stopped = true; },
        ...init,
    };
}

/** Hands a key event to the listeners of its type. */
function press(ev: FakeKey | KeyboardEvent): void {
    for (const l of listeners.filter((x) => x.type === ev.type)) l.fn(ev);
}

/** Gestures wired on a fresh window, with a read that waits on `hold`. */
function wire({ isChromium = true, hold = null, permission = null, binary = false }: { isChromium?: boolean; hold?: ReturnType<typeof gate> | null; permission?: PermissionState | null; binary?: boolean } = {}):
    { reads: number[]; sent: unknown[]; unwire: () => void } {
    listeners.length = 0;
    replayed.length = 0;
    readPermission = permission;
    const reads: number[] = [];
    const sent: unknown[] = [];
    const g = createClipboardGestures({
        isChromium,
        clipboardSync: standIn<ClipboardSync>({
            localSig: (data: string | ArrayBuffer) => Promise.resolve(typeof data === 'string' ? data : `bytes:${data.byteLength}`),
            noteLocal: () => true,
            echoes: () => false,
            startSend: () => () => true,
        }),
        sendClipboardData: (data: string | ArrayBuffer) => { sent.push(data); return Promise.resolve(); },
        canSync: () => true,
        canRead: () => true,
        canWrite: () => true,
        binaryEnabled: () => binary,
        getSendInFlight: () => null,
        writer: createDeferredClipboardWriter(),
        readLocalClipboard: () => {
            reads.push(Date.now());
            return hold ? hold.promise : Promise.resolve();
        },
    });
    g.wire();
    return { reads, sent, unwire: () => g.unwire() };
}

const settle = (): Promise<void> => new Promise((r) => setTimeout(r, 20));

// The keydown reads and holds its V until the read settles, then replays it.
{
    const hold = gate();
    const { reads, unwire } = wire({ hold });
    const down = keyEvent('keydown', 'KeyV');
    press(down);
    check('a Chromium Ctrl+V keydown reads the local clipboard', reads.length === 1, `reads=${reads.length}`);
    check('its V is held while that read is in flight', down.prevented && down.stopped,
          `prevented=${down.prevented} stopped=${down.stopped}`);
    await settle();
    check('nothing is replayed before the read settles', replayed.length === 0, `replayed=${replayed.length}`);
    hold.release();
    await settle();
    check('the V is replayed once the read settles',
          replayed.length === 1 && replayed[0].code === 'KeyV' && replayed[0].__selkiesClipReplay === true,
          `replayed=${replayed.length}`);
    unwire();
}

// The replayed V and autorepeat do not start another read.
{
    const { reads, unwire } = wire();
    press(keyEvent('keydown', 'KeyV'));
    await settle();
    for (const ev of replayed.splice(0)) press(ev);
    press(keyEvent('keydown', 'KeyV', { repeat: true }));
    await settle();
    check('a replayed or autorepeated V reads nothing more', reads.length === 1, `reads=${reads.length}`);
    unwire();
}

// A paste into the page's own form fields stays the page's.
{
    const { reads, unwire } = wire();
    page.activeElement = { id: 'settingsField', tagName: 'INPUT' };
    const down = keyEvent('keydown', 'KeyV');
    press(down);
    page.activeElement = null;
    check('a Ctrl+V in a page form field reads nothing and is not held',
          reads.length === 0 && !down.stopped, `reads=${reads.length} stopped=${down.stopped}`);
    unwire();
}

// The V is the key the input stack sends as `v`, not the one at V's place on
// a QWERTY keyboard: a layout that moves it, and a key injected without a
// scan code, which arrives with no `code`. Outside Chromium it is held for
// its paste event instead of a read.
for (const isChromium of [true, false]) {
    const engine = isChromium ? 'Chromium' : 'elsewhere';
    for (const [label, code, key, init, chord] of [
        ['Ctrl+V on QWERTY', 'KeyV', 'v', {}, true],
        ['Ctrl+V injected without a scan code', '', 'v', {}, true],
        ['Ctrl+V on Dvorak, V at Period', 'Period', 'v', {}, true],
        ['Ctrl+V on a Cyrillic layout, by position', 'KeyV', '\u043c', {}, true],
        ['Ctrl+Shift+V', 'KeyV', 'V', { shiftKey: true }, true],
        ['Cmd+V', 'KeyV', 'v', { ctrlKey: false, metaKey: true }, true],
        ['Ctrl+V an IME holds as Process', 'KeyV', 'Process', { keyCode: 229 }, true],
        ['Ctrl+K on Dvorak, at KeyV', 'KeyV', 'k', {}, false],
        ['Ctrl+B at KeyV', 'KeyV', 'b', {}, false],
    ] as const) {
        const { reads, unwire } = wire({ isChromium });
        const down = keyEvent('keydown', code, { key, ...init });
        press(down);
        const read = isChromium ? reads.length === 1 : reads.length === 0;
        check(`${engine}: ${label} is ${chord ? '' : 'not '}a paste chord`,
              chord ? down.stopped && read : !down.stopped && reads.length === 0,
              `stopped=${down.stopped} reads=${reads.length}`);
        await new Promise((r) => setTimeout(r, 150));
        unwire();
    }
}

// The chord's modifier keyup waits behind the held V whatever its `code`, as
// one overtaking the replayed V would leave the session a bare `v`.
for (const ctrlCode of ['ControlLeft', '']) {
    const hold = gate();
    const { unwire } = wire({ hold });
    const down = keyEvent('keydown', '', { key: 'v' });
    const upV = keyEvent('keyup', '', { key: 'v' });
    const upCtrl = keyEvent('keyup', ctrlCode, { key: 'Control', ctrlKey: false });
    press(down);
    press(upV);
    press(upCtrl);
    check(`a Ctrl keyup with code ${JSON.stringify(ctrlCode)} is held behind the V`, upV.stopped && upCtrl.stopped,
          `V up stopped=${upV.stopped} Ctrl up stopped=${upCtrl.stopped}`);
    hold.release();
    await settle();
    check(`... and replayed after it (code ${JSON.stringify(ctrlCode)})`,
          replayed.map((e) => `${e.type}:${e.key}`).join(' ') === 'keydown:v keyup:v keyup:Control',
          replayed.map((e) => `${e.type}:${e.key}`).join(' '));
    unwire();
}

// Outside Chromium the paste event carries the clipboard; the hook stays unused.
{
    const { reads, unwire } = wire({ isChromium: false });
    press(keyEvent('keydown', 'KeyV'));
    await settle();
    check('outside Chromium the chord does not call the read', reads.length === 0, `reads=${reads.length}`);
    unwire();
}

// Where the page may not read the clipboard (clipboard-read denied), Chromium's
// chord read is refused every time, so the chord falls back to its own paste
// event, as elsewhere: its default action is left to run, and the text that
// event carries reaches the session ahead of the replayed V.
{
    // The previous check's chord, held for a paste event it never gets, replays once that wait runs out.
    await new Promise((r) => setTimeout(r, 150));
    const { reads, sent, unwire } = wire({ permission: 'denied' });
    await settle();
    const down = keyEvent('keydown', 'KeyV');
    press(down);
    check('with clipboard-read denied, a Chromium Ctrl+V does not call the read', reads.length === 0, `reads=${reads.length}`);
    check('... and keeps its default action, the paste event', !down.prevented && down.stopped,
          `prevented=${down.prevented} stopped=${down.stopped}`);
    let pastePrevented = false;
    const paste = {
        type: 'paste',
        clipboardData: { items: [], getData: (t: string) => (t === 'text/plain' ? 'copied on the client' : '') },
        preventDefault() { pastePrevented = true; },
    };
    for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    await settle();
    await new Promise((r) => setTimeout(r, 150));
    check('... whose text is sent to the session', sent.length === 1 && sent[0] === 'copied on the client',
          `sent=${JSON.stringify(sent)}`);
    check('... and not also typed into the stream', pastePrevented, `prevented=${pastePrevented}`);
    check('... then the V is replayed', replayed.length === 1 && replayed[0].__selkiesClipReplay === true,
          `replayed=${replayed.length}`);
    unwire();
}

// Granted or still to be asked, the chord reads as before, and a paste event is left to the page.
for (const permission of ['granted', 'prompt'] as const) {
    const { reads, sent, unwire } = wire({ permission });
    await settle();
    const down = keyEvent('keydown', 'KeyV');
    press(down);
    check(`with clipboard-read ${permission}, a Chromium Ctrl+V still reads and holds its V`,
          reads.length === 1 && down.prevented && down.stopped,
          `reads=${reads.length} prevented=${down.prevented} stopped=${down.stopped}`);
    let pastePrevented = false;
    const paste = {
        type: 'paste',
        clipboardData: { items: [], getData: (t: string) => (t === 'text/plain' ? 'pasted from a menu' : '') },
        preventDefault() { pastePrevented = true; },
    };
    for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    await new Promise((r) => setTimeout(r, 150));
    check(`... and its paste event sends nothing (${permission})`, sent.length === 0 && !pastePrevented,
          `sent=${JSON.stringify(sent)} prevented=${pastePrevented}`);
    unwire();
}

// A paste event with a picture in it: an office application's text carries one of itself beside its
// markup, where a copied picture's markup is only its img tag.
Object.assign(globalThis, { DOMParser: class {
    parseFromString(html: string) { return { body: { textContent: html.replace(/<[^>]*>/g, '') } }; }
} });
for (const [label, html, text, want] of [
    ['text copied from an office application goes as text', '<p>Quarterly report</p>', 'Quarterly report', 'Quarterly report'],
    ['a picture copied from a page goes as the picture', '<img src="a.png" alt="A chart">', 'https://example.com/a.png', 'bytes:9'],
    ['a picture alone goes as the picture', '', '', 'bytes:9'],
    ['a picture beside markup alone goes as the picture', '<p>Quarterly report</p>', '', 'bytes:9'],
]) {
    const { sent, unwire } = wire({ isChromium: false, binary: true });
    const png = { type: 'image/png', arrayBuffer: () => Promise.resolve(new ArrayBuffer(9)) };
    const data: Record<string, string> = { 'text/html': html, 'text/plain': text };
    const paste = {
        type: 'paste',
        clipboardData: { items: [{ kind: 'file', type: 'image/png', getAsFile: () => png }], getData: (type: string) => data[type] ?? '' },
        preventDefault() {},
    };
    for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    await settle();
    const got = sent.map((s) => (s instanceof ArrayBuffer ? `bytes:${s.byteLength}` : s));
    check(`by the paste event, ${label}`, got.length === 1 && got[0] === want, JSON.stringify(got));
    unwire();
}

for (const [on, keeps, want] of [['Win32', false, 'ls\npwd'], ['Win32', true, 'ls\r\npwd'], ['Linux x86_64', false, 'ls\r\npwd']] as const) {
    platform = on;
    keepClipboardCrlf({ clipboard_crlf: { value: keeps } });
    const { sent, unwire } = wire({ permission: 'denied' });
    await settle();
    const paste = {
        type: 'paste', clipboardData: { items: [], getData: (type: string) => (type === 'text/plain' ? 'ls\r\npwd' : '') }, preventDefault() {},
    };
    for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    await settle();
    check(`by a Chromium paste event on ${on}${keeps ? ', for a session that keeps them' : ''}, text with CRLF line ends goes ${want === 'ls\npwd' ? 'with LF' : 'as it is'}`,
          sent.length === 1 && sent[0] === want, JSON.stringify(sent));
    unwire();
}
platform = 'Linux x86_64';
keepClipboardCrlf({});

/** Gestures on the real sender and clipboard state, over a line on which each send takes until its gate is released. */
function session(isChromium: boolean, pasteHoldMaxMs?: number): { line: ReturnType<typeof gate>[]; clipboardSync: ClipboardSync; focus: () => void; unwire: () => void } {
    listeners.length = 0;
    replayed.length = 0;
    readPermission = null;
    const line: ReturnType<typeof gate>[] = [];
    const clipboardSync = createClipboardSync({ sendRequest: () => {} });
    const sendClipboardData = async (): Promise<void> => {
        line.push(gate());
        await line[line.length - 1].promise;
    };
    const shared = { isChromium, clipboardSync, sendClipboardData, canSync: () => true, canRead: () => true, binaryEnabled: () => false };
    const sender = createLocalClipboardSender({ ...shared, isSharedMode: () => false });
    const g = createClipboardGestures({ ...shared, canWrite: () => true, writer: createDeferredClipboardWriter(), getSendInFlight: sender.getSendInFlight, readLocalClipboard: sender.readAndSend, pasteHoldMaxMs });
    g.wire();
    return { line, clipboardSync, focus: () => { void sender.readAndSend(); }, unwire: () => g.unwire() };
}

// The chord's read finds nothing new and ends while the focus read's send goes on.
{
    const { line, focus, unwire } = session(true);
    focus();
    await settle();
    press(keyEvent('keydown', 'KeyV'));
    await settle();
    check("a V waits for the focus read's send, which its own read does not repeat", line.length === 1 && replayed.length === 0,
          `sends=${line.length} replayed=${replayed.length}`);
    for (const send of line) send.release();
    await settle();
    check('... and is replayed behind it', replayed.length === 1, `replayed=${replayed.length}`);
    unwire();
}

// Outside Chromium a paste whose send outlasts the hold's bound (shortened here from 10 s) is dropped, and the one the user makes next finds nothing new.
{
    const HOLD_MS = 200;
    const { line, unwire } = session(false, HOLD_MS);
    const paste = { type: 'paste', clipboardData: { items: [], getData: () => COPIED }, preventDefault() {} };
    const chord = (): void => {
        press(keyEvent('keydown', 'KeyV'));
        for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    };
    chord();
    await new Promise((r) => setTimeout(r, HOLD_MS + 100));
    check("a V is dropped once its content has been on its way for the hold's bound", replayed.length === 0, `replayed=${replayed.length}`);
    chord();
    await new Promise((r) => setTimeout(r, 50));
    check('... and the next one still waits for that send', line.length === 1 && replayed.length === 0,
          `sends=${line.length} replayed=${replayed.length}`);
    for (const send of line) send.release();
    await settle();
    check('... and is replayed behind it', replayed.length === 1, `replayed=${replayed.length}`);
    unwire();
}

// What the session holds is copied again while something else is being sent: nothing is sent, and the other send is out of date.
for (const isChromium of [true, false]) {
    const { line, clipboardSync, focus, unwire } = session(isChromium);
    clipboardSync.markSynced(COPIED);
    clipboardSync.noteLocal('another copy');
    // A page without `startSend` lets every send go on.
    const other = typeof clipboardSync.startSend === 'function' ? clipboardSync.startSend() : (): boolean => true;
    if (isChromium) focus();
    else {
        const paste = { type: 'paste', clipboardData: { items: [], getData: () => COPIED }, preventDefault() {} };
        for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(paste));
    }
    await settle();
    check(`copying again what the session holds ends a send under way (Chromium: ${isChromium})`, !other() && line.length === 0,
          `goes on=${other()} sends=${line.length}`);
    unwire();
}

// The dashboard pushes what the session holds while a copy is being sent: nothing is sent, and the copy's send is out of date.
{
    const clipboardSync = createClipboardSync({ sendRequest: () => {} });
    const sent: unknown[] = [];
    // The transport sends nothing the session holds, as the clients' own do.
    const sendClipboardData = (data: string | ArrayBuffer, mime?: string): Promise<void> => {
        if (clipboardSync.shouldSend(data, mime)) {
            clipboardSync.startSend();
            sent.push(data);
        }
        return Promise.resolve();
    };
    const sender = createLocalClipboardSender({ isChromium: true, isSharedMode: () => false, canSync: () => true, canRead: () => true, binaryEnabled: () => false, sendClipboardData, clipboardSync });
    clipboardSync.markSynced(COPIED);
    const other = clipboardSync.startSend();
    await sender.sendExplicit(COPIED);
    check('a dashboard push of what the session holds ends a send under way', !other() && sent.length === 0, `goes on=${other()} sends=${sent.length}`);
}

// A data channel that closes with a full buffer never drains, and a send must not wait on it for good.
{
    const heard = new Map<string, () => void>();
    const channel = {
        readyState: 'open' as RTCDataChannelState, bufferedAmount: 10, bufferedAmountLowThreshold: 0,
        addEventListener: (type: string, fn: () => void) => { heard.set(type, fn); },
        removeEventListener: (type: string) => { heard.delete(type); },
    };
    const client = { _sendQueue: Promise.resolve(), _send_channel: standIn<RTCDataChannel>(channel) };
    let ended = false;
    void WebRTCClient.prototype.waitForDataChannelDrain.call(standIn<InstanceType<typeof WebRTCClient>>(client), 1).then(() => { ended = true; });
    await settle();
    const waited = !ended;
    channel.readyState = 'closed';
    heard.get('close')?.();
    await settle();
    check('a wait for the data channel to drain ends with the channel', waited && ended, `waited=${waited} ended=${ended}`);
}

// A newer send begins while the worker encodes an older one's single message: that message is not sent.
{
    let encoded!: () => void;
    const worker = {
        encodeBinary: (): Promise<{ result: string; hash: number }> => new Promise((r) => { encoded = () => { r({ result: 'QQ==', hash: 1 }); }; }),
    };
    let newest = true;
    const sent: string[] = [];
    const sending = sendClipboardChunked(new Uint8Array([65]), 'text/plain', {
        worker: standIn<ClipboardWorkerBridge>(worker), send: (m: string) => { sent.push(m); },
        waitDrain: () => Promise.resolve(newest), chunkRawBytes: 1024, nextTid: () => 1,
    });
    await settle();
    newest = false;
    encoded();
    await sending;
    check('a send that a newer one overtakes while its one message is encoded sends nothing', sent.length === 0, `sent=${JSON.stringify(sent)}`);
}

// A read of a large copy still under way when a newer copy is read: the older one lands nothing, whatever it ends on.
{
    const clipboardSync = createClipboardSync({ sendRequest: () => {} });
    const sent: unknown[] = [];
    const sendClipboardData = (data: string | ArrayBuffer): Promise<void> => { sent.push(data); return Promise.resolve(); };
    const waiting: ((text: string) => void)[] = [];
    readPermission = null;
    readText = () => new Promise((r) => { waiting.push(r); });
    const sender = createLocalClipboardSender({ isChromium: true, isSharedMode: () => false, canSync: () => true, canRead: () => true, binaryEnabled: () => false, sendClipboardData, clipboardSync });
    const older = sender.readAndSend();
    const newer = sender.readAndSend();
    await settle();
    waiting[1]('the newer copy');
    await newer.catch(() => {});
    waiting[0]('the older copy');
    await older;
    await settle();
    check('a read that ends after a newer one has sent its copy sends nothing', sent.length === 1 && sent[0] === 'the newer copy', `sent=${JSON.stringify(sent)}`);
    // Where the newer read finds nothing, the older one still counts.
    const again = sender.readAndSend();
    const empty = sender.readAndSend();
    await settle();
    waiting[3]('');
    waiting[2]('a later copy');
    await Promise.all([again, empty]);
    check('... and one that ends after an empty read sends its copy', sent.length === 2 && sent[1] === 'a later copy', `sent=${JSON.stringify(sent)}`);
}

// A paste event's copy that finds no connection, or loses it on the way, goes with the next paste of it.
for (const lost of ['clipboardSkipNotConnected', 'clipboardSkipSendFailed']) {
    listeners.length = 0;
    readPermission = null;
    const clipboardSync = createClipboardSync({ sendRequest: () => {} });
    const sent: unknown[] = [];
    let connected = false;
    const g = createClipboardGestures({
        isChromium: false, clipboardSync, canSync: () => true, canRead: () => true, canWrite: () => true, binaryEnabled: () => false,
        sendClipboardData: (data: string | ArrayBuffer, _mime?: string, onSkip?: ClipboardSkip | null) => {
            if (connected) sent.push(data);
            else onSkip?.('no connection', lost);
            return Promise.resolve();
        },
        getSendInFlight: () => null, writer: createDeferredClipboardWriter(),
    });
    g.wire();
    const paste = async (): Promise<void> => {
        const event = { type: 'paste', clipboardData: { items: [], getData: () => 'copied elsewhere' }, preventDefault() {} };
        for (const l of listeners.filter((x) => x.type === 'paste')) l.fn(standIn<KeyboardEvent>(event));
        await settle();
    };
    await paste();
    connected = true;
    await paste();
    check(`a paste is sent again after ${lost}`, sent.length === 1 && sent[0] === 'copied elsewhere', `sent=${JSON.stringify(sent)}`);
    await paste();
    check('... and once', sent.length === 1, `sent=${JSON.stringify(sent)}`);
    g.unwire();
}

process.exit(failed ? 1 : 0);
