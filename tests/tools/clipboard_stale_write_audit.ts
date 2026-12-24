/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A session copy never lands over a newer local one. The engine stood in for
 * here is Firefox's: a page writes only on a user activation, one write at a
 * time, a newer write or an `execCommand` copy ending the one under way with
 * a refusal, and no way to see what another application copied. On Ctrl+C the
 * gesture's write and the pushed copy's compete there, and a refused one the
 * page kept for the next click, after the copy had arrived another way, put
 * the session's old text over whatever the user had copied since.
 *
 * The other half is that nothing is given up too early: a copy refused with
 * the fallback failing as well still lands at the next gesture, as do one an
 * application made by itself and one made while the user was away.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { StandIn } from './stand_in.ts';

/** An event as the module's listeners read it. */
interface FakeEvent {
    type: string;
    target?: unknown;
    key?: string;
    ctrlKey?: boolean;
    clipboardData?: { setData: (type: string, value: string) => void };
    preventDefault: () => void;
    stopPropagation: () => void;
    stopImmediatePropagation: () => void;
}

/** A clipboard item as the module builds one: the data of each type, awaited when written. */
class FakeClipboardItem {
    items: Record<string, Blob | Promise<Blob>>;
    constructor(items: Record<string, Blob | Promise<Blob>>) { this.items = items; }
}

/** A text field: the form fields of the page, and the textarea the fallback copies from. */
class FakeField {
    id = '';
    tagName = 'TEXTAREA';
    value = '';
    style: Record<string, string> = {};
    selectionStart = 0;
    selectionEnd = 0;
    onCopy: ((ev: FakeEvent) => void) | null = null;
    addEventListener(type: string, fn: (ev: FakeEvent) => void): void { if (type === 'copy') this.onCopy = fn; }
    setAttribute(): void { /* the markup is not under test */ }
    focus(): void { page.activeElement = this; }
    select(): void { this.setSelectionRange(0, this.value.length); }
    setSelectionRange(from: number, to: number): void { this.selectionStart = from; this.selectionEnd = to; }
}

/** What the engine allows, and what the local clipboard holds by type. */
const engine = { activation: true, fallback: true, focused: true };
let local: Record<string, string> = {};
/** Ends the write under way, as a newer one does. */
let endWrite: (() => void) | null = null;

const overlay = new FakeField();
overlay.id = 'overlayInput';
const page: { activeElement: FakeField; hidden: boolean } = { activeElement: overlay, hidden: false };
const listeners: Array<{ type: string; fn: (ev: FakeEvent) => void }> = [];

/** Hands an event to the window's listeners. */
function dispatch(type: string, init: Partial<FakeEvent> = {}): void {
    let stopped = false;
    const ev: FakeEvent = {
        type,
        preventDefault: () => {},
        stopPropagation: () => {},
        stopImmediatePropagation: () => { stopped = true; },
        ...init,
    };
    for (const l of listeners.filter((x) => x.type === type)) if (!stopped) l.fn(ev);
}

Object.assign(globalThis, {
    window: {
        isSecureContext: true,
        addEventListener: (type: string, fn: (ev: FakeEvent) => void) => listeners.push({ type, fn }),
        removeEventListener: () => {},
        getSelection: () => null,
    } satisfies StandIn<Window>,
    document: Object.assign(page, {
        hasFocus: () => engine.focused,
        addEventListener: (type: string, fn: (ev: FakeEvent) => void) => listeners.push({ type, fn }),
        createElement: () => new FakeField(),
        body: { appendChild: () => {}, removeChild: () => { page.activeElement = overlay; } },
        execCommand(): boolean {
            if (!engine.fallback) return false;
            endWrite?.();
            const field = page.activeElement;
            const own: Record<string, string> = {};
            field.onCopy?.({
                type: 'copy', preventDefault: () => {}, stopPropagation: () => {}, stopImmediatePropagation: () => {},
                clipboardData: { setData: (type, value) => { own[type] = value; } },
            });
            local = Object.keys(own).length ? own : { 'text/plain': field.value };
            return true;
        },
    }),
    HTMLInputElement: class {},
    HTMLTextAreaElement: FakeField,
    ClipboardItem: FakeClipboardItem,
});
Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
        clipboard: {
            async write(items) {
                const refusal = (): DOMException => new DOMException('Clipboard write is not allowed.', 'NotAllowedError');
                if (!engine.activation || !engine.focused) throw refusal();
                endWrite?.();
                let ended = false;
                const end = new Promise<never>((_, reject) => { endWrite = () => { ended = true; reject(refusal()); }; });
                end.catch(() => {});
                const mine = endWrite;
                const item = items[0];
                if (!(item instanceof FakeClipboardItem)) throw new Error('the module wrote an item of another class');
                const values: Record<string, string> = {};
                for (const [type, data] of Object.entries(item.items)) {
                    values[type] = await (await Promise.race([data, end])).text();
                }
                // The engine takes the data a moment after the page has given it.
                await Promise.race([new Promise((r) => { setTimeout(r, 2); }), end]);
                if (ended) return;
                local = values;
                if (endWrite === mine) endWrite = null;
            },
        },
    } satisfies StandIn<Navigator>,
});

