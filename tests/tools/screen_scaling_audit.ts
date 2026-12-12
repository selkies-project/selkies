/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The scaling picks a page keeps per screen, the operator's scaling_dpi that
 * overrides them, and the watch that reports a move to another screen but
 * not a zoom, in Chromium's and Gecko's ways of reporting the screen
 * (lib/screen-scaling.ts). The keys and the watch read only the window's
 * screen, its storage, and its events, so a window moved between screens is
 * a stand-in whose screen size changes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { StandIn } from './stand_in.ts';

/** The stand-in window's screen: an event target whose size the checks set. */
class FakeScreen extends EventTarget {
    width = 1512;
    height = 982;
}

/** The stand-in window's storage. */
const store = new Map<string, string>();
/** Where the stand-in window's own events go. */
const windowEvents = new EventTarget();
/** A Chromium user agent: the screen's CSS size holds under zoom. */
const CHROMIUM_UA = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36';
/** A Gecko user agent: the screen's CSS size follows zoom. */
const GECKO_UA = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:161.0) Gecko/20100101 Firefox/161.0';

/** The stand-in window: events, a screen, a density the checks set, and storage. */
const page = {
    screen: new FakeScreen(),
    devicePixelRatio: 2,
    navigator: { userAgent: CHROMIUM_UA },
    addEventListener: windowEvents.addEventListener.bind(windowEvents),
    removeEventListener: windowEvents.removeEventListener.bind(windowEvents),
    dispatchEvent: windowEvents.dispatchEvent.bind(windowEvents),
    localStorage: {
        getItem: (key: string): string | null => store.get(key) ?? null,
        setItem: (key: string, value: string): void => { store.set(key, value); },
        removeItem: (key: string): void => { store.delete(key); },
        get length(): number { return store.size; },
        key: (index: number): string | null => [...store.keys()][index] ?? null,
    },
    matchMedia: (): EventTarget => new EventTarget(),
} satisfies StandIn<Window>;
Object.assign(globalThis, { window: page });

