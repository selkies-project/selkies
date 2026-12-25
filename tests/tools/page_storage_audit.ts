/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A page whose browser refuses it storage, or has no room left in it
 * (`lib/page-storage.ts`), over several loads: what keeps a reload from
 * repeating itself outlives it. A page answered 401 stops reloading, one whose
 * transport the server does not serve turns to the other once, and a tab has
 * an id only where it keeps it. One whose decoder always fails walks the crash
 * ladder of the WebSockets core, its own functions run here, to JPEG and stays
 * there until its user picks an encoder. The store that stands in reads as the
 * browser's own, items named like its members too.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { registerHooks } from 'node:module';

import { CORE as WS_CORE, bind, declaration, readSource } from './core_source.ts';
import { freshModule } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [page-storage] ${label}  ${JSON.stringify(detail)}`);
}

/** A browser's store: its items are its own properties, never in the way of its members, and past `quota` characters a write throws. */
function browserStore(items: Record<string, string> = {}, quota = Infinity): Storage {
    const held = new Map(Object.entries(items));
    const size = (): number => [...held].reduce((n, [k, v]) => n + k.length + v.length, 0);
    const members = {
        get length(): number { return held.size; },
        key: (i: number): string | null => [...held.keys()][i] ?? null,
        getItem: (k: string): string | null => held.get(k) ?? null,
        setItem: (k: string, v: string): void => {
            if (size() - (held.has(k) ? k.length + (held.get(k) ?? '').length : 0) + k.length + v.length > quota) {
                throw new DOMException('no room', 'QuotaExceededError');
            }
            held.set(k, v);
        },
        removeItem: (k: string): void => { held.delete(k); },
        clear: (): void => { held.clear(); },
    };
    return new Proxy<Storage>(members, {
        ownKeys: () => [...held.keys()],
        getOwnPropertyDescriptor: (_, k) => (held.has(String(k))
            ? { value: held.get(String(k)), enumerable: true, configurable: true, writable: true } : undefined),
    });
}

/** What a browser gives its page. */
type Browser = 'working' | 'refused' | 'full';

let load = 0;
// A page's load runs its scripts anew: what a module imported under a query imports, it imports under the same one.
registerHooks({
    resolve: (specifier, context, next) => {
        const query = /\?load=\d+$/.exec(context.parentURL ?? '')?.[0] ?? '';
        const found = next(specifier, context);
        return query && found.url.startsWith('file:') && !found.url.includes('?') ? { ...found, url: found.url + query } : found;
    },
});

const page: { state: unknown; reloads: number; local: Storage; session: Storage } = {
    state: null, reloads: 0, local: browserStore(), session: browserStore(),
};
console.warn = () => {};
Object.defineProperty(globalThis, 'location', {
    configurable: true,
    value: { href: 'https://h/', origin: 'https://h', pathname: '/', reload: (): void => { page.reloads++; } },
});
Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { maxTouchPoints: 0 } });
Object.assign(globalThis, {
    window: globalThis,
    addEventListener: () => {},
    history: {
        get state(): unknown { return structuredClone(page.state); },
        replaceState: (state: unknown): void => { page.state = structuredClone(state); },
    },
});

/** A tab opened anew in a browser of this kind. */
function openTab(browser: Browser): void {
    const store = (): Storage => (browser === 'full' ? browserStore({ a: '1' }, 2) : browserStore());
    Object.assign(page, { state: null, reloads: 0, local: store(), session: store() });
    giveStores(browser);
}

/** Puts the browser's own stores on the page, as each load finds them. */
function giveStores(browser: Browser): void {
    for (const [name, store] of [['localStorage', page.local], ['sessionStorage', page.session]] as const) {
        Object.defineProperty(globalThis, name, {
            configurable: true,
            get: () => {
                if (browser === 'refused') throw new DOMException('refused', 'SecurityError');
                return store;
            },
        });
    }
}

const CORE = '../../web/selkies-web-core/lib';
const importPageStorage = async () => freshModule<typeof import('../../web/selkies-web-core/lib/page-storage.ts')>(
    await import(`${CORE}/page-storage.ts?load=${load}`), ['storeItem', 'keepForReload', 'keptForReload', 'dropKept', 'outlastsPage']);
/** The page loads: its stores are the browser's again, and page-storage.ts runs first, as in every entry point. */
async function loadPage(browser: Browser): Promise<void> {
    load++;
    giveStores(browser);
    await import(`${CORE}/page-storage.ts?load=${load}`);
}
const importModeSwitch = async () => freshModule<typeof import('../../web/selkies-web-core/lib/mode-switch.ts')>(
    await import(`${CORE}/mode-switch.ts?load=${load}`), ['flipStreamMode', 'streamModeSettled', 'storedStreamMode']);
const importAuthGuard = async () => freshModule<typeof import('../../web/selkies-web-core/lib/auth-guard.ts')>(
    await import(`${CORE}/auth-guard.ts?load=${load}`), ['installAuthGuard']);
const importHeldSettings = async () => freshModule<typeof import('../../web/selkies-web-core/lib/held-settings.ts')>(
    await import(`${CORE}/held-settings.ts?load=${load}`), ['restoreHeldPicks', 'holdKeys']);
const importUtil = async () => freshModule<typeof import('../../web/selkies-web-core/lib/util.ts')>(
    await import(`${CORE}/util.ts?load=${load}`), ['pageTabId']);

const wsSource = readSource(WS_CORE);
const keyFor = (name: string): string => `app_${name}`;

/** What the WebSockets core does with its page's storage on this load. */
interface Ladder {
    /** A decoder fails with its software retry spent. */
    crash: () => void;
    /** The user picks an encoder. */
    pick: (encoder: string) => void;
}

/** The page loads the WebSockets core, whose crash ladder runs over its storage. */
async function loadLadder(browser: Browser): Promise<Ladder> {
    await loadPage(browser);
    const storage = await importPageStorage();
    const held = await importHeldSettings();
    held.restoreHeldPicks(keyFor, 'app');
    const keys = held.holdKeys(keyFor, 'app');
    const stored: Record<string, unknown> = {
        ...storage, ...held, window: globalThis, prefixedStorageKey: keyFor, fallbackStamp: (why: string) => why,
        ENCODER_PICK_KEY: keys.encoderPick, FALLBACK_TAB_KEY: keys.fallbackTab, CRASH_COUNT_KEY: 'app_crash_count',
        getStringParam: (name: string, fallback: string) => globalThis.localStorage.getItem(keyFor(name)) ?? fallback,
        setStringParam: (name: string, value: string) => { storage.storeItem(keyFor(name), value); },
    };
    Object.assign(globalThis, { isFallingBack: false });
    const crash = bind(declaration(wsSource, 'initiateFallback'), {
        ...stored, answerTenBitDecodeError: () => false, softwareDecodeAttempted: true, softwareDecodeSwitchedAt: -Infinity, SOFTWARE_DECODE_SETTLE_MS: 0,
        currentEncoderMode: globalThis.localStorage.getItem(keyFor('encoder')) ?? 'h264enc', codecOfEncoder: () => 'h264', isVideoEncoder: () => true,
        isSharedMode: false, preferSoftwareDecode: false, rememberSoftwareDecode: () => {}, websocket: null, metricsIntervalId: null, statusDisplayElement: null,
        console: { log: () => {}, warn: () => {}, error: () => {} }, setTimeout: (reload: () => void) => { reload(); },
        storeFallbackEncoder: bind(declaration(wsSource, 'storeFallbackEncoder'), stored),
        holdCrashSafeSettings: bind(declaration(wsSource, 'holdCrashSafeSettings'), stored),
    });
    const pick = bind(declaration(wsSource, 'storeEncoderPick'), stored);
    return { crash: () => { crash(new Error('decode'), 'test'); }, pick: (encoder) => { pick(encoder); } };
}

for (const browser of ['working', 'refused', 'full'] as const) {
    openTab(browser);
    for (let before = -1; before < page.reloads && page.reloads < 8;) {
        before = page.reloads;
        await loadPage(browser);
        globalThis.fetch = () => Promise.resolve(new Response('', { status: 401 }));
        (await importAuthGuard()).installAuthGuard();
        await globalThis.fetch('https://h/api/status');
    }
    check(`${browser} storage: a page whose requests stay 401 reloads twice and stops`, page.reloads === 2, page.reloads);

    openTab(browser);
    const started: string[] = [];
    let turns = 0;
    for (let i = 0; i < 4; i++) {
        await loadPage(browser);
        const { flipStreamMode, storedStreamMode } = await importModeSwitch();
        started.push(storedStreamMode() ?? 'websockets');
        // The server serves neither here: the first turn stands, and no later load turns back.
        if (flipStreamMode(started.at(-1) === 'webrtc' ? 'websockets' : 'webrtc')) turns++;
    }
    check(`${browser} storage: a page refused its transport turns to the other, once`,
        turns === 1 && started.join() === 'websockets,webrtc,webrtc,webrtc', [turns, started]);
    await loadPage(browser);
    (await importModeSwitch()).streamModeSettled();
    await loadPage(browser);
    const settled = await importModeSwitch();
    check(`${browser} storage: one that connected may turn again, from the transport it used`,
        settled.storedStreamMode() === 'webrtc' && settled.flipStreamMode('websockets') && settled.storedStreamMode() === 'websockets');

    openTab(browser);
    const encoders: string[] = [];
    const encoder = (): string => globalThis.localStorage.getItem(keyFor('encoder')) ?? 'the server\'s';
    for (let before = -1; before < page.reloads && page.reloads < 8;) {
        before = page.reloads;
        const ladder = await loadLadder(browser);
        encoders.push(encoder());
        if (encoder() !== 'jpeg') ladder.crash();
    }
    check(`${browser} storage: a page whose decoder always fails ends on JPEG after three reloads`,
        encoders.join() === "the server's,h264enc,h264enc,jpeg", encoders);
    (await loadLadder(browser)).pick('h264enc');
    await loadLadder(browser);
    check(`${browser} storage: and leaves it for the encoder its user picks`, encoder() !== 'jpeg', encoder());

    openTab(browser);
    const ids: (string | null)[] = [];
    for (let i = 0; i < 2; i++) {
        await loadPage(browser);
        const { pageTabId } = await importUtil();
        ids.push(pageTabId(), pageTabId());
    }
    check(`${browser} storage: ${browser === 'working' ? 'a tab keeps its id' : 'a tab says no id, having none to keep'}`,
        browser === 'working' ? ids[0] !== null && new Set(ids).size === 1 : ids.every((id) => id === null), ids);
}

openTab('refused');
load++;
page.state = { of: 'the host' };
const first = await importPageStorage();
first.keepForReload('sessionStorage', 'x', '1');
check('what the history keeps leaves its host\'s state in place', JSON.stringify(page.state).startsWith('{"of":"the host"'), page.state);
load++;
const second = await importPageStorage();
check('another copy of the module knows the store that stands in', !second.outlastsPage('sessionStorage', 'x') && second.keptForReload('sessionStorage', 'x') === '1');
second.dropKept('sessionStorage', 'x');
check('an item dropped is gone', first.keptForReload('sessionStorage', 'x') === null, page.state);
page.state = ['of the host'];
first.keepForReload('sessionStorage', 'x', '1');
check('and a state that is no plain object is left alone', JSON.stringify(page.state) === '["of the host"]', page.state);

for (const name of ['length', 'key', 'getItem', 'setItem', 'removeItem', 'clear', 'constructor', '__proto__']) {
    openTab('full');
    page.local = browserStore(Object.fromEntries([[name, 'theirs'], ['b', '2']]), name.length + 8);
    giveStores('full');
    load++;
    let read: unknown;
    try {
        (await importPageStorage()).storeItem('ours', 'value');
        const store = globalThis.localStorage;
        store.removeItem('b');
        const listed: string[] = [];
        for (const key in store) if (Object.hasOwn(store, key)) listed.push(key);
        read = [store.getItem('ours'), store.getItem(name), store.length, store.key(0), store.key(1), store.key(2), listed, page.local.getItem('b')];
    } catch (e) {
        read = String(e);
    }
    check(`a full store with another app's item "${name}" is stood in for`,
        JSON.stringify(read) === JSON.stringify(['value', 'theirs', 2, name, 'ours', null, ['ours'], null]), read);
}

console.log(`[page-storage] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
