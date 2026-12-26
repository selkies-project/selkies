/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Cursor size and hotspot follow the displayed stream, independently of the
 * density requested from the server. Drives the shared Input used by both
 * transports, including the absolute and relative coordinate paths.
 * @module
 */
import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, bare, standIn } from './stand_in.ts';

/** A box in client coordinates. */
interface Box {
    left: number;
    top: number;
    width: number;
    height: number;
}

/** The decoded sink: a `<video>` or a `<canvas>`, with the geometry a check changes. */
interface Sink {
    tagName: string;
    width: number;
    height: number;
    videoWidth: number | undefined;
    videoHeight: number | undefined;
    style: { objectFit: string };
    getBoundingClientRect: () => Box;
}

/** The page a fixture stands for. */
interface FixtureOptions {
    dpr: number;
    manual: boolean;
    canvas?: boolean;
    width?: number;
    height?: number;
    boxWidth?: number;
    boxHeight?: number;
    left?: number;
}

/** The PNG of a cursor whose decode is pending, and what finishes it. */
type Decode = { png: string; finish: () => void };

let failed = 0;
/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [cursor-scaling] ${label}  ${String(detail)}`);
}
const near = (a: number, b: number): boolean => Math.abs(a - b) < 1e-6;

/** An input overlay and a decoded sink, with mutable geometry. */
function fixture({ dpr, manual, canvas = false, width = 3840, height = 2160,
                   boxWidth = 1600, boxHeight = 900, left = 160 }: FixtureOptions): { input: Input; sink: Sink; rect: Box } {
    const rect: Box = { left, top: 0, width: boxWidth, height: boxHeight };
    const sink: Sink = { tagName: canvas ? 'CANVAS' : 'VIDEO', width, height,
        videoWidth: canvas ? undefined : width, videoHeight: canvas ? undefined : height,
        style: { objectFit: 'contain' }, getBoundingClientRect: () => rect };
    const element = { style: { setProperty(this: Record<string, string>, k: string, v: string) { this[k] = v; } },
        getBoundingClientRect: () => ({ left: 0, top: 0, width: 1920, height: 900 }),
        offsetWidth: 1920, offsetHeight: 900 };
    Object.assign(globalThis, {
        window: { devicePixelRatio: dpr, manualResolution: manual && !canvas,
            manual_resolution: manual && canvas } satisfies StandIn<Window>,
        document: { getElementById: (id: string) => id === (canvas ? 'videoCanvas' : 'stream') ? sink : null,
            pointerLockElement: null } satisfies StandIn<Document>,
    });
    const input = bare<Input>(Input);
    Object.assign(input, { element, isSharedMode: false, useCssScaling: false,
        _streamDensity: dpr, _cursorImageBitmap: { width: 48, height: 48 },
        _cursorBase64Data: 'fixture', _rawHotspotX: 12, _rawHotspotY: 6,
        cursorDiv: { style: { display: 'block' } }, cursorImg: { clearRect() {}, drawImage() {} },
        cursorHotspot: {}, _latestMouseX: 660, _latestMouseY: 300 } satisfies StandIn<Input>);
    Input._cursorImageSetFn = 'image-set';
    return { input, sink, rect };
}

for (const canvas of [false, true]) {
    for (const dpr of [1, 1.25, 2]) {
        const modes: Array<[mode: string, width: number, height: number, boxWidth: number, boxHeight: number, density: number]> = [
            ['fit', 3840, 2160, 1600, 900, 2.4],
            ['fit small', 3840, 2160, 1280, 720, 3],
            ['exact', 3840, 2160, 3840 / dpr, 2160 / dpr, dpr],
            ['automatic', 1920 * dpr, 900 * dpr, 1920, 900, dpr],
            ['upscale', 1280, 720, 1920, 1080, 2 / 3],
        ];
        for (const [mode, width, height, boxWidth, boxHeight, density] of modes) {
            const { input } = fixture({ dpr, canvas, manual: mode !== 'automatic',
                width, height, boxWidth, boxHeight });
            const label = `${canvas ? 'WebSocket canvas' : 'WebRTC video'} ${mode} DPR ${dpr}`;
            for (const size of [24, 48, 96]) {
                input._cursorImageBitmap = standIn<ImageBitmap>({ width: size, height: size });
                input._drawAndScaleCursor();
                check(`${label}: ${size}px canvas cursor and hotspot`,
                    near(parseFloat(input.cursorDiv.style.width), size / density) &&
                    near(input.cursorHotspot.x, 12 / density) && near(input.cursorHotspot.y, 6 / density),
                    JSON.stringify([input.cursorDiv.style.width, input.cursorHotspot]));
            }
            input._updateBrowserCursor();
            const css = input.element.style.cursor;
            check(`${label}: CSS density and hotspot`, density === 1
                ? css.endsWith('12 6, default') && !css.includes('image-set')
                : css.includes(` ${density}x) ${Math.round(12 / density)} ${Math.round(6 / density)}, default`), css);
            check(`${label}: input density stays independent`, input._inputDpr() === (mode === 'automatic' ? dpr : 1));
            if (mode !== 'automatic') {
                const box = input._streamBox()!;
                input._calculateTouchCoordinates({ clientX: box.left + 120 / density, clientY: box.top + 60 / density });
                check(`${label}: hotspot lands on the remote point`, input.x === 120 && input.y === 60,
                    JSON.stringify([input.x, input.y]));
                check(`${label}: relative motion has one scale`, near(input._pointerScale().x, density));
            }
        }
    }
}

{
    const { input, sink } = fixture({ dpr: 2, manual: true });
    sink.videoWidth = sink.videoHeight = 0;
    check('before video metadata, use the requested density', input._cursorDensity() === 2);
    sink.videoWidth = 3840; sink.videoHeight = 2160;
    check('first decoded dimensions replace the fallback', near(input._cursorDensity(), 2.4));
}
{
    const { input, rect } = fixture({ dpr: 1, manual: true, boxWidth: 1920, boxHeight: 900, left: 0 });
    check('object-fit contains the frame inside the element', near(input._cursorDensity(), 2.4));
    rect.width = 1280; rect.height = 720;
    input._drawAndScaleCursor();
    check('a resize rescales a cached bitmap', parseFloat(input.cursorDiv.style.width) === 16);
    input._cursorBase64Data = null;
    input._updateBrowserCursor();
    check('an empty cursor stays hidden', input.element.style.cursor === 'none');
}
{
    const { input } = fixture({ dpr: 1, manual: true });
    input.inputAttached = true;
    input.use_browser_cursors = true;
    input._cursorBitmapFromBase64 = () => Promise.resolve(standIn<ImageBitmap>({ width: 96, height: 96 }));
    await input.updateServerCursor({ handle: 1, curdata: 'larger', hotx: 12, hoty: 6 });
    await input.setUseBrowserCursors(false);
    check('switching to canvas uses the latest application cursor size',
        parseFloat(input.cursorDiv.style.width) === 40, input.cursorDiv.style.width);
}
{
    const { input, sink } = fixture({ dpr: 2, manual: false });
    let reads = 0;
    sink.getBoundingClientRect = () => { reads++; return { left: 0, top: 0, width: 1600, height: 900 }; };
    for (let i = 0; i < 100; i++) input._inputDpr();
    check('input density does not measure cursor layout on pointer motion', reads === 0, reads);
}
/** A cursor update as the server sends it. */
const shape = (name: string): Parameters<Input['updateServerCursor']>[0] => ({ curdata: name, handle: name === '' ? 0 : 1, hotx: 0, hoty: 0 });

// Each shape's PNG decodes on its own time: one that a later update replaced or hid draws nothing.
for (const mode of ['canvas', 'trackpad', 'canvas again', 'trackpad again', 'attached again']) {
    const { input } = fixture({ dpr: 1, manual: false });
    const decodes: Decode[] = [];
    const drawn: string[] = [];
    const cursorDiv = { style: { display: 'none' } };
    Object.assign(input, {
        cursorDiv, inputAttached: true, use_browser_cursors: mode === 'canvas again', _trackpadMode: mode === 'trackpad',
        _cursorImageBitmap: null, _cursorBase64Data: null, _updateBrowserCursor: () => {}, send: () => {}, _placeEchoCursor: () => {},
        _resetPointerState: () => {},
        _drawAndScaleCursor: () => { if (input._cursorImageBitmap) { drawn.push(String(Reflect.get(input._cursorImageBitmap, 'png'))); cursorDiv.style.display = 'block'; } },
        _cursorBitmapFromBase64: (png: string) => new Promise((resolve) => { decodes.push({ png, finish: () => { resolve({ png, width: 16, height: 16 }); } }); }),
    });
    const settle = (): Promise<void> => new Promise((resolve) => { setImmediate(resolve); });
    // The cursor's part of attaching, which comes before the listeners.
    const attach = (): void => {
        input.inputAttached = false;
        Object.assign(input, { _windowMath: () => {}, _holdTouchAction: () => {}, listeners_context: { push: () => { throw new Error('attached'); } } });
        try { input.attach_context(); } catch { /* no page to listen on */ }
        input.inputAttached = true;
    };
    const finish = async (png: string): Promise<void> => { decodes.filter((d) => d.png === png).forEach((d) => { d.finish(); }); await settle(); };
    // The switch to a mode that draws the cursor decodes the shape the page already has, and so does taking the input again.
    const show = async (png: string): Promise<void> => {
        if (mode === 'canvas again') input.use_browser_cursors = true;
        if (mode === 'trackpad again') input._trackpadMode = false;
        if (mode.endsWith('again')) {
            Object.assign(input, { _cursorBase64Data: png, _cursorImageBitmap: null });
            if (mode === 'canvas again') void input.setUseBrowserCursors(false);
            else if (mode === 'attached again') attach();
            else input.setTrackpadMode(true);
        } else {
            void input.updateServerCursor(shape(png));
        }
        await settle();
    };
    await show('A');
    void input.updateServerCursor(shape(''));
    await finish('A');
    check(`${mode}: a shape hidden while it decodes stays hidden`, cursorDiv.style.display === 'none' && drawn.length === 0, drawn);
    await show('B');
    void input.updateServerCursor(shape('C'));
    await finish('C');
    await finish('B');
    check(`${mode}: of two shapes the newer stays, whichever decodes last`, drawn.at(-1) === 'C' && Reflect.get(input._cursorImageBitmap ?? {}, 'png') === 'C', drawn);
}

process.exitCode = failed ? 1 : 0;
