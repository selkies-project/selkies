/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Which value a page stands by for a setting a display streams with, row by
 * row of the table in `lib/held-settings.ts`: a page alone, one beside the
 * display's owner, and one alone after it, for a setting picked, held, or
 * neither. Each row is read three ways: what the dashboard shows, what it
 * would post as derived, and what each transport's core sends on connect, the
 * cores' own functions run over a stand-in page.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { join } from 'node:path';
import vm from 'node:vm';

import { CPU_ENCODE_THREADING_SPEC, RATE_CONTROL_SPEC, USE_PAINT_OVER_QUALITY_SPEC, VIDEO_STREAMING_MODE_SPEC, isSettingPinned, resolveSpec,
    type ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { holdDisplaySettings, isHeldSetting, releaseHeldSettings, restoreHeldPicks, storedChoice, withoutHeldDerived } from '../../web/selkies-web-core/lib/held-settings.ts';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { CORE, WEB, declaration, literal, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, got: unknown, want: unknown): void {
    const ok = JSON.stringify(got) === JSON.stringify(want);
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [held-settings] ${label}  ${JSON.stringify(got)}${ok ? '' : ` instead of ${JSON.stringify(want)}`}`);
}

/** A store whose items are its own properties, as `for...in` over a browser's lists them. */
class Store {
    [name: string]: unknown;
    static {
        for (const name of ['getItem', 'setItem', 'removeItem']) Object.defineProperty(Store.prototype, name, { enumerable: false });
    }
    getItem(name: string): string | null { return Object.hasOwn(this, name) ? String(this[name]) : null; }
    setItem(name: string, value: string): void { this[name] = String(value); }
    removeItem(name: string): void { Reflect.deleteProperty(this, name); }
}

const keyFor = (name: string): string => `app_${name}`;
const page = { localStorage: new Store(), sessionStorage: new Store() };
Object.assign(globalThis, { window: page });
Object.defineProperty(globalThis, 'localStorage', { configurable: true, get: () => page.localStorage });

/** What the page's user picked before, as a dashboard stores it. */
type Stored = Record<string, string>;

/** A browser whose storage has these items, each picked in a dashboard where it starts with `!`. */
function visit(stored: Stored = {}): void {
    page.localStorage = new Store();
    page.sessionStorage = new Store();
    for (const [name, value] of Object.entries(stored)) {
        page.localStorage.setItem(keyFor(name), value.replace('!', ''));
        if (value.startsWith('!')) page.localStorage.setItem(`${keyFor(name)}_explicit_choice`, 'true');
    }
}
const reload = (): void => restoreHeldPicks(keyFor, 'app');
const newTab = (): void => { page.sessionStorage = new Store(); reload(); };
/** The server says what the page's display streams with. */
const display = (values: Record<string, unknown>): string[] => Object.keys(holdDisplaySettings(keyFor, 'app', values, 'now'));

/** The server's settings, as its payload has them. */
const server = (values: Record<string, unknown>): Record<string, ServerSettingEntry> =>
    Object.fromEntries(Object.entries(values).map(([name, value]) => [name, { value }]));

/** What the dashboard shows for paint-over, the rate control and the threads, and the paint-over it would post as derived. */
function dashboard(values: Record<string, unknown>): Record<string, unknown> {
    const settings = server({ use_paint_over_quality: true, video_streaming_mode: false, rate_control_mode: 'cbr', cpu_encode_threading: true, ...values });
    const readStored = (name: string): string | null => page.localStorage.getItem(keyFor(name));
    const read = (name: string): string | null => storedChoice(keyFor, name);
    const ctx = {
        encoder: 'h264enc', allowedRateControl: ['cbr', 'crf'],
        videoStreamingMode: resolveSpec(VIDEO_STREAMING_MODE_SPEC, settings, {}, readStored),
    };
    const paintOver = resolveSpec(USE_PAINT_OVER_QUALITY_SPEC, settings, ctx, read);
    const posts = !isSettingPinned(USE_PAINT_OVER_QUALITY_SPEC, settings, read) && paintOver !== settings.use_paint_over_quality.value
        ? withoutHeldDerived(keyFor, { use_paint_over_quality: paintOver }, ['use_paint_over_quality']) : {};
    return {
        paintOver, posts: posts.use_paint_over_quality,
        rate: resolveSpec(RATE_CONTROL_SPEC, settings, ctx, read), threads: resolveSpec(CPU_ENCODE_THREADING_SPEC, settings, ctx, read),
    };
}

/** A function of a core, over the names it reads. */
function bind(expression: string, scope: Record<string, unknown>): (...args: unknown[]) => unknown {
    const build: unknown = vm.runInThisContext(`(function (${Object.keys(scope).join(', ')}) { return ${expression}; })`);
    const fn: unknown = typeof build === 'function' ? Reflect.apply(build, undefined, Object.values(scope)) : undefined;
    if (typeof fn !== 'function') throw new Error('not a function');
    return (...args: unknown[]): unknown => Reflect.apply(fn, undefined, args);
}

const wsSource = readSource(CORE);
const wrSource = readSource(join(WEB, 'selkies-wr-core.ts'));
const SHARED = {
    streamDensity: () => 1, reportedStreamDensity: 1, framerateAsked: null, requestedStreamFramerate: () => null, effectiveScalingDpi: () => 96,
    detectedKeyboardLayout: null, currentColorScheme: () => 'dark', useCssScaling: false, storedChoice, isHeldSetting,
};
const param = (parse: (value: string) => unknown) => (name: string, fallback: unknown): unknown => {
    const value = page.localStorage.getItem(keyFor(name));
    return value === null ? fallback : parse(value);
};
const manualWindow = { get localStorage() { return page.localStorage; }, manual_resolution: true, manualResolution: false };
const wsPayload = bind(declaration(wsSource, 'getCurrentSettingsPayload'), {
    ...SHARED, window: manualWindow, prefixedStorageKey: keyFor, getIntParam: param(Number), getStringParam: param(String), getBoolParam: param((v) => v === 'true'),
    encoderIsFallback: () => false, manual_width: 1280, manual_height: 720, alignResolution: (n: number) => n, displayId: 'primary', displayPosition: 'right',
    pageTabId: () => 'tab', recalledCcStart: () => null, currentDisplayScale: () => 1,
    sendsStored: bind(literal(wsSource, 'sendsStored'), {
        storedChoice, isHeldSetting, prefixedStorageKey: keyFor, postedExplicitOnly: new Set<string>(),
        EXPLICIT_ONLY_SETTINGS: ['use_paint_over_quality', 'cpu_encode_threading'],
    }),
});
let wrSent: unknown;
const wrSend = bind(declaration(wrSource, 'sendClientPersistedSettings'), {
    ...SHARED, window: manualWindow, isSharedMode: false, storageAppName: 'app', storageDisplayId: 'primary', PER_DISPLAY_SETTINGS: [], storageKeyFor: keyFor,
    canReceiveEncoder: () => true, reportedDisplayScale: 1, measuredDisplayScale: () => 1, persistentSettingsSent: false, manualWidth: null, manualHeight: null,
    console: { log: () => {}, error: console.error },
    webrtc: { sendDataChannelMessage: (m: string) => { wrSent = JSON.parse(m.slice('SETTINGS,'.length)); } },
});

/** Turbo, paint-over and the threads as each core sends them on connect; one value where the two agree. */
function sent(): unknown {
    wrSend();
    const [ws, wr] = [fields(wsPayload()), fields(wrSent)].map((s) =>
        ({ turbo: s.video_streaming_mode, paintOver: s.use_paint_over_quality, threads: s.cpu_encode_threading, rate: s.rate_control_mode }));
    return JSON.stringify(ws) === JSON.stringify(wr) ? ws : { ws, wr };
}

visit({ use_paint_over_quality: '!false', cpu_encode_threading: '!false' });
reload();
check('alone, picked: shown', dashboard({}), { paintOver: false, rate: 'cbr', threads: false });
check('alone, picked: sent', sent(), { paintOver: false, threads: false });
visit({ video_streaming_mode: 'true', use_paint_over_quality: 'true', cpu_encode_threading: 'true' });
reload();
check('alone, neither: shown as derived, and posted', dashboard({ cpu_encode_threading: false }), { paintOver: false, posts: false, rate: 'cbr', threads: false });
check('alone, neither: an echo is not sent', sent(), { turbo: true });

const RUNS = { video_streaming_mode: true, use_paint_over_quality: true, rate_control_mode: 'crf', cpu_encode_threading: true };
visit();
display(RUNS);
check('beside, nothing stored: the display\'s values are shown, none derived', dashboard({ use_paint_over_quality: false }), { paintOver: true, rate: 'crf', threads: true });
display({ ...RUNS, use_paint_over_quality: false });
check('beside: and as the owner changes them', dashboard({}).paintOver, false);

const OFF = { video_streaming_mode: false, use_paint_over_quality: false, rate_control_mode: 'cbr', cpu_encode_threading: true };
visit({ video_streaming_mode: 'true', use_paint_over_quality: 'false' });
check('beside, an echo equal to the display\'s value: taken as held', display(OFF).includes('use_paint_over_quality'), true);
check('beside, an echo equal to the display\'s value: shown, not derived anew', dashboard({ use_paint_over_quality: false }), { paintOver: false, rate: 'cbr', threads: true });
check('beside: the same values told again change nothing', display(OFF), []);
newTab();
check('a later visit has its echo and its own Turbo back', [dashboard({}).posts, sent()], [false, { turbo: true }]);

visit({ use_paint_over_quality: '!true' });
display(OFF);
check('beside, picked otherwise: the display\'s value is shown', dashboard({}).paintOver, false);
releaseHeldSettings(keyFor, ['use_paint_over_quality']);
page.localStorage.setItem(keyFor('use_paint_over_quality'), 'true');
check('beside, picked there: the pick is shown and sent', [dashboard({}).paintOver, fields(sent()).paintOver], [true, true]);
display({ ...OFF, use_paint_over_quality: true });
check('beside, picked there: and stands as the display takes it', [dashboard({}).paintOver, fields(sent()).paintOver], [true, true]);

visit({ video_streaming_mode: 'false' });
display({ ...RUNS, use_paint_over_quality: false });
reload();
check('alone once beside: what it held is shown, against a server started anew', dashboard({}), { paintOver: false, rate: 'crf', threads: true });
check('alone once beside: and sent with the rest', sent(), { turbo: true, paintOver: false, rate: 'crf' });
check('alone once beside: the threads are the server\'s, whose encoder settles them', dashboard({ cpu_encode_threading: false }).threads, false);
releaseHeldSettings(keyFor, ['video_streaming_mode', 'use_paint_over_quality']);
page.localStorage.setItem(keyFor('video_streaming_mode'), 'false');
check('alone once beside: a pick of Turbo has paint-over derived again', dashboard({ use_paint_over_quality: false }).posts, true);

visit({ cpu_encode_threading: '!false' });
display(RUNS);
reload();
check('threads picked, held as the display has them: neither shown from storage nor sent', [dashboard({}).threads, fields(sent()).threads], [true, undefined]);
newTab();
check('threads picked: back on a later visit', [dashboard({}).threads, fields(sent()).threads], [false, false]);

console.log(`[held-settings] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
