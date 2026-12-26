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
 *   of the re-sent `r,WxH` request and restyles the local element;
 * - an H.264 request over WebRTC holds the macroblocks a browser takes over RTP,
 *   and a switch of the codec asks for the size again, ahead of the `SETTINGS`
 *   that switch to H.264; the other codecs, and WebSockets, know no such bound.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { join } from 'node:path';
import vm from 'node:vm';
import { H264_RTP_MACROBLOCKS, STREAM_SIDE_CAP, capCssForStream, capStreamSize, centeredOffset, floorStreamSize } from '../../web/selkies-web-core/lib/stream-density.ts';
import { codecOfEncoder } from '../../web/selkies-web-core/lib/wire-codecs.ts';
import { CORE, WEB, declaration, literal, readSource } from './core_source.ts';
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
            STREAM_SIDE_CAP,
            streamMacroblocks: () => Infinity,
            alignResolution: alignFn,
            floorStreamSize,
            resizeMinShortSide: 0,
            force_aligned_resolution: align === 16,
        });
        const wrSendRes = bindFunction(WR_FILE, wrSource, 'sendResolutionToServer', {
            isSharedMode: false,
            streamResolution: wrStreamRes,
            appliedStreamDensity: dpr,
            requestedSize: '',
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
        centeredOffset,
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
        centeredOffset,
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

    // A window that leaves an odd number of device pixels around the picture, and one smaller than it.
    for (const [ratio, clientWidth, clientHeight] of [[1, 1401, 801], [1.5, 1001, 601], [2, 700, 400], [1, 901, 601]]) {
        Object.assign(container, { clientWidth, clientHeight });
        Object.assign(window, { devicePixelRatio: ratio });
        applyManualStyle(1366, 768, false);
        applyManualCanvasStyle(1366, 768, false);
        const at = [videoStyle.left, videoStyle.top, canvasStyle.left, canvasStyle.top].map((v) => Number.parseFloat(v) * ratio);
        const centered = [clientWidth * ratio - 1360, clientHeight * ratio - 768].map((v) => v / 2);
        check(`an exact manual box in ${clientWidth}x${clientHeight} at a ratio of ${ratio} is centered from a whole device pixel, over both transports`,
            at.every((v, i) => Math.abs(v - Math.round(v)) < 1e-6 && centered[i % 2] - v >= 0 && centered[i % 2] - v < 1), at);
    }
}

// 4. Message ordering on `force_aligned_resolution` toggle: `SETTINGS` must
// precede `r,WxH` in both WebRTC and WebSockets so turning alignment off is not
// re-snapped to 16 by the server's previous flag, and local restyling runs.
{
    const wrSent: string[] = [];
    const wrSized = (codec: string, picked: boolean): number => wrSent.push(`${picked ? 'the size for' : 'the word of'} ${codec}`);
    const wrOrder = (): string => wrSent.map((m) => m.startsWith('SETTINGS,') ? 'SETTINGS' : m).join(', ');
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
        streamCssSize: (w: number, h: number) => capCssForStream(w, h, 1.5),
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
        encoder: '',
        codecOfEncoder,
        followStreamCodec: wrSized,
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

    // The encoder restarts the capture: on H.264 at a size it may have over WebRTC.
    for (const [encoder, want] of [['h264enc', 'the size for h264, SETTINGS'], ['vp9enc', 'SETTINGS, the size for vp9']]) {
        wrSent.length = 0;
        wrHandleSettings({ encoder });
        check(`WebRTC handleSettingsMessage on a pick of ${encoder}: ${want}`, wrOrder() === want, wrSent);
    }
    wrSent.length = 0;
    const stored = new Map([['app_encoder', 'h264enc']]);
    bindFunction(WR_FILE, wrSource, 'sendClientPersistedSettings', {
        localStorage: { ...Object.fromEntries(stored), getItem: (key: string) => stored.get(key) ?? null },
        storageAppName: 'app', storageDisplayId: 'primary', PER_DISPLAY_SETTINGS: [], isSharedMode: false, canReceiveEncoder: () => true,
        streamDensity: () => 1, reportedStreamDensity: 1, manualWidth: null, manualHeight: null, effectiveScalingDpi: () => 96,
        requestedStreamFramerate: () => null, framerateAsked: null, detectedKeyboardLayout: null, currentColorScheme: () => 'dark',
        useCssScaling: false, reportedDisplayScale: 1, measuredDisplayScale: () => 1, persistentSettingsSent: false,
        codecOfEncoder, followStreamCodec: wrSized, webrtc: { sendDataChannelMessage: (m: string) => wrSent.push(m) },
        console: { log: noop, error: console.error },
    })();
    check('a WebRTC page that opens with H.264 stored: the size for h264, SETTINGS', wrOrder() === 'the size for h264, SETTINGS', wrSent);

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

// 7. H.264 over WebRTC: the request keeps the window's shape within the
// macroblocks Chromium takes over RTP, whatever asks for it, and follows the codec.
{
    const blocks = (w: number, h: number): number => Math.ceil(w / 16) * Math.ceil(h / 16);

    /** The WebRTC core's sizing over a window of `css` pixels; `sent` gathers the sizes it asks for. */
    const sizing = (css: [number, number], page: { dpr?: number; align?: number; floor?: number; encoder?: string;
        manual?: [number, number]; pinned?: boolean; displayId?: string; shared?: boolean }): {
        ask: () => void; follow: (codec: string, picked?: boolean) => void; wait: () => void; sent: string[] } => {
        const { dpr = 1, align = 2, floor = 0, encoder = 'h264enc', manual, pinned = false, displayId = 'primary', shared = false } = page;
        Object.assign(globalThis, {
            window: { devicePixelRatio: dpr, manualResolution: !!manual, enable_resize: !pinned } satisfies StandIn<Window>,
        });
        const sent: string[] = [];
        const timers = new Map<number, () => void>();
        let started = 0;
        const scope: Record<string, unknown> = {
            setTimeout: (run: () => void): number => { timers.set(++started, run); return started; },
            clearTimeout: (id: number): boolean => timers.delete(id),
            encoder, codecOfEncoder, H264_RTP_MACROBLOCKS, STREAM_SIDE_CAP, capStreamSize, capCssForStream, floorStreamSize,
            resizeMinShortSide: floor, force_aligned_resolution: align === 16, streamDensity: () => dpr,
            alignResolution: (n: number): number => Math.floor(n / align) * align,
            isSharedMode: shared, storageDisplayId: displayId, manualWidth: manual?.[0] ?? null, manualHeight: manual?.[1] ?? null,
            input: { getWindowResolution: () => css }, appliedStreamDensity: dpr, reportedStreamDensity: dpr, windowResolution: css,
            sendClientPersistedSettings: noop, useCssScaling: false, resetToWindowResolution: noop, applyAutoVideoStyle: noop,
            updateStreamDivergence: noop, updateVideoImageRendering: noop, console: { log: noop },
            webrtc: { sendDataChannelMessage: (m: string) => sent.push(m) },
        };
        const parts = ['streamResolution', 'sendResolutionToServer', 'handleResizeUI', 'followStreamCodec'];
        const build: unknown = vm.runInThisContext(`(function (${Object.keys(scope).join(', ')}) {
            let streamCodec = '', requestedSize = '', pickedPreset = null, namedCodec = '', h264Wait;
            const H264_WAIT_MS = 1;
            const setIntParam = () => {}, applyManualStyle = () => {}, scaleLocal = true;
            const streamMacroblocks = ${literal(wrSource, 'streamMacroblocks')};
            const streamCssSize = ${literal(wrSource, 'streamCssSize')};
            ${parts.map((name) => declaration(wrSource, name)).join('\n')}
            return (codec, picked) => codec ? (encoder = codec + 'enc', followStreamCodec(codec, picked))
                : manualWidth ? sendResolutionToServer(manualWidth, manualHeight) : handleResizeUI();
        })`, { filename: WR_FILE });
        if (typeof build !== 'function') throw new Error('the sizing builder is not a function');
        const run: unknown = Reflect.apply(build, undefined, Object.values(scope));
        if (typeof run !== 'function') throw new Error('the sizing is not a function');
        return { ask: () => { Reflect.apply(run, undefined, []); }, follow: (codec, picked) => { Reflect.apply(run, undefined, [codec, picked]); },
            wait: () => { for (const [id, over] of [...timers]) { timers.delete(id); over(); } }, sent };
    };

    const cases: Array<[string, [number, number], Parameters<typeof sizing>[1], string]> = [
        ['a 3:2 window at full size', [4500, 3000], {}, 'r,3744x2496'],
        ['a 16:9 window, whose capped size is within the bound', [5120, 2880], {}, 'r,4080x2294'],
        ['a window at the bound', [4080, 2304], {}, 'r,4080x2304'],
        ['a 3:2 window at 16-pixel alignment', [4500, 3000], { align: 16 }, 'r,3744x2496'],
        ['a dense screen', [2250, 1500], { dpr: 2 }, 'r,3744x2496'],
        ['a portrait window', [3000, 4500], {}, 'r,2496x3744'],
        ['a second display', [4500, 3000], { displayId: 'display2', pinned: true }, 'r,3744x2496'],
        ['a preset', [1600, 900], { manual: [4080, 2720] }, 'r,3744x2496'],
        ['the operator\'s floor on a square window', [1000, 1000], { floor: 4000 }, 'r,3072x3072'],
        ['VP9', [4500, 3000], { encoder: 'vp9enc' }, 'r,4080x2720'],
        ['AV1', [4500, 3000], { encoder: 'av1enc' }, 'r,4080x2720'],
        ['H.265', [4500, 3000], { encoder: 'h265enc' }, 'r,4080x2720'],
    ];
    for (const [label, css, page, want] of cases) {
        const { ask, sent } = sizing(css, page);
        ask();
        check(`WebRTC request for ${label}`, sent.length === 1 && sent[0] === want, sent);
    }

    // Every shape and density: within both bounds, even, its shape kept, and no smaller than it has to be.
    const bad: string[] = [];
    for (const dpr of [1, 1.25, 1.5, 1.75, 2, 3]) {
        for (let w = 700; w <= 9000; w += 331) {
            for (let h = 700; h <= 9000; h += 277) {
                const [cw, ch] = capCssForStream(w / dpr, h / dpr, dpr, STREAM_SIDE_CAP, H264_RTP_MACROBLOCKS);
                const [sw, sh] = capStreamSize(Math.floor(cw * dpr + 1e-9), Math.floor(ch * dpr + 1e-9), STREAM_SIDE_CAP, H264_RTP_MACROBLOCKS);
                const fits = Math.max(sw, sh) <= STREAM_SIDE_CAP && blocks(sw, sh) <= H264_RTP_MACROBLOCKS;
                const shape = Math.abs(sw * h - sh * w) <= 2 * Math.max(w, h);
                const full = (sw >= w - 1 && sh >= h - 1) || Math.max(sw, sh) >= STREAM_SIDE_CAP - 1
                    || blocks(sw + 17, sh + 17) > H264_RTP_MACROBLOCKS;
                if (!fits || !shape || !full) bad.push(`${w}x${h}@${dpr} -> ${sw}x${sh}`);
            }
        }
    }
    check('every window is asked for within the bound, in its shape, at its largest', bad.length === 0, bad.slice(0, 5));

    const live = sizing([4500, 3000], { encoder: 'vp9enc' });
    live.ask();
    live.follow('vp9');
    live.follow('h264');
    live.follow('h264');
    live.follow('av1');
    live.follow('h265');
    check('a switch to H.264 asks for the bounded size, one away for the whole, one between others for nothing',
        live.sent.join(' ') === 'r,4080x2720 r,3744x2496 r,4080x2720', live.sent);

    // The server names what it streams a second or more after that changed, so its word of the codec before can follow a pick.
    const late = sizing([4500, 3000], { encoder: 'vp9enc' });
    late.ask();
    late.follow('vp9');
    late.follow('h264', true);
    late.follow('h264', true);
    late.follow('vp9');
    check('a pick of H.264 stands against the word of the codec before', late.sent.join(' ') === 'r,4080x2720 r,3744x2496', late.sent);
    late.follow('h264');
    late.follow('vp9');
    check('once the server named H.264, its word of another codec is followed', late.sent.length === 3 && late.sent[2] === 'r,4080x2720', late.sent);
    late.follow('h264', true);
    late.follow('av1', true);
    check('so is a pick of another before that', late.sent.slice(3).join(' ') === 'r,3744x2496 r,4080x2720', late.sent);
    // A server that does not take the pick names nothing more: its stream is what it was.
    late.follow('h264', true);
    late.follow('vp9');
    late.wait();
    check('a pick of H.264 the server does not name gives way to the codec it named last', late.sent.slice(5).join(' ') === 'r,3744x2496 r,4080x2720', late.sent);
    late.follow('h264', true);
    late.follow('h264');
    late.wait();
    check('one it named waits for nothing more', late.sent.length === 8 && late.sent[7] === 'r,3744x2496', late.sent);

    const quiet = sizing([1920, 1080], {});
    quiet.ask();
    quiet.sent.length = 0;
    quiet.follow('vp9');
    quiet.follow('h264');
    const viewer = sizing([4500, 3000], { shared: true });
    viewer.follow('vp9');
    const pinned = sizing([4500, 3000], { pinned: true });
    pinned.follow('vp9');
    check('a codec switch asks for nothing at a size within the bound, from a viewer, or on a pinned desktop',
        quiet.sent.length + viewer.sent.length + pinned.sent.length === 0, [quiet.sent, viewer.sent, pinned.sent]);

    const preset = sizing([1600, 900], { manual: [4080, 2720], encoder: 'vp9enc' });
    preset.ask();
    preset.follow('h264');
    check('a preset follows the codec too', preset.sent.join(' ') === 'r,4080x2720 r,3744x2496', preset.sent);

    check('the WebSockets core has no bound but the side', !wsSource.includes('H264_RTP_MACROBLOCKS'));
}

console.log(failed ? `\n[resolution-alignment] ${failed} check(s) failed` : '\n[resolution-alignment] OK');
process.exit(failed ? 1 : 0);