const {
    CLIPBOARD_FLAVOURS_MIME, createClipboardGestures, createClipboardSync, createDeferredClipboardWriter,
    createIncomingClipboard, packClipboardFlavours,
} = await import('../../web/selkies-web-core/lib/clipboard-sync.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [clip-stale-write] ${label}  ${String(detail)}`);
}

const tick = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 20); });

/** A page on a session: what the session copies, and what the user does. */
interface Session {
    /** The session's clipboard changed to plain text, with markup beside it where given, or to an image. */
    copies: (text: string, html?: string) => Promise<void>;
    copiesImage: () => Promise<void>;
    /** Ctrl+C on the stream, which the session answers with `text`. */
    ctrlC: (text: string, html?: string) => Promise<void>;
}

/** A fresh page, its engine allowing everything and the user in it. */
function session(): Session {
    listeners.length = 0;
    endWrite = null;
    Object.assign(engine, { activation: true, fallback: true, focused: true });
    page.activeElement = overlay;
    page.hidden = false;
    local = { 'text/plain': 'what the user had' };
    const clipboardSync = createClipboardSync({ sendRequest: () => {} });
    const writer = createDeferredClipboardWriter();
    let payload: { result: string | ArrayBuffer; mime: string } = { result: '', mime: 'text/plain' };
    const incoming = createIncomingClipboard({
        worker: {
            decode: () => Promise.resolve(typeof payload.result === 'string'
                ? { result: payload.result, mimeType: payload.mime, byteLength: payload.result.length }
                : { result: payload.result, mimeType: payload.mime, byteLength: payload.result.byteLength, hash: copied }),
            decodeStream: () => { throw new Error('nothing here comes in parts'); },
        },
        clipboardSync,
        writer,
        toPng: (blob) => Promise.resolve(blob),
        canWriteLocal: () => true,
        binaryEnabled: () => true,
        onPreview: () => {},
        onImageWritten: () => {},
        onImageWriteFailed: () => {},
    });
    createClipboardGestures({
        isChromium: false,
        clipboardSync,
        sendClipboardData: () => Promise.resolve(),
        canSync: () => true,
        canRead: () => true,
        canWrite: () => true,
        binaryEnabled: () => true,
        getSendInFlight: () => null,
        getDeferredWriteLanding: () => writer.getLanding(),
        hasPendingServerWrite: () => writer.hasPending(),
        writer,
    }).wire();
    let copied = 0;
    const arrive = async (result: string | ArrayBuffer, mime: string): Promise<void> => {
        copied++;
        payload = { result, mime };
        incoming.single(mime, '', false);
        await tick();
    };
    const copies = (text: string, html?: string): Promise<void> => (html
        ? arrive(packClipboardFlavours({ html, text }), CLIPBOARD_FLAVOURS_MIME) : arrive(text, 'text/plain'));
    return {
        copies,
        copiesImage: () => arrive(new Uint8Array([1, 2, 3]).buffer, 'image/png'),
        async ctrlC(text, html) {
            dispatch('keydown', { key: 'c', ctrlKey: true });
            await tick();
            await copies(text, html);
        },
    };
}

/** The user clicks in the page. */
async function click(): Promise<void> {
    engine.activation = true;
    dispatch('pointerdown');
    await tick();
}

/** The user goes to another application. */
function leave(): void {
    engine.focused = false;
    engine.activation = false;
    dispatch('blur', { target: globalThis.window });
}

/** The user comes back. */
async function comeBack(): Promise<void> {
    engine.focused = true;
    dispatch('focus', { target: globalThis.window });
    await tick();
}

/** The page is hidden or shown, which is all a phone tells when the user changes applications. */
async function show(hidden: boolean): Promise<void> {
    page.hidden = hidden;
    engine.activation = false;
    dispatch('visibilitychange');
    await tick();
}

const plain = (): string | undefined => local['text/plain'];

