/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The pointer lands on the stream pixel shown under it when the stream is
 * stretched over its box: a request is floored to the encoder's alignment
 * after the density multiplies it, so at a fractional density (a browser zoom,
 * a display scaling) the stream is smaller than the box's device pixels, and
 * an operator's floor makes it larger. Each
 * core's own sizing function decides how the shared Input maps, over stand-in
 * elements.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { join } from 'node:path';
import vm from 'node:vm';
import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { floorStreamSize, streamFillsBox, autoStreamBox, STREAM_FILL_TOLERANCE } from '../../web/selkies-web-core/lib/stream-density.ts';
import { CORE, WEB, declaration, listener, readSource } from './core_source.ts';
import { type StandIn, bare, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [pointer-mapping] ${label}  ${String(detail)}`);
}

/** The function that `body`, code of `file`, returns, over `scope` in place of the module's own variables. */
function overScope(file: string, body: string, scope: Record<string, unknown>): (...args: number[]) => void {
    const build: unknown = vm.runInThisContext(
        `(function (${Object.keys(scope).join(', ')}) { ${body} })`, { filename: file });
    if (typeof build !== 'function') throw new Error(`${file} does not build`);
    const run: unknown = Reflect.apply(build, undefined, Object.values(scope));
    if (typeof run !== 'function') throw new Error(`${file} gives no function`);
    return (...args: number[]): void => { Reflect.apply(run, undefined, args); };
}

/** The core function `name`, run over `scope` in place of the module's own variables. */
function coreFunction(file: string, name: string, scope: Record<string, unknown>): (...args: number[]) => void {
    return overScope(file, `${declaration(readSource(file), name)}; return ${name};`, scope);
}

/** The WebRTC core. */
const RTC_CORE = join(WEB, 'selkies-wr-core.ts');

/** A page whose stream is drawn over a box at a density. */
interface Page {
    transport: 'WebSocket' | 'WebRTC';
    density: number;
    alignment: number;
    css: [width: number, height: number];
    /** The size the server realized, the request's where absent. */
    realized?: [width: number, height: number];
    /** The operator's floor on the shorter side (`resize_min_short_side`); none where absent. */
    floor?: number;
}

/**
 * Lays the page out through its core and maps positions over it.
 * @returns The stream's size, whether it maps through the box, and the mapping.
 */
function layOut({ transport, density, alignment, css, realized, floor = 0 }: Page):
        { stream: number[]; diverged: unknown; map: (x: number, y: number) => number[]; sink: Record<string, string>; overlay: Record<string, string> } {
    const align = (size: number): number => Math.floor(size / alignment) * alignment;
    const floorRequest = (size: number[]): number[] => floorStreamSize(size[0], size[1], floor, alignment);
    const [width, height] = css;
    const stream = realized ?? floorRequest([align(width * density), align(height * density)]);
    const rect = { left: 5, top: 6, width, height };
    const webSocket = transport === 'WebSocket';
    const sink: {
        tagName: string;
        width: number;
        height: number;
        videoWidth?: number;
        videoHeight?: number;
        offsetWidth: number;
        offsetHeight: number;
        style: Record<string, string>;
        parentElement: null;
        getBoundingClientRect: () => { left: number; top: number; width: number; height: number };
    } = {
        tagName: webSocket ? 'CANVAS' : 'VIDEO',
        // The canvas starts at another size, so that its core sizes it.
        width: webSocket ? 0 : stream[0], height: webSocket ? 0 : stream[1],
        ...(webSocket ? {} : { videoWidth: stream[0], videoHeight: stream[1] }),
        offsetWidth: width, offsetHeight: height,
        style: { objectFit: 'fill' }, parentElement: null,
        getBoundingClientRect: () => ({
            left: rect.left + (parseFloat(sink.style.left) || 0),
            top: rect.top + (parseFloat(sink.style.top) || 0),
            width: parseFloat(sink.style.width) || rect.width,
            height: parseFloat(sink.style.height) || rect.height,
        }),
    };
    const overlay: Record<string, string> = {};
    const page = { devicePixelRatio: density, streamResolutionDiverged: undefined } satisfies StandIn<Window>;
    Object.assign(globalThis, {
        window: page,
        document: { getElementById: (id: string) => id === 'overlayInput' ? { style: overlay }
            : id === (webSocket ? 'videoCanvas' : 'stream') ? sink : null,
            pointerLockElement: null } satisfies StandIn<Document>,
    });
    const log = console.log;
    console.log = (): void => {};
    if (webSocket) {
        const nothing = (): void => {};
        const placeAutoCanvas = coreFunction(CORE, 'placeAutoCanvas', { canvas: sink, streamFillsBox, STREAM_FILL_TOLERANCE });
        coreFunction(CORE, 'resetCanvasStyle', {
            canvas: sink, lastDrawnJpegStripeFrameId: {}, canvasGeomDirty: false, streamDensity: () => density,
            alignResolution: align, floorRequest, syncWireGeom: nothing, autoStreamBox, placeAutoCanvas,
            isSharedMode: false, updateCanvasImageRendering: nothing, syncSinkToCanvasStyle: nothing,
        })(width, height);
    } else {
        // The page is laid out before a frame says its size, and only the element's own event tells it after.
        const nothing = (): void => {};
        const frame = { width: sink.videoWidth, height: sink.videoHeight };
        Object.assign(sink, { videoWidth: 0, videoHeight: 0 });
        const updateStreamDivergence = coreFunction(RTC_CORE, 'updateStreamDivergence', {
            videoElement: sink, streamDensity: () => density, streamFillsBox, STREAM_FILL_TOLERANCE,
        });
        updateStreamDivergence();
        Object.assign(sink, { videoWidth: frame.width, videoHeight: frame.height });
        overScope(RTC_CORE, `return ${listener(readSource(RTC_CORE), 'videoElement', 'resize')};`, {
            isSharedMode: false, input: null, persistentSettingsSent: false,
            updateStreamDivergence, updateVideoImageRendering: nothing,
        })();
    }
    console.log = log;
    const input = bare<Input>(Input);
    Object.assign(input, {
        element: { getBoundingClientRect: () => rect, offsetWidth: width, offsetHeight: height },
        isSharedMode: false, useCssScaling: false, _streamDensity: density, cursorDiv: { style: { display: 'none' } },
    });
    return {
        stream: [sink.width, sink.height], diverged: page.streamResolutionDiverged, sink: sink.style, overlay,
        map: (x, y) => {
            input._calculateTouchCoordinates({ clientX: rect.left + x, clientY: rect.top + y });
            return [input.x, input.y];
        },
    };
}

for (const transport of ['WebSocket', 'WebRTC'] as const) {
    for (const density of [1, 1.100000023841858, 1.25, 1.5, 2]) {
        for (const alignment of [2, 16]) {
            const css: [number, number] = [2976, 1952];
            const { stream, sink, map } = layOut({ transport, density, alignment, css });
            const boxLeft = parseFloat(sink.left) || 0;
            const boxTop = parseFloat(sink.top) || 0;
            const boxWidth = parseFloat(sink.width) || css[0];
            const boxHeight = parseFloat(sink.height) || css[1];
            const off = [[0, 0], [0.25, 0.75], [0.5, 0.5], [1, 1]].map(([u, v]) => {
                const [x, y] = map(boxLeft + boxWidth * u, boxTop + boxHeight * v);
                return Math.max(Math.abs(x - stream[0] * u), Math.abs(y - stream[1] * v));
            });
            check(`${transport} density ${density.toFixed(2)}, ${alignment}-pixel alignment: the pixel under the pointer`,
                Math.max(...off) <= 0.5, `${stream.join('x')}, off by ${Math.max(...off)}`);
        }
    }
    const exact = layOut({ transport, density: 2, alignment: 16, css: [1920, 1080] });
    check(`${transport}: a stream that fills its box is not measured on pointer motion`, exact.diverged === false, exact.diverged);
}

{
    const { map } = layOut({ transport: 'WebRTC', density: 1, alignment: 2, css: [1920, 1080], realized: [1280, 720] });
    const at = map(960, 540);
    check('WebRTC: a resolution the server chose instead maps through the box', at.join() === '640,360', at);
}

for (const transport of ['WebSocket', 'WebRTC'] as const) {
    for (const density of [1, 2]) {
        const css: [number, number] = [740, 300];
        const { stream, diverged, map } = layOut({ transport, density, alignment: 2, css, floor: 720 });
        const off = [[0, 0], [0.25, 0.75], [0.5, 0.5], [1, 1]].map(([u, v]) => {
            const [x, y] = map(css[0] * u, css[1] * v);
            return Math.max(Math.abs(x - stream[0] * u), Math.abs(y - stream[1] * v));
        });
        check(`${transport} density ${density}: a stream raised to a 720 floor maps through its box to the pixel under the pointer`,
            stream.join('x') === '1776x720' && diverged === true && Math.max(...off) <= 0.5,
            `${stream.join('x')}, diverged ${String(diverged)}, off by ${Math.max(...off)}`);
    }
}

{
    // A window of an odd size: the stream is a pixel short, and the input overlay still reaches
    // every edge, so a mouse thrown there is heard and clamped to the stream.
    const { sink, overlay, diverged, map } = layOut({ transport: 'WebSocket', density: 1, alignment: 2, css: [1281, 721] });
    const box = (style: Record<string, string>): string => [style.left, style.top, style.width, style.height].join();
    check('WebSocket: a stream a pixel short is drawn 1:1 from the corner under an overlay over the whole window',
        box(sink) === '0px,0px,1280px,720px' && box(overlay) === '0px,0px,1281px,721px' && diverged === true,
        `canvas ${box(sink)}, overlay ${box(overlay)}, diverged ${String(diverged)}`);
    check('WebSocket: the window\'s corners are the stream\'s',
        map(0, 0).join() === '0,0' && map(1280, 720).join() === '1280,720' && map(1281, 721).join() === '1280,720',
        `${map(0, 0).join()} ${map(1280, 720).join()} ${map(1281, 721).join()}`);
}

for (const transport of ['WebSocket', 'WebRTC'] as const) {
    // A 1280x720 window at a ratio of 2 whose stream has a pixel for each CSS pixel.
    const { map } = layOut({ transport, density: 1, alignment: 2, css: [640, 360] });
    Object.assign(window, { devicePixelRatio: 2 });
    const at = [[0, 0], [200, 100], [201, 101], [1279, 719]].map(([x, y]) => map(x / 2, y / 2).join()).join(' ');
    check(`${transport}: both device pixels of an enlarged stream pixel are that pixel`, at === '0,0 100,50 100,50 639,359', at);
    // The same window at a ratio of 1 with the page pinched to twice its size.
    Object.assign(window, { devicePixelRatio: 1, visualViewport: { scale: 2 } });
    const pinched = [[0, 0], [200, 100], [201, 101], [1279, 719]].map(([x, y]) => map(x / 2, y / 2).join()).join(' ');
    check(`${transport}: both device pixels of a stream pixel on a pinched page are that pixel`, pinched === '0,0 100,50 100,50 639,359', pinched);
}

{
    const input = bare<Input>(Input);
    input._mousePointer = standIn<PointerEvent>({ clientX: 100.6, clientY: 50.6 });
    const press = standIn<MouseEvent>({ type: 'mousedown', clientX: 100, clientY: 50 });
    const at = [1, 1.25, 2, 0.8].map((ratio) => {
        Object.assign(window, { devicePixelRatio: ratio });
        return input._mousePosition(press).clientX;
    }).join();
    check('a press is where the pointer event has it, and at a ratio of 1 at its own whole pixel', at === '100,100.6,100.6,100.6', at);
}

{
    // Fractional-DPR alignment gap: 2504x1404 at 1.5x DPR is pixelated when 1:1 (1669.33x936),
    // and smoothed ('auto') when stretched to a non-1:1 box (1670.9x937).
    const page = { devicePixelRatio: 1.5, manual_resolution: false } satisfies StandIn<Window>;
    Object.assign(globalThis, { window: page });
    const styleProps: Record<string, string> = { imageRendering: '' };
    const sink = {
        width: 2504, height: 1404,
        style: Object.assign(styleProps, {
            setProperty: (k: string, v: string): void => { styleProps[k] = v; },
        }),
        getBoundingClientRect: () => ({ width: 2504 / 1.5, height: 1404 / 1.5 }),
    };
    const render = coreFunction(CORE, 'updateCanvasImageRendering', {
        canvas: sink, canvasGeomDirty: false, antiAliasingEnabled: true,
        isSharedMode: false, streamDensity: () => 1.5, streamFillsBox,
    });
    const log = console.log;
    console.log = (): void => {};
    render();
    const oneToOne = styleProps.imageRendering;
    sink.getBoundingClientRect = () => ({ width: 1670.9, height: 937 });
    render();
    const stretched = styleProps.imageRendering;
    console.log = log;
    check('WebSocket: updateCanvasImageRendering chooses pixelated at 1:1 fractional DPR and auto when stretched',
        oneToOne === 'pixelated' && stretched === 'auto',
        `1:1=${oneToOne}, stretched=${stretched}`);
}

console.log(`\n[pointer-mapping] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
