/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a view-only page says as its socket opens: the display its link names,
 * which the server cannot know otherwise, and nothing where that is the
 * primary. The WebSockets core's own open handler runs over stand-ins, and so
 * do its rule for which page plays the session's audio and its switch from one
 * display to another in place, which only a host's own monitors have, down to
 * the encoder it holds there in place of its user's pick, and where its tab
 * goes once the host has that display no more.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { join } from 'node:path';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

import { displayNumber, freeDisplayId, isDisplayId } from '../../web/selkies-web-core/lib/util.ts';
import * as held from '../../web/selkies-web-core/lib/held-settings.ts';
import { CORE, WEB, declaration, literal, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [display-link] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

const source = readSource(CORE);

for (const number of [2, 9, 10, 19, 20]) {
    const id = `display${number}`;
    check(`${id} is recognized and its number read`, isDisplayId(id) && displayNumber(id) === number);
}
for (const id of ['display0', 'display1', 'display01', 'display10x']) {
    check(`${id} is not a display`, !isDisplayId(id) && displayNumber(id) === null);
}
check('the tenth monitor is the next free display',
    freeDisplayId(['primary', ...Array.from({ length: 8 }, (_, i) => `display${i + 2}`)], 10) === 'display10');

/** What the function the core declares as `code` returns, over `scope` in place of the module's own variables. */
function run(code: string, scope: Record<string, unknown>): unknown {
    const build: unknown = vm.runInThisContext(`(function (${Object.keys(scope).join(', ')}) { ${code} })`, { filename: CORE });
    if (typeof build !== 'function') throw new Error(`${code} does not build`);
    return Reflect.apply(build, undefined, Object.values(scope));
}

for (const [name, text, variable] of [
    ['WebSockets', source, 'hash'],
    ['WebRTC', readSource(join(WEB, 'selkies-wr-core.ts')), 'hash'],
    ['dashboard', readFileSync(join(WEB, '..', 'selkies-dashboard', 'src', 'utils.ts'), 'utf8'), 'urlHash'],
] as const) {
    for (const number of [2, 9, 10, 19, 20]) {
        const match: unknown = run(`return ${literal(text, 'hashDisplay')};`, { [variable]: `#display${number}-shared` });
        check(`${name} reads display${number} from a shared link`, Array.isArray(match) && match[1] === String(number));
    }
}
const rtc = readSource(join(WEB, 'selkies-wr-core.ts'));
const dashboard = readFileSync(join(WEB, '..', 'selkies-dashboard', 'src', 'main.tsx'), 'utf8');
for (const number of [2, 10, 19, 20]) {
    const hash = `#display${number}-shared`;
    check(`WebRTC recognizes ${hash} as shared`, run(`return ${literal(rtc, 'hashSharedDisplay')};`, { hash }) === true);
    check(`dashboard recognizes ${hash} as shared`, run(`return ${literal(dashboard, 'sharedDisplayHash')};`, { currentHash: hash }) === true);
    const suffix: unknown = run(`return ${literal(rtc, 'displaySuffix')};`, { unprefixedKey: `encoder_display${number}` });
    check(`WebRTC scopes settings to display${number}`, Array.isArray(suffix) && suffix[2] === `display${number}`);
}

/** What a shared page of `displayId` sends as its socket opens. */
async function opening(displayId: string): Promise<string[]> {
    const sent: string[] = [];
    const nothing = (): void => {};
    const settled = async (): Promise<void> => {};
    const store = { removeItem: nothing };
    await run(`${declaration(source, 'onSocketOpen')}; return onSocketOpen();`, {
        console: { log: nothing, info: nothing }, window: { postMessage: nothing, location: { origin: '' } },
        sessionStorage: store, location: { reload: nothing }, streamModeSettled: nothing,
        websocket: { send: (text: string): void => { sent.push(text); } },
        isSharedMode: true, displayId, carriedPipelines: null, pipelinesToggledByUser: null, trackpadMode: false,
        socketOpenedAt: 0, webTransportOn: false, reconnectUnopened: 0, initialSettingsSent: false, greeted: false, serverSettingsReceived: false,
        pendingInitialAudioStart: false, isVideoPipelineActive: true, isAudioPipelineActive: true,
        status: '', loadingText: '', wsEverOpened: false, updateStatusDisplay: nothing,
        settleFullColorSupport: settled, settleTenBitSupport: settled, h264FramingReady: Promise.resolve('annexb'),
        entryPageChanged: (): Promise<boolean> => Promise.resolve(false),
        taggedClipboardFetch: { armLegacyWindow: nothing }, flushHeldInput: nothing, noteAudioCoding: nothing, metricsIntervalId: 1,
    });
    return sent;
}

for (const displayId of ['display2', 'display3']) {
    const sent = await opening(displayId);
    const settings = sent.filter((text) => text.startsWith('SETTINGS,'));
    check(`a view-only page of ${displayId} asks for it, and for nothing else`,
        settings.length === 1 && settings[0] === `SETTINGS,{"displayId":"${displayId}"}`, settings);
}
const primary = await opening('primary');
check('a view-only page of the primary asks for nothing', !primary.some((text) => text.startsWith('SETTINGS,')) && primary.includes('cr'), primary);

for (const [who, displayId, isSharedMode, plays] of [
    ['the primary\'s page', 'primary', false, true],
    ['a second display\'s page', 'display2', false, false],
    ['a viewer of the primary', 'primary', true, true],
    ['a viewer of a second display', 'display2', true, true],
] as const) {
    const got = run(`return (${literal(source, 'playsAudio')})();`, { displayId, isSharedMode });
    check(`${who} ${plays ? 'plays' : 'leaves'} the audio`, got === plays, String(got));
}

/** Where a page ends that is asked for `display2` in place on a server of `os`, and what it told it. */
function switched(os: string | undefined): unknown {
    const nothing = (): void => {};
    const told: string[] = [];
    const at = run(`${declaration(source, 'switchDisplayInPlace')}; switchDisplayInPlace('display2'); return displayId;`, {
        console: { log: nothing, warn: nothing }, isSharedMode: false, clientRole: 'controller', displayId: 'primary',
        displayPosition: 'right', sameWindowSecondary: false, isDisplayId: (): boolean => true,
        lastServerSettings: os ? { server_os: { value: os } } : {}, initialSettingsSent: true,
        websocket: { readyState: 1 }, WebSocket: { OPEN: 1 }, rememberSelectedDisplay: nothing,
        urlFragmentKeyword: (): string => '', window: { location: { search: '' } }, reloadDisplayScopedSettings: nothing,
        performServerInitiatedVideoReset: nothing, document: { querySelector: (): null => null }, setTimeout: nothing,
        latestDisplayLayouts: null, isAudioPipelineActive: false, audioPausedForSecondary: false,
        sendFullSettingsUpdateToServer: (reason: string): void => { told.push(reason); },
        applyEffectiveCursorSetting: nothing, followStreamDensity: nothing,
    });
    return [at, told.length];
}
check('a page of a host\'s monitors goes to another in place', String(switched('windows')) === 'display2,1', switched('windows'));
check('any other page stays where it is', String(switched(undefined)) === 'primary,0', switched(undefined));

/** The part of the core from the storage keys on to the settings it holds for its tab. */
const holding = source.slice(source.indexOf('const prefixedStorageKey ='), source.indexOf('// A load that inherits its tab'));
/**
 * What a page that opened on the primary and went on to `display2` makes of the encoder it streams there.
 * @param stored What the browser's storage has.
 * @param first What happens on the primary: a script over the core's own functions.
 * @param then What happens on `display2`, one too.
 */
function encoderAfterSwitch(stored: Record<string, string>, first: string, then: string): { fallback: unknown; storage: Record<string, string> } {
    const store = (items: Map<string, string>): Record<string, unknown> => ({
        getItem: (key: string): string | null => items.get(key) ?? null,
        setItem: (key: string, value: string): void => { items.set(key, value); },
        removeItem: (key: string): void => { items.delete(key); },
    });
    const local = new Map(Object.entries(stored));
    Object.assign(globalThis, { window: { localStorage: store(local), sessionStorage: store(new Map()) } });
    const keep = (name: 'localStorage' | 'sessionStorage', key: string, value: string): void => { window[name].setItem(key, value); };
    const fallback = run(`${holding}; ${first}; displayId = 'display2'; ${declaration(source, 'reloadDisplayScopedSettings')}; reloadDisplayScopedSettings(); ${then}; return encoderIsFallback();`, {
        ...held, displayId: 'primary', storageAppName: 'app', PER_DISPLAY_SETTINGS: ['encoder'], screenScopedKey: (_: string, key: string): string => key,
        keepForReload: keep, storeItem: (key: string, value: string): void => keep('localStorage', key, value), endInTab: (): void => {}, fallbackStamp: (why: string): string => why, autoDeriveDpi: (): number => 96,
        framerate: 0, video_crf: 0, video_fullcolor: false, video_10bit: false, video_streaming_mode: false, jpeg_quality: 0, paint_over_jpeg_quality: 0, use_cpu: false, cpu_encode_threading: false,
        video_paintover_crf: 0, video_paintover_burst_frames: 0, use_paint_over_quality: false, currentEncoderMode: '', scaleLocallyManual: false, useCssScaling: false, rateControlMode: '',
        videoBitrate: 0, use_browser_cursors: false, force_aligned_resolution: false, manual_width: null, manual_height: null, scalingDPI: 96,
    });
    return { fallback, storage: Object.fromEntries(local) };
}
const fell = encoderAfterSwitch({ app_encoder_display2: 'av1enc' }, '', "storeFallbackEncoder('h264enc', 'test')");
check('the encoder a page falls back to on the display it went to is no pick there', fell.fallback === true && fell.storage.app_encoder_display2_pick === 'av1enc', fell);
const primaryFell = encoderAfterSwitch({ app_encoder: 'av1enc', app_encoder_display2: 'h265enc' }, "storeFallbackEncoder('h264enc', 'test')", '');
check('the encoder picked for that display is one, whatever the primary fell back to', primaryFell.fallback === false, primaryFell);
const left = encoderAfterSwitch({ app_encoder_display2: 'jpeg', app_encoder_display2_pick: 'h265enc' }, '', '');
check('and what another tab fell back to there gives way to the pick', left.fallback === false && left.storage.app_encoder_display2 === 'h265enc', left);

/** The block or the arrow function that starts at `head`, to the brace that closes it. */
function block(text: string, head: string): string {
    const from = text.indexOf(head);
    if (from < 0) throw new Error(`no ${head}`);
    let depth = 0;
    for (let i = text.indexOf('{', from); i < text.length; i++) {
        if (text[i] === '{') depth++;
        else if (text[i] === '}' && --depth === 0) return text.slice(from, i + 1);
    }
    throw new Error(`${head} does not end`);
}
const GONE = 'The host no longer has this display.';
/** The display a WebSockets page's tab opens next, after the server ended the page with `reason`. */
function afterKill(reason: string, sameWindowSecondary: boolean): string {
    let next = 'display3';
    const nothing = (): void => {};
    run(`${block(source, "if (event.data.startsWith('KILL ')) {")}`, {
        event: { data: `KILL ${reason}` }, console: { error: nothing }, endForGood: nothing, websocket: null, statusDisplayElement: null,
        sameWindowSecondary, rememberSelectedDisplay: (display: string): void => { next = display; },
    });
    return next;
}
check('a tab whose display the host lost opens the primary next', afterKill(GONE, true) === 'primary', afterKill(GONE, true));
check('one whose address names the display asks for it again', afterKill(GONE, false) === 'display3', afterKill(GONE, false));
const TAKEN = 'a new display3 client connected connection killed';
check('as does one whose display another page took', afterKill(TAKEN, true) === 'display3', afterKill(TAKEN, true));

const wrSource = readSource(join(WEB, 'selkies-wr-core.ts'));
/** The same for a WebRTC page, whose signaling socket ended with `reason`, a verdict or not. */
function afterVerdict(reason: string, verdict: boolean, storedDisplay: string | null): string {
    let next = 'display3';
    const nothing = (): void => {};
    run(`${block(wrSource, 'signaling.onshowalert = ')}; signaling.onshowalert(reason, verdict);`, {
        signaling: {}, reason, verdict, fatalConnectionHalt: false, setMicrophone: nothing, stopWebcamCapture: nothing, midi: { close: nothing }, releaseWakeLock: nothing, alert: nothing, statusDisplayElement: null,
        storageDisplayId: 'display3', storedDisplay, queryDisplay: null, rememberSelectedDisplay: (display: string): void => { next = display; },
    });
    return next;
}
check('over WebRTC a lost display gives way to the primary too', afterVerdict(GONE, true, 'display3') === 'primary', afterVerdict(GONE, true, 'display3'));
check('and one taken over, or named by the address, does not',
    afterVerdict('superseded', false, 'display3') === 'display3' && afterVerdict(GONE, true, null) === 'display3');

/** Whether a page that opened on `display2` starts the sound as it goes to the primary, under `audio_on_start` and what its user turned on. */
function soundOnPrimary(onStart: boolean, toggled: string[]): boolean {
    const nothing = (): void => {};
    let started = false;
    run(`${declaration(source, 'applyStartPolicy')}; ${declaration(source, 'switchDisplayInPlace')}; applyStartPolicy(lastServerSettings); switchDisplayInPlace('primary');`, {
        console: { log: nothing, warn: nothing }, isSharedMode: false, clientRole: 'controller', displayId: 'display2', displayPosition: 'right', sameWindowSecondary: true,
        isDisplayId: (): boolean => true, lastServerSettings: { server_os: { value: 'windows' }, audio_on_start: { value: onStart } }, initialSettingsSent: true,
        websocket: { readyState: 1 }, WebSocket: { OPEN: 1 }, rememberSelectedDisplay: nothing, urlFragmentKeyword: (): string => '',
        window: { location: { search: '', origin: '' }, postMessage: nothing }, reloadDisplayScopedSettings: nothing, performServerInitiatedVideoReset: nothing,
        document: { querySelector: (): null => null }, setTimeout: nothing, latestDisplayLayouts: null, isAudioPipelineActive: false, audioPausedForSecondary: true, audioEnabled: true,
        workersBlocked: (): boolean => false, audioDecoderWorker: null, resumeAudioForPrimaryDisplay: (): void => { started = true; }, isGamepadEnabled: true,
        pipelinesToggledByUser: new Set(toggled), sendFullSettingsUpdateToServer: nothing, applyEffectiveCursorSetting: nothing, followStreamDensity: nothing,
    });
    return started;
}
check('a page that goes to the primary plays the sound', soundOnPrimary(true, []));
check('not where the session starts without it', !soundOnPrimary(false, []));
check('unless its user had turned it on', soundOnPrimary(false, ['audio']));

check('a session of one display takes the second next', freeDisplayId(['primary'], 4) === 'display2', freeDisplayId(['primary'], 4));
check('a number left free is taken before a new one', freeDisplayId(['primary', 'display3'], 4) === 'display2');
check('the third display follows the second', freeDisplayId(['primary', 'display2'], 4) === 'display3');
check('a full session takes none', freeDisplayId(['primary', 'display4', 'display2', 'display3'], 4) === null && freeDisplayId(['primary'], 1) === null);

console.log(`\n[display-link] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
