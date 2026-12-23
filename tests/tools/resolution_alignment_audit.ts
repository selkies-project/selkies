/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Resolution alignment across the WebRTC and WebSockets cores:
 * - auto-mode paths multiply CSS dimensions by `streamDensity` before calling
 *   `alignResolution`, so fractional CSS boxes (e.g. 2504/1.5 at 1.5x DPR) and
 *   16-pixel alignment at >1x DPR do not lose stream pixels by pre-flooring CSS;
 * - manual exact-pixel mode (`!scaleToFit`) sizes the CSS box from the aligned
 *   framebuffer size (`logicalWidth` / `internalBufferWidth`), matching the
 *   requested stream instead of stretching an aligned stream into an unaligned
 *   box;
 * - toggling `force_aligned_resolution` updates `SETTINGS` on the server ahead
 *   of the re-sent `r,WxH` request and restyles the local element.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { join } from 'node:path';
import vm from 'node:vm';
import { STREAM_SIDE_CAP, capCssForStream, capStreamSize, floorStreamSize } from '../../web/selkies-web-core/lib/stream-density.ts';
import { CORE, WEB, declaration, readSource } from './core_source.ts';
import type { StandIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [resolution-alignment] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

/** Runs `name` extracted from `source` against `scope`. */
function bindFunction(
    file: string,
    source: string,
    name: string,
    scope: Record<string, unknown>,
): (...args: unknown[]) => unknown {
    const build: unknown = vm.runInThisContext(
        `(function (${Object.keys(scope).join(', ')}) { return ${declaration(source, name)}; })`,
        { filename: file },
    );
    if (typeof build !== 'function') throw new Error(`${name} builder is not a function`);
    const fn: unknown = Reflect.apply(build, undefined, Object.values(scope));
    if (typeof fn !== 'function') throw new Error(`${name} is not a function`);
    return (...args: unknown[]): unknown => Reflect.apply(fn, undefined, args);
}

const WR_FILE = join(WEB, 'selkies-wr-core.ts');
const wrSource = readSource(WR_FILE);
const wsSource = readSource(CORE);
const noop = (): void => {};

// 1. Source invariant: neither core calls `alignResolution(...)` directly on
// `windowResolution`, `currentWindowRes`, `rect.width`/`rect.height`, or
// `window.innerWidth`/`window.innerHeight` without multiplying by density.
{
    const prematureCssAlign = /alignResolution\(\s*(?:(?:windowResolution|currentWindowRes)\[\d+\]|rect\.(?:width|height)|window\.inner(?:Width|Height))\s*\)/;
    check('WebRTC core never pre-aligns raw CSS window dimensions', !prematureCssAlign.test(wrSource));
    check('WebSockets core never pre-aligns raw CSS window dimensions', !prematureCssAlign.test(wsSource));
}

// 2. Auto-mode request parity at fractional DPR (2504x1404 device px @ 1.5x DPR,
// and 2576x1440 device px @ 2x DPR under 16-pixel alignment).
{
    const cases: Array<[string, number, number, number, number, number, number]> = [
        ['1.5x DPR, 2-px alignment (2504x1404 device px)', 1.5, 2, 2504 / 1.5, 1404 / 1.5, 2504, 1404],
        ['2x DPR, 16-px alignment (2576x1440 device px = 1288x720 CSS)', 2, 16, 1288, 720, 2576, 1440],
        ['1.5x DPR, >4080 cap (5100x2880 device px)', 1.5, 16, 3400, 1920, 4080, 2304],
        ['1.75x DPR, 16-px alignment at cap (2332x1312 CSS)', 1.75, 16, 2332, 1312, 4080, 2288],
    ];
    for (const [label, dpr, align, cssW, cssH, wantW, wantH] of cases) {
        const alignFn = (n: number): number => Math.floor(n / align) * align;
        const sentWs: string[] = [];
        const sentWr: string[] = [];
        const page = {
            devicePixelRatio: dpr,
            manual_resolution: false,
            manualResolution: false,
            enable_resize: true,
        } satisfies StandIn<Window>;
        Object.assign(globalThis, {
            window: page,
            WebSocket: { OPEN: 1 },
            document: { getElementById: () => null } satisfies StandIn<Document>,
        });

        const wsSendRes = bindFunction(CORE, wsSource, 'sendResolutionToServer', {
            isSharedMode: false,
            alignResolution: alignFn,
            streamDensity: () => dpr,
            appliedStreamDensity: dpr,
            reportedStreamDensity: dpr,
            sendFullSettingsUpdateToServer: noop,
            STREAM_SIDE_CAP,
            capStreamSize,
            floorRequest: (s: number[]) => floorStreamSize(s[0], s[1], 0, align),
            lastRequestedStreamRes: null,
            displayId: 'primary',
            useCssScaling: false,
            websocket: { readyState: 1, send: (m: string) => sentWs.push(m) },
            requestedStreamWidth: 0,
            requestedStreamHeight: 0,
            expectStreamSize: noop,
            console: { log: noop, warn: noop },
        });

        const wrStreamRes = bindFunction(WR_FILE, wrSource, 'streamResolution', {
            streamDensity: () => dpr,
            capStreamSize,
            alignResolution: alignFn,
            floorStreamSize,
            resizeMinShortSide: 0,
            force_aligned_resolution: align === 16,
        });
        const wrSendRes = bindFunction(WR_FILE, wrSource, 'sendResolutionToServer', {
            isSharedMode: false,
            streamResolution: wrStreamRes,
            appliedStreamDensity: dpr,
            reportedStreamDensity: dpr,
            sendClientPersistedSettings: noop,
            useCssScaling: false,
            webrtc: { sendDataChannelMessage: (m: string) => sentWr.push(m) },
            console: { log: noop },
        });

        wsSendRes(cssW, cssH);
        wrSendRes(cssW, cssH);
        check(`WebSockets auto request (uncapped input) at ${label}`, sentWs[0] === `r,${wantW}x${wantH},primary`, sentWs);
        check(`WebRTC auto request (uncapped input) at ${label}`, sentWr[0] === `r,${wantW}x${wantH}`, sentWr);

        const [cappedW, cappedH] = capCssForStream(cssW, cssH, dpr);
        sentWs.length = 0;
        sentWr.length = 0;
        wsSendRes(cappedW, cappedH);
        wrSendRes(cappedW, cappedH);
        check(`WebSockets auto request (capCssForStream) at ${label}`, sentWs[0] === `r,${wantW}x${wantH},primary`, sentWs);
        check(`WebRTC auto request (capCssForStream) at ${label}`, sentWr[0] === `r,${wantW}x${wantH}`, sentWr);
    }
}

// 3. Manual exact-pixel style (`scaleToFit = false`) with 16-pixel alignment:
// 1366x768 aligns to 1360x768, and the CSS box at 1.5x DPR must be 1360/1.5 x 768/1.5
// (exact 1360x768 device pixels), not 1366/1.5.
{
    const dpr = 1.5;
    const align16 = (n: number): number => Math.floor(n / 16) * 16;
    const container = { clientWidth: 1600, clientHeight: 900 };
    const videoStyle: Record<string, string> = {};
    const videoEl = {
        width: 0,
        height: 0,
        parentElement: container,
        style: videoStyle,
    };
    Object.assign(globalThis, {
        window: { devicePixelRatio: dpr, manualResolution: true, manual_resolution: true } satisfies StandIn<Window>,
        document: { getElementById: () => null } satisfies StandIn<Document>,
    });

    const applyManualStyle = bindFunction(WR_FILE, wrSource, 'applyManualStyle', {
        streamDensity: () => dpr,
        alignResolution: align16,
        videoElement: videoEl,
        updateVideoImageRendering: noop,
        console: { log: noop },
    });
    applyManualStyle(1366, 768, false);
    const wrDeviceW = Number.parseFloat(videoStyle.width) * dpr;
    const wrDeviceH = Number.parseFloat(videoStyle.height) * dpr;
    check('WebRTC applyManualStyle (!scaleToFit) sizes CSS box to aligned 1360x768 device pixels',
        videoEl.width === 1360 && videoEl.height === 768
        && Math.abs(wrDeviceW - 1360) < 1e-6 && Math.abs(wrDeviceH - 768) < 1e-6,
        { buf: [videoEl.width, videoEl.height], style: videoStyle, device: [wrDeviceW, wrDeviceH] });

    const canvasStyle: Record<string, string> = {};
    const canvasEl = {
        width: 0,
        height: 0,
        parentElement: container,
        style: canvasStyle,
    };
    const applyManualCanvasStyle = bindFunction(CORE, wsSource, 'applyManualCanvasStyle', {
        canvas: canvasEl,
        isSharedMode: false,
        streamDensity: () => dpr,
        alignResolution: align16,
        canvasGeomDirty: false,
        lastDrawnJpegStripeFrameId: {},
        syncWireGeom: noop,
        updateCanvasImageRendering: noop,
        syncSinkToCanvasStyle: noop,
        console: { log: noop, warn: noop },
    });
    applyManualCanvasStyle(1366, 768, false);
    const wsDeviceW = Number.parseFloat(canvasStyle.width) * dpr;
    const wsDeviceH = Number.parseFloat(canvasStyle.height) * dpr;
    check('WebSockets applyManualCanvasStyle (!scaleToFit) sizes CSS box to aligned 1360x768 device pixels',
        canvasEl.width === 1360 && canvasEl.height === 768
        && Math.abs(wsDeviceW - 1360) < 1e-6 && Math.abs(wsDeviceH - 768) < 1e-6,
        { buf: [canvasEl.width, canvasEl.height], style: canvasStyle, device: [wsDeviceW, wsDeviceH] });
}

// 4. Message ordering on `force_aligned_resolution` toggle: `SETTINGS` must
// precede `r,WxH` in both WebRTC and WebSockets so turning alignment off is not
// re-snapped to 16 by the server's previous flag, and local restyling runs.
{
    const wrSent: string[] = [];
    let wrRestyled: [number, number] | null = null;
    let wrForceAligned = true;
    Object.assign(globalThis, {
        window: { devicePixelRatio: 1.5, manualResolution: false, enable_resize: true } satisfies StandIn<Window>,
    });
    const wrHandleSettings = bindFunction(WR_FILE, wrSource, 'handleSettingsMessage', {
        releaseHeldSettings: noop,
        storageKeyFor: () => 'k',
        setIntParam: noop,
        setStringParam: noop,
        setBoolParam: noop,
        inputToggles: { push: noop },
        mediaKeys: { push: noop },
        midi: { push: noop },
        mediaPlayer: { push: noop },
        forgetCcStart: noop,
        requestedStreamFramerate: () => 60,
        FRAMERATE_DISPLAY: 'display',
        WEBCAM_ENCODER_PREFERENCES: [],
        sendRespectiveRCvalue: noop,
        DISPLAY_SETTINGS: ['force_aligned_resolution'],
        videoFramerate: 60,
        videoBitRate: 8000,
        audioBitRate: 128000,
        crf: 25,
        rateControlMode: 'crf',
        force_aligned_resolution: wrForceAligned,
        isSharedMode: false,
        manualWidth: null,
        manualHeight: null,
        scaleLocal: false,
        storageDisplayId: 'primary',
        capCssForStream,
        streamDensity: () => 1.5,
        input: { getWindowResolution: () => [2504 / 1.5, 1404 / 1.5] },
        sendResolutionToServer: (w: number, h: number) => {
            const align = wrForceAligned ? 16 : 2;
            const rw = Math.floor((w * 1.5) / align) * align;
            const rh = Math.floor((h * 1.5) / align) * align;
            wrSent.push(`r,${rw}x${rh}`);
        },
        applyManualStyle: noop,
        resetToWindowResolution: (w: number, h: number) => { wrRestyled = [w, h]; },
        webrtc: {
            sendDataChannelMessage: (m: string) => {
                if (m.startsWith('SETTINGS,')) {
                    if (m.includes('"force_aligned_resolution":false')) wrForceAligned = false;
                    if (m.includes('"force_aligned_resolution":true')) wrForceAligned = true;
                }
                wrSent.push(m);
            },
        },
        console: { log: noop },
    });
    wrHandleSettings({ force_aligned_resolution: false });
    check('WebRTC handleSettingsMessage sends SETTINGS before r,WxH and restyles when toggling force_aligned_resolution off',
        wrSent.length === 2 && wrSent[0].startsWith('SETTINGS,') && wrSent[1] === 'r,2504x1404' && wrRestyled !== null,
        { wrSent, wrRestyled });
    wrSent.length = 0;
    wrRestyled = null;
    wrHandleSettings({ force_aligned_resolution: true });
    check('WebRTC handleSettingsMessage sends SETTINGS before r,WxH and restyles when toggling force_aligned_resolution on',
        wrSent.length === 2 && wrSent[0].startsWith('SETTINGS,') && wrSent[1] === 'r,2496x1392' && wrRestyled !== null,
        { wrSent, wrRestyled });

    const wsSent: string[] = [];
    let wsRestyled: [number, number] | null = null;
    let wsServerForceAligned = true;
    Object.assign(globalThis, {
        window: {
            devicePixelRatio: 1.5,
            manual_resolution: false,
            enable_resize: true,
            webrtcInput: { getWindowResolution: () => [2504 / 1.5, 1404 / 1.5] },
        } satisfies StandIn<Window>,
    });
    const makeWsHandleSettings = (initialSettingsSent: boolean): ((...args: unknown[]) => unknown) =>
        bindFunction(CORE, wsSource, 'handleSettingsMessage', {
            isSharedMode: false,
            prefixedStorageKey: 'k',
            releaseHeldSettings: noop,
            setIntParam: noop,
            setStringParam: noop,
            setBoolParam: noop,
            inputToggles: { push: noop },
            mediaKeys: { push: noop },
            midi: { push: noop },
            mediaPlayer: { push: noop },
            force_aligned_resolution: true,
            manual_width: null,
            manual_height: null,
            scaleLocallyManual: false,
            displayId: 'primary',
            capCssForStream,
            streamDensity: () => 1.5,
            initialSettingsSent,
            sendFullSettingsUpdateToServer: () => {
                if (!initialSettingsSent) return;
                wsServerForceAligned = !wsServerForceAligned;
                wsSent.push('SETTINGS');
            },
            sendResolutionToServer: (w: number, h: number) => {
                const align = wsServerForceAligned ? 16 : 2;
                const rw = Math.floor((w * 1.5) / align) * align;
                const rh = Math.floor((h * 1.5) / align) * align;
                wsSent.push(`r,${rw}x${rh},primary`);
            },
            applyManualCanvasStyle: noop,
            resetCanvasStyle: (w: number, h: number) => { wsRestyled = [w, h]; },
            console: { log: noop, warn: noop },
        });
    const wsHandleSettings = makeWsHandleSettings(true);
    wsHandleSettings({ force_aligned_resolution: false });
    check('WebSockets handleSettingsMessage sends SETTINGS before r,WxH and restyles when toggling force_aligned_resolution off',
        wsSent.length === 2 && wsSent[0] === 'SETTINGS' && wsSent[1] === 'r,2504x1404,primary' && wsRestyled !== null,
        { wsSent, wsRestyled });
    wsSent.length = 0;
    wsRestyled = null;
    wsHandleSettings({ force_aligned_resolution: true });
    check('WebSockets handleSettingsMessage sends SETTINGS before r,WxH and restyles when toggling force_aligned_resolution on',
        wsSent.length === 2 && wsSent[0] === 'SETTINGS' && wsSent[1] === 'r,2496x1392,primary' && wsRestyled !== null,
        { wsSent, wsRestyled });

    wsSent.length = 0;
    wsRestyled = null;
    wsServerForceAligned = true;
    const wsPreInitSettings = makeWsHandleSettings(false);
    wsPreInitSettings({ force_aligned_resolution: false }, true);
    check('WebSockets handleSettingsMessage skips r,WxH before initial SETTINGS while restyling locally',
        wsSent.length === 0 && wsRestyled !== null,
        { wsSent, wsRestyled });
}

// 5. Pinned primary (`enable_resize === false`) keeps uncapped window CSS styling
// in `loadLastSessionSettings` so large pinned streams still fill the window.
{
    let styled: [number, number] | null = null;
    let sentRes = false;
    Object.assign(globalThis, {
        window: {
            devicePixelRatio: 1.5,
            manualResolution: false,
            enable_resize: false,
        } satisfies StandIn<Window>,
    });
    const wrLoadLast = bindFunction(WR_FILE, wrSource, 'loadLastSessionSettings', {
        isSharedMode: false,
        webrtc: null,
        pushScalingDpi: noop,
        input: {
            resumePointerEcho: noop,
            resumePointerLock: noop,
            getWindowResolution: () => [3400, 1920],
        },
        manualWidth: null,
        manualHeight: null,
        scaleLocal: false,
        urlFragmentKeyword: () => '',
        storageDisplayId: 'primary',
        capCssForStream,
        streamDensity: () => 1.5,
        applyManualStyle: noop,
        resetToWindowResolution: (w: number, h: number) => { styled = [w, h]; },
        sendResolutionToServer: () => { sentRes = true; },
        enableAutoResize: noop,
        console: { log: noop },
    });
    wrLoadLast();
    check('WebRTC loadLastSessionSettings keeps uncapped CSS box for pinned primary (enable_resize=false)',
        styled?.[0] === 3400 && styled?.[1] === 1920 && !sentRes,
        { styled, sentRes });

    const wsRestyled: Array<[number, number]> = [];
    const wsRestylePinned = bindFunction(CORE, wsSource, 'restylePinnedPrimaryOnInitialServerSettings', {
        isSharedMode: false,
        displayId: 'primary',
        resetCanvasStyle: (w: number, h: number) => { wsRestyled.push([w, h]); },
        window: {
            enable_resize: false,
            innerWidth: 3400,
            innerHeight: 1920,
            webrtcInput: {
                getWindowResolution: () => [3400, 1920],
            },
        },
    });
    wsRestylePinned(true);
    wsRestylePinned(false);
    check('WebSockets pinned-primary restyle runs on initial server_settings only (skips second payload)',
        wsRestyled.length === 1 && wsRestyled[0][0] === 3400 && wsRestyled[0][1] === 1920,
        { wsRestyled });
}

// 6. Float-ULP stability in capStreamSize: 4166 * (4080 / 4166) is 4079.9999999999995
// in IEEE 754; without the epsilon it floors to 4079 and aligns down to 4064.
{
    const [cappedW, cappedH] = capStreamSize(4166, 2343, STREAM_SIDE_CAP);
    check('capStreamSize keeps exact cap on 4166x2343 without ULP floor drop',
        cappedW === STREAM_SIDE_CAP && cappedH === 2294,
        { cappedW, cappedH });
}

console.log(failed ? `\n[resolution-alignment] ${failed} check(s) failed` : '\n[resolution-alignment] OK');
process.exit(failed ? 1 : 0);