// The copy the session answers Ctrl+C with, against one made elsewhere since.
// Nothing tells the page of that one, not even a blur: a clipboard tool took no focus.
{
    const s = session();
    await s.ctrlC('copied in the session');
    check('Ctrl+C in the session reaches the local clipboard', plain() === 'copied in the session', plain());
    local = { 'text/plain': 'copied since' };
    await click();
    check('the next click leaves a newer local copy alone', plain() === 'copied since', plain());
}
{
    const s = session();
    // The engine refuses every write, and only the fallback copies.
    engine.activation = false;
    await s.ctrlC('through the fallback');
    check('where every write is refused, the fallback delivers the copy', plain() === 'through the fallback', plain());
    local = { 'text/plain': 'copied since' };
    await click();
    check('what the fallback delivered is not written again', plain() === 'copied since', plain());
}
{
    const s = session();
    engine.activation = false;
    await s.ctrlC('rich text', '<b>rich</b> text');
    check('the fallback brings the markup along', local['text/html'] === '<b>rich</b> text' && plain() === 'rich text', JSON.stringify(local));
    local = { 'text/plain': 'copied since' };
    await click();
    check('and formatted text is not written again either', plain() === 'copied since', plain());
}
{
    const s = session();
    await s.ctrlC('rich text', '<b>rich</b> text');
    check('Ctrl+C on formatted text brings its markup', local['text/html'] === '<b>rich</b> text', JSON.stringify(local));
}

// What still has to wait for the next gesture does.
{
    const s = session();
    engine.activation = false;
    engine.fallback = false;
    await s.ctrlC('refused twice');
    check('a copy the fallback fails for as well is not on the local clipboard yet', plain() === 'what the user had', plain());
    await click();
    check('and lands at the next click', plain() === 'refused twice', plain());
}
{
    const s = session();
    engine.activation = false;
    await s.copies('by the application itself');
    await click();
    check('a copy an application made by itself lands at the next click', plain() === 'by the application itself', plain());
}
{
    const s = session();
    leave();
    await s.copies('while the user was away');
    await comeBack();
    check('a copy made while the user is away waits for a gesture', plain() === 'what the user had', plain());
    await click();
    check('and lands at the first one after the return', plain() === 'while the user was away', plain());
}
{
    const s = session();
    engine.activation = false;
    await s.copiesImage();
    await click();
    check('an image waits for the next gesture as text does', 'image/png' in local, JSON.stringify(Object.keys(local)));
}
{
    const s = session();
    engine.activation = false;
    engine.fallback = false;
    await s.ctrlC('older text');
    engine.fallback = true;
    await s.copies('newer text');
    await click();
    check('of two waiting copies the newer lands', plain() === 'newer text', plain());
}
{
    // The answer to a Ctrl+C is overtaken by an image before its fallback runs.
    const s = session();
    engine.activation = false;
    dispatch('keydown', { key: 'c', ctrlKey: true });
    await tick();
    await Promise.all([s.copies('overtaken'), s.copiesImage()]);
    await click();
    check('a fallback never puts text over a newer image', 'image/png' in local, JSON.stringify(Object.keys(local)));
}

// The user leaves, or copies in the page: whatever still waits is older.
for (const [what, make] of [
    ['text', (s: Session): Promise<void> => s.copies('left behind')],
    ['an image', (s: Session): Promise<void> => s.copiesImage()],
] as const) {
    const s = session();
    engine.activation = false;
    await make(s);
    leave();
    local = { 'text/plain': 'copied outside' };
    await comeBack();
    await click();
    check(`${what} still waiting when the user left never lands over a copy made outside`, plain() === 'copied outside', JSON.stringify(Object.keys(local)));
}
{
    const s = session();
    engine.activation = false;
    await s.copies('left behind');
    await show(true);
    local = { 'text/plain': 'copied outside' };
    await show(false);
    await click();
    check('being hidden without losing the focus is leaving too', plain() === 'copied outside', plain());
}
{
    const s = session();
    leave();
    await s.copies('while the user was away');
    await show(true);
    await show(false);
    await comeBack();
    await click();
    check('a copy made while away outlives the window being hidden after it', plain() === 'while the user was away', plain());
}
{
    const s = session();
    engine.activation = false;
    await s.copies('waiting');
    dispatch('blur', { target: overlay });
    await click();
    check('the focus moving within the page is no leaving it', plain() === 'waiting', plain());
}
for (const type of ['copy', 'cut']) {
    const s = session();
    engine.activation = false;
    await s.copies('waiting');
    const field = new FakeField();
    field.value = 'typed in the settings';
    field.select();
    page.activeElement = field;
    local = { 'text/plain': field.value };
    dispatch(type);
    await click();
    check(`a ${type} in the page's own fields outlives a waiting session copy`, plain() === 'typed in the settings', plain());
}
{
    const s = session();
    engine.activation = false;
    await s.copies('waiting');
    // What a Ctrl+C on the stream fires in the page: an event with nothing selected.
    dispatch('copy');
    await click();
    check('a copy event that takes nothing retires nothing', plain() === 'waiting', plain());
}

console.log(failed ? `\n${failed} FAILED` : '\nclean');
process.exit(failed ? 1 : 0);
