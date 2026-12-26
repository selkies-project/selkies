/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A page whose browser refuses it storage, or has no room left in it
 * (`lib/page-storage.ts`), over several loads: what keeps a reload from
 * repeating itself outlives it. A page answered 401 stops reloading, one whose
 * transport the server does not serve turns to the other once, one that goes
 * to another display opens on it, and a tab has an id only where it keeps it.
 * One whose decoder always fails walks the crash ladder of the WebSockets
 * core, its own functions run here, to JPEG and stays there until its user
 * picks an encoder. What a tab holds in place of its user's picks never takes
 * their place in a browser with little room left: the next tab finds the
 * picks. The store that stands in reads as the browser's own, items named like
 * its members too.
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
    await import(`${CORE}/page-storage.ts?load=${load}`), ['storeItem', 'keepForReload', 'keptForReload', 'dropKept', 'outlastsPage', 'endInTab']);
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
    await import(`${CORE}/held-settings.ts?load=${load}`), ['restoreHeldPicks', 'holdKeys', 'holdDisplaySettings', 'releaseHeldSettings']);
const importUtil = async () => freshModule<typeof import('../../web/selkies-web-core/lib/util.ts')>(
    await import(`${CORE}/util.ts?load=${load}`), ['pageTabId', 'rememberSelectedDisplay', 'selectedDisplayId']);

const wsSource = readSource(WS_CORE);
const keyFor = (name: string): string => `app_${name}`;

/** What the WebSockets core does with its page's storage on this load. */
interface Ladder {
    /** The server says what the page's display streams with. */
    display: (values: Record<string, unknown>) => void;
    /** The server's settings arrive, on which a core writes each it has stored again. */
    connect: () => void;
    /** A decoder fails with its software retry spent. */
    crash: () => void;
    /** The user picks an encoder. */
    pick: (encoder: string) => void;
    /** The user picks a setting in a dashboard, which stores it and tells the core. */
    choose: (name: string, value: string) => void;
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
        holds: () => keys, CRASH_COUNT_KEY: 'app_crash_count',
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
    return {
        connect: () => {
            for (const key of Object.keys(PICKS)) {
                const value = globalThis.localStorage.getItem(key);
                if (value !== null) storage.storeItem(key, value);
            }
        },
        display: (values) => { held.holdDisplaySettings(keyFor, 'app', values, 'now'); },
        crash: () => { crash(new Error('decode'), 'test'); },
        pick: (encoder) => { pick(encoder); },
        choose: (name, value) => {
            storage.storeItem(keyFor(name), value);
            held.releaseHeldSettings(keyFor, [name]);
            storage.storeItem(keyFor(name), value);
        },
    };
}

for (const browser of ['working', 'refused', 'full'] as const) {
    openTab(browser);
    const displays: unknown[] = [];
    for (const go of ['display2', 'primary', 'display3']) {
        await loadPage(browser);
        const { rememberSelectedDisplay, selectedDisplayId } = await importUtil();
        displays.push(selectedDisplayId());
        rememberSelectedDisplay(go);
    }
    await loadPage(browser);
    displays.push((await importUtil()).selectedDisplayId());
    check(`${browser} storage: a page that reloads onto another display finds it`, displays.join() === ',display2,primary,display3', displays);
    await loadPage(browser);
    Object.assign(globalThis.location, { search: '?view=1' });
    const viewed = (await importUtil()).selectedDisplayId();
    Object.assign(globalThis.location, { search: '' });
    check(`${browser} storage: a link to view opened in that tab is not for that display`, viewed === null, viewed);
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

const PICKS = { app_encoder: 'h265enc', app_video_crf: '18', app_framerate: '120', app_manual_width: '1920' };
/** The picks a page reads, as text. */
const picks = (): string => Object.keys(PICKS).map((key) => globalThis.localStorage.getItem(key)).join();
/** The next tab of the browser, whose storage the last one left as it is. */
async function nextTab(): Promise<Ladder> {
    page.state = null;
    page.session = browserStore();
    return loadLadder('full');
}
const used = Object.entries(PICKS).reduce((n, [k, v]) => n + k.length + v.length, 0);
const HOLDS: Record<string, [(on: Ladder) => void, string]> = {
    'the display\'s settings': [(on) => { on.display({ encoder: 'av1enc', video_crf: 40, framerate: 144 }); }, 'av1enc,40,144,1920'],
    'a crash\'s fallbacks': [(on) => { on.crash(); }, 'h264enc,25,60,'],
};
for (const [what, [hold, reads]] of Object.entries(HOLDS)) {
    const wrong: Record<'page' | 'reload' | 'next' | 'picked', unknown[]> = { page: [], reload: [], next: [], picked: [] };
    for (let room = 0; room < 300; room += 3) {
        const visit = async (): Promise<Ladder> => {
            page.local = browserStore(PICKS, used + room);
            return nextTab();
        };
        hold(await visit());
        if (picks() !== reads) wrong.page.push([room, picks()]);
        const reloaded = await loadLadder('full');
        reloaded.connect();
        if (picks() !== reads) wrong.reload.push([room, picks()]);
        reloaded.pick('a-longer-encoder');
        await nextTab();
        const encoder = picks().split(',')[0];
        // One there is no room for is lost with its tab, as any setting is; what the tab held never stands in for it.
        if (encoder !== 'a-longer-encoder' && encoder !== PICKS.app_encoder) wrong.picked.push([room, picks()]);
        const tab = await visit();
        hold(tab);
        tab.connect();
        (await loadLadder('full')).connect();
        await nextTab();
        if (picks() !== Object.values(PICKS).join()) wrong.next.push([room, picks()]);
    }
    const said = (list: unknown[]): unknown => [list.length, list[0]];
    check(`little room: the page reads ${what} while it holds them`, wrong.page.length === 0, said(wrong.page));
    check(`little room: and its reload does`, wrong.reload.length === 0, said(wrong.reload));
    check(`little room: the next tab finds its user's picks`, wrong.next.length === 0, said(wrong.next));
    check(`little room: an encoder picked over ${what} is never lost to them`, wrong.picked.length === 0, said(wrong.picked));
}

// The user picks what the tab holds already, over an own pick of the same length or a longer one.
{
    const lost: unknown[] = [];
    for (let room = 0; room < 300; room += 3) {
        page.local = browserStore(PICKS, used + room);
        const tab = await nextTab();
        tab.display({ encoder: 'av1enc', framerate: 144 });
        tab.choose('framerate', '144');
        tab.pick('av1enc');
        await nextTab();
        if (picks() !== 'av1enc,18,144,1920') lost.push([room, picks()]);
    }
    check('little room: a pick equal to what the tab holds is kept as any other', lost.length === 0, [lost.length, lost[0]]);
}

/** A tab that holds shorter values than its user's picks, after which another app of the origin takes the room left. */
async function heldAndFull(): Promise<Ladder> {
    page.local = browserStore(PICKS, 1000);
    const tab = await nextTab();
    tab.display({ encoder: 'av1', video_crf: 4 });
    for (let filler = ''; ; filler += 'x') {
        try {
            page.local.setItem('theirs', filler);
        } catch {
            return tab;
        }
    }
}
await heldAndFull();
await nextTab();
await nextTab();
check('no room left since: the next tabs find their user\'s picks', picks() === Object.values(PICKS).join(), picks());
const picking = await heldAndFull();
picking.choose('video_crf', '23.456');
picking.pick('a-longer-encoder');
await nextTab();
check('no room left since: and what its user picked over the hold', picks().startsWith('a-longer-encoder,23.456,'), picks());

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
