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
 * display to another in place, which only a host's own monitors have.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, declaration, literal, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [display-link] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

const source = readSource(CORE);

/** What the function the core declares as `code` returns, over `scope` in place of the module's own variables. */
function run(code: string, scope: Record<string, unknown>): unknown {
    const build: unknown = vm.runInThisContext(`(function (${Object.keys(scope).join(', ')}) { ${code} })`, { filename: CORE });
    if (typeof build !== 'function') throw new Error(`${code} does not build`);
    return Reflect.apply(build, undefined, Object.values(scope));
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
        socketOpenedAt: 0, webTransportOn: false, reconnectUnopened: 0, initialSettingsSent: false, serverSettingsReceived: false,
        pendingInitialAudioStart: false, isVideoPipelineActive: true, isAudioPipelineActive: true,
        status: '', loadingText: '', wsEverOpened: false, updateStatusDisplay: nothing,
        settleFullColorSupport: settled, settleTenBitSupport: settled, h264FramingReady: Promise.resolve('annexb'),
        entryPageChanged: (): Promise<boolean> => Promise.resolve(false),
        taggedClipboardFetch: { armLegacyWindow: nothing }, flushHeldInput: nothing, metricsIntervalId: 1,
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

console.log(`\n[display-link] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