const { operatorScalingDpi, screenIdentity, screenScopedKey, watchScreen, PER_SCREEN_SETTINGS } = await import(
    '../../web/selkies-web-core/lib/screen-scaling.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [screen-scaling] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

/** Puts the window on a screen of `width` x `height` CSS pixels. */
function moveTo(width: number, height: number): void {
    page.screen.width = width;
    page.screen.height = height;
}

check('the UI scaling and HiDPI picks are kept per screen',
    PER_SCREEN_SETTINGS.includes('scaling_dpi') && PER_SCREEN_SETTINGS.includes('useCssScaling'), PER_SCREEN_SETTINGS);

{
    moveTo(1512, 982);
    const landscape = screenIdentity();
    moveTo(982, 1512);
    const portrait = screenIdentity();
    check('a screen is named by its size, the longer side first', landscape === '1512x982', landscape);
    check('a screen turned portrait keeps its name', portrait === landscape, portrait);
    moveTo(0, 0);
    check('a screen of no size has no name', screenIdentity() === '', screenIdentity());
    check('without a screen name a key is left as it is', screenScopedKey('scaling_dpi', 'app_scaling_dpi') === 'app_scaling_dpi');
}

{
    moveTo(1512, 982);
    check('a setting kept once is not scoped', screenScopedKey('encoder', 'app_encoder') === 'app_encoder');
    const laptop = screenScopedKey('scaling_dpi', 'app_scaling_dpi');
    moveTo(2560, 1440);
    const monitor = screenScopedKey('scaling_dpi', 'app_scaling_dpi');
    check('each screen has a key of its own', laptop === 'app_scaling_dpi@1512x982' && monitor === 'app_scaling_dpi@2560x1440',
        [laptop, monitor]);
    check('the display suffix comes before the screen',
        screenScopedKey('scaling_dpi', 'app_scaling_dpi_display2') === 'app_scaling_dpi_display2@2560x1440');
}

{
    // A pick made on one screen is that screen's: the other reads none and
    // falls back to its derived default, and moving back finds it again.
    store.clear();
    moveTo(1512, 982);
    page.localStorage.setItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi'), '192');
    moveTo(2560, 1440);
    const onMonitor = page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi'));
    check('a screen with no pick of its own reads none', onMonitor === null, onMonitor);
    page.localStorage.setItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi'), '120');
    moveTo(1512, 982);
    const back = page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi'));
    check('moving back finds the first screen\'s pick', back === '192', back);
    moveTo(2560, 1440);
    const again = page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi'));
    check('and the second screen keeps its own', again === '120', again);
}

{
    // An operator's scaling_dpi holds on every screen; otherwise the client picks.
    check('no payload leaves the pick to the client', operatorScalingDpi(null) === null);
    check('a free scaling_dpi leaves the pick to the client',
        operatorScalingDpi({ scaling_dpi: { value: '144' } }) === null);
    check('a locked scaling_dpi holds', operatorScalingDpi({ scaling_dpi: { value: '144', locked: true } }) === 144);
    check('an overridden scaling_dpi holds', operatorScalingDpi({ scaling_dpi: { value: 120, overridden: true } }) === 120);
}

{
    // The HiDPI marker is built onto the scoped key, so it follows the screen too.
    store.clear();
    moveTo(1512, 982);
    const key = screenScopedKey('useCssScaling', 'app_useCssScaling');
    page.localStorage.setItem(key, 'false');
    page.localStorage.setItem(`${key}_explicit_choice`, 'true');
    moveTo(2560, 1440);
    const other = screenScopedKey('useCssScaling', 'app_useCssScaling');
    check('an explicit HiDPI choice stays with its screen',
        page.localStorage.getItem(`${other}_explicit_choice`) === null && page.localStorage.getItem(other) === null);
}

{
    store.clear();
    store.set('app_useCssScaling', 'false');
    store.set('app_useCssScaling_explicit_choice', 'true');
    moveTo(1512, 982);
    const key = screenScopedKey('useCssScaling', 'app_useCssScaling');
    check('a pick stored before keys were scoped moves to the first screen that asks',
        store.get(key) === 'false' && store.get(`${key}_explicit_choice`) === 'true',
        Object.fromEntries(store));
    check('and leaves no unscoped copy behind',
        !store.has('app_useCssScaling') && !store.has('app_useCssScaling_explicit_choice'));
    store.set('app_useCssScaling', 'true');
    screenScopedKey('useCssScaling', 'app_useCssScaling');
    check('an unscoped value does not overwrite a screen\'s own pick', store.get(key) === 'false', store.get(key));
}

{
    moveTo(1512, 982);
    const calls: string[][] = [];
    const watch = watchScreen((now: string, previous: string): void => { calls.push([now, previous]); });
    watch.check();
    check('the screen the watch starts on is not a change', calls.length === 0, calls);
    moveTo(2560, 1440);
    watch.check();
    check('a move to another screen is reported with the one it left',
        calls.length === 1 && calls[0][0] === '2560x1440' && calls[0][1] === '1512x982', calls);
    watch.check();
    check('the same screen is reported once', calls.length === 1, calls);
    moveTo(1512, 982);
    page.screen.dispatchEvent(new Event('change'));
    check('the Screen change event reports a move', calls.length === 2 && calls[1][0] === '1512x982', calls);
    moveTo(2560, 1440);
    page.dispatchEvent(new Event('resize'));
    check('a resize reports a move', calls.length === 3 && calls[2][0] === '2560x1440', calls);
    moveTo(3840, 2160);
    await new Promise((resolve) => { setTimeout(resolve, 1200); });
    check('the poll reports a move no event announced', calls.length === 4 && calls[3][0] === '3840x2160', calls);
    watch.stop();
    moveTo(1512, 982);
    page.dispatchEvent(new Event('resize'));
    check('a stopped watch reports nothing', calls.length === 4, calls);
}

{
    // Zoom is not a move. Chromium keeps the CSS size and moves the ratio.
    store.clear();
    page.navigator.userAgent = CHROMIUM_UA;
    page.devicePixelRatio = 2;
    moveTo(1512, 982);
    const calls: string[] = [];
    const watch = watchScreen((screenId: string): void => { calls.push(screenId); });
    page.devicePixelRatio = 2.2;
    watch.check();
    check('a Chromium zoom is not another screen', calls.length === 0 && screenIdentity() === '1512x982', calls);
    watch.stop();

    // Gecko zooms the CSS size; its device size names the screen.
    page.navigator.userAgent = GECKO_UA;
    page.devicePixelRatio = 2;
    check('Gecko names a screen in device pixels', screenIdentity() === '3024x1964', screenIdentity());
    page.devicePixelRatio = 1;
    moveTo(1000, 700);
    const key = screenScopedKey('scaling_dpi', 'app_scaling_dpi');
    page.localStorage.setItem(key, '144');
    const zoomed = watchScreen((screenId: string): void => { calls.push(screenId); });
    page.devicePixelRatio = 60 / 55;
    moveTo(917, 642);
    zoomed.check();
    check('a Gecko zoom keeps the screen\'s name', screenIdentity() === '1000x700', screenIdentity());
    check('and its pick', page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi')) === '144');
    page.devicePixelRatio = 1.5;
    moveTo(667, 467);
    zoomed.check();
    check('a zoom whose rounding moves the device size finds the same pick',
        screenIdentity() === '1001x701' && page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi')) === '144',
        screenIdentity());
    check('and is not reported as a move', calls.length === 0, calls);
    page.devicePixelRatio = 1;
    moveTo(2560, 1440);
    zoomed.check();
    check('a Gecko move to another screen is reported', calls.length === 1 && calls[0] === '2560x1440', calls);
    check('and finds no pick there', page.localStorage.getItem(screenScopedKey('scaling_dpi', 'app_scaling_dpi')) === null);
    zoomed.stop();
    page.navigator.userAgent = CHROMIUM_UA;
    page.devicePixelRatio = 2;
}

console.log(failed ? `\n[screen-scaling] ${failed} check(s) failed` : '\n[screen-scaling] OK');
process.exit(failed ? 1 : 0);
