/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The density a display page streams at and the scale it publishes for its
 * neighbors. Both are pure functions of the page's own screen, its settings,
 * and the box it draws, so they are checked here rather than through two
 * browsers on two densities.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { StandIn } from './stand_in.ts';

// streamDensity reads the display's own density off the window.
const page = { devicePixelRatio: 2 } satisfies StandIn<Window>;
Object.assign(globalThis, { window: page });

const { streamDensity, publishedScale, autoScalingDpi, resolutionScalingDpi,
        DPI_STOPS, capStreamSize, floorStreamSize, autoStreamBox, STREAM_SIDE_CAP } = await import(
    '../../web/selkies-web-core/lib/stream-density.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [stream-density] ${label}  ${String(detail)}`);
}

{
    const own = streamDensity({ useCssScaling: false });
    check('a page streams at its own density', own === 2, own);
}

{
    // The automatic pick is the display's own scaling as a DPI, so the stream
    // comes out at the CSS size and the browser stretches it back.
    const matched = streamDensity({ useCssScaling: true, localScale: 2 });
    check('CSS scaling at the pick the display scales by asks for the CSS size',
        matched === 1, matched);
}

{
    const unscaled = streamDensity({ useCssScaling: true, localScale: 1 });
    check('a 100% pick under CSS scaling asks for native pixels, nothing to stretch',
        unscaled === 2, unscaled);
}

{
    const stretched = streamDensity({ useCssScaling: true, localScale: 4 });
    check('a pick past the display\'s own scaling asks for less than the CSS size',
        stretched === 0.5, stretched);
}

{
    const hidpi = streamDensity({ useCssScaling: false, localScale: 2 });
    check('the pick leaves the density alone with HiDPI on, where the desktop takes it',
        hidpi === 2, hidpi);
}

{
    const broken = streamDensity({ useCssScaling: true, localScale: 0 });
    check('an unusable pick stretches by nothing', broken === 2, broken);
}

{
    // The operator's framebuffer is fixed, so the pick reaches the desktop as
    // its DPI; dividing here too would publish a density the page's own box
    // does not draw at.
    const fixed = streamDensity({ useCssScaling: true, localScale: 1.5, manual: true });
    check('a manual resolution streams at the display\'s density, pick or no pick',
        fixed === 2, fixed);
}

{
    page.devicePixelRatio = 1;
    const low = streamDensity({ useCssScaling: false });
    page.devicePixelRatio = 2;
    check('a page on a plain screen streams at one pixel per CSS pixel', low === 1, low);
}

{
    // On X11 the desktop is drawn for the primary's density: a denser
    // secondary asks for that density and the browser stretches the stream.
    const layouts = { primary: { scale: 1 } };
    const capped = streamDensity({ useCssScaling: false, displayId: 'display2', layouts });
    check('an X11 secondary denser than the primary streams at the primary\'s scale', capped === 1, capped);
    const wayland = streamDensity({ useCssScaling: false, displayId: 'display2', layouts, wayland: true });
    check('a Wayland secondary keeps its own density, its screen taking its own scale', wayland === 2, wayland);
    const shared = streamDensity({ useCssScaling: false, displayId: 'display2', layouts, shared: true });
    check('a shared viewer keeps its own density', shared === 2, shared);
    const manual = streamDensity({ useCssScaling: false, displayId: 'display2', layouts, manual: true });
    check('a manual resolution on a secondary is not resampled to the primary', manual === 2, manual);
    const unknown = streamDensity({ useCssScaling: false, displayId: 'display2', layouts: null });
    check('a secondary streams at its own density until the primary\'s scale arrives', unknown === 2, unknown);
    const primary = streamDensity({ useCssScaling: false, displayId: 'primary', layouts });
    check('the primary never follows its own published scale', primary === 2, primary);
    const measured = streamDensity({ useCssScaling: false, displayId: 'display2', layouts: { primary: { scale: 1.3333 } } });
    check('a measured primary scale is taken to two decimals', measured === 1.33, measured);
}

{
    // A secondary less dense than the primary keeps its own: the primary's
    // density would ask for a buffer beyond its screen's pixels.
    page.devicePixelRatio = 1;
    const own = streamDensity({ useCssScaling: false, displayId: 'display2', layouts: { primary: { scale: 2 } } });
    page.devicePixelRatio = 2;
    check('an X11 secondary less dense than the primary keeps its own density', own === 1, own);
}

{
    const scale = publishedScale({ stream: [3024, 1612], css: [1512, 806],
                                   realized: [3024, 1612], density: 1 });
    check('a box showing the realized stream publishes its ratio', scale === 2, scale);
}

{
    // The page asked for 1512x806 and the server realized it; the box is still
    // holding the 3024x1612 stream from before the resize.
    const scale = publishedScale({ stream: [3024, 1612], css: [1512, 806],
                                   realized: [1512, 806], density: 1 });
    check('a box still holding the previous stream publishes the density', scale === 1, scale);
}

{
    const scale = publishedScale({ stream: [1280, 720], css: [1512, 806],
                                   realized: null, density: 1 });
    check('so does a page with no layout yet', scale === 1, scale);
}

{
    const scale = publishedScale({ stream: null, css: [1512, 806],
                                   realized: [1512, 806], density: 2 });
    check('and one with nothing decoded yet', scale === 2, scale);
}

{
    const scale = publishedScale({ stream: [1280, 720], css: [1280, 900],
                                   realized: [1280, 720], density: 1 });
    check('a fitted box scales by its tighter dimension', scale === 1, scale);
}

{
    // A manual resolution the user scaled down: the ratio is not the density.
    const scale = publishedScale({ stream: [1280, 720], css: [2560, 1440],
                                   realized: [1280, 720], density: 2 });
    check('a stream scaled below its box publishes that ratio', scale === 0.5, scale);
}

{
    // The default pick is the display's own scaling as a desktop DPI, so both
    // cores derive it from the same place.
    const at = (dpr: number): number => { page.devicePixelRatio = dpr; return autoScalingDpi(); };
    const derived = [1, 1.25, 1.5, 2].map(at);
    check('the default pick is the display scaling as a DPI',
        derived.join() === '96,120,144,192', derived.join());
    check('a density between the stops takes the nearest', at(1.75) === 168, at(1.75));
    check('and one past the last stop is clamped there',
        at(3.5) === DPI_STOPS[DPI_STOPS.length - 1], at(3.5));
    page.devicePixelRatio = 2;
}

{
    // A resolution the operator set is a framebuffer of its own: the pick
    // follows it rather than the screen showing it, off the shorter side, so
    // an ultrawide is not read as a dense screen and a turned one is the same
    // screen. The local density is left out of it entirely.
    page.devicePixelRatio = 1;
    const at = (w: number, h: number): number => resolutionScalingDpi(w, h);
    const standard = [[1920, 1080], [2560, 1440], [3840, 2160]].map(([w, h]) => at(w, h));
    check('a manual resolution picks the DPI its own size asks for',
        standard.join() === '96,120,192', standard.join());
    check('a resolution below the unity rows stays at the first stop',
        at(1280, 720) === DPI_STOPS[0], at(1280, 720));
    check('an ultrawide is read as wide, not dense', at(3840, 1080) === 96, at(3840, 1080));
    check('and a portrait screen as the same screen turned',
        at(1080, 1920) === 96, at(1080, 1920));
    check('past the last stop it is clamped there',
        at(7680, 4320) === DPI_STOPS[DPI_STOPS.length - 1], at(7680, 4320));
    page.devicePixelRatio = 2;
    check('a size not yet known falls back to the display scaling',
        at(0, 0) === autoScalingDpi(), at(0, 0));
    check('and a known one ignores it', at(1920, 1080) === 96, at(1920, 1080));
}

{
    // A window dragged between screens of different density: the page streamed at
    // scale 2 on a dense screen, its density then settles at 1, but the SETTINGS
    // sent mid-move still measure the old buffer. Reconciling on the settled buffer
    // republishes the true scale; without it the server keeps the stale 2.
    let reported = 0;
    const needsRepublish = (measured: number): boolean => reported > 0 && Math.abs(measured - reported) > 1e-6;
    reported = publishedScale({ stream: [3024, 1612], css: [1512, 806], realized: [3024, 1612], density: 2 });
    check('a dense screen publishes scale 2', reported === 2, reported);
    const stale = publishedScale({ stream: [3024, 1612], css: [1512, 806], realized: [3024, 1612], density: 1 });
    reported = stale;
    check('the scale sent mid-move still measures the old buffer', stale === 2, stale);
    const settled = publishedScale({ stream: [1920, 936], css: [1920, 936], realized: [1920, 936], density: 1 });
    check('the settled buffer measures scale 1', settled === 1, settled);
    check('a settled scale that moved from the reported one asks for a republish',
        needsRepublish(settled) === true, settled);
    reported = settled;
    check('once republished, the settled scale is stable', needsRepublish(settled) === false, reported);
}

{
    // The stream cap scales both sides by one factor, so the framebuffer keeps the
    // window's aspect ratio: a 5K window at dpr 2 asks for 5120x2632 physical pixels.
    const wide = capStreamSize(5120, 2632);
    check('a size wider than the cap keeps its aspect ratio',
        wide[0] === 4080 && wide[1] === 2097, wide);
    const tall = capStreamSize(2632, 5120);
    check('a size taller than the cap keeps its aspect ratio',
        tall[0] === 2097 && tall[1] === 4080, tall);
    const both = capStreamSize(8192, 6144);
    check('a size past the cap on both sides scales by the tighter one',
        both[0] === 4080 && both[1] === 3060, both);
    const within = capStreamSize(3840, 2160);
    check('a size within the cap is kept', within[0] === 3840 && within[1] === 2160, within);
    const edge = capStreamSize(STREAM_SIDE_CAP, 1000);
    check('a side exactly at the cap is kept', edge[0] === 4080 && edge[1] === 1000, edge);
    // The resize paths cap the CSS size at the cap over the density.
    const css = capStreamSize(2560, 1316, STREAM_SIDE_CAP / 2);
    check('the CSS size scales to the cap over the density, both sides together',
        css[0] === 2040 && css[1] === 1048, css);
}

{
    const landscape = floorStreamSize(740, 300, 720, 2);
    check('a landscape phone under the floor scales up to it, keeping its aspect ratio',
        landscape[0] === 1776 && landscape[1] === 720, landscape);
    const portrait = floorStreamSize(392, 694, 720, 2);
    check('a portrait phone floors its shorter side, the width',
        portrait[0] === 720 && portrait[1] === 1276, portrait);
    const aligned = floorStreamSize(392, 694, 1080, 16);
    check('each side rounds up to the alignment, so aligning cannot undercut the floor',
        aligned[0] === 1088 && aligned[1] === 1920, aligned);
    const above = floorStreamSize(1920, 1080, 720, 2);
    check('a size whose shorter side reaches the floor is kept', above[0] === 1920 && above[1] === 1080, above);
    const off = floorStreamSize(740, 300, 0, 2);
    check('a floor of 0 changes nothing', off[0] === 740 && off[1] === 300, off);
    const wide = floorStreamSize(4000, 100, 720, 2);
    check('an extreme landscape stops at the cap, its height short of the floor',
        wide[0] === STREAM_SIDE_CAP && wide[1] === 102, wide);
    const tall = floorStreamSize(100, 3000, 720, 16);
    check('an extreme portrait stops at the cap too',
        tall[0] === 144 && tall[1] === STREAM_SIDE_CAP, tall);
    const drawn = publishedScale({ stream: landscape, css: [740, 300], realized: landscape, density: 1 });
    check('a floored stream publishes the scale its box draws it at', drawn === 2.4, drawn);
    const empty = floorStreamSize(0, 0, 720, 2);
    check('an empty size is left alone', empty[0] === 0 && empty[1] === 0, empty);
    let worst = '';
    for (const align of [1, 2, 16]) {
        for (let w = 40; w <= 4080; w += 37) {
            for (let h = 40; h <= 4080; h += 53) {
                const floor = 720;
                const [fw, fh] = floorStreamSize(w, h, floor, align);
                const kept = Math.min(w, h) >= floor;
                const capped = Math.max(fw, fh) === STREAM_SIDE_CAP;
                const ok = kept ? (fw === w && fh === h)
                    : (fw <= STREAM_SIDE_CAP && fh <= STREAM_SIDE_CAP && fw % align === 0 && fh % align === 0 &&
                       (Math.min(fw, fh) >= floor || capped) &&
                       Math.abs(fw / fh - w / h) <= (w / h) * 2 * align / Math.min(fw, fh));
                if (!ok && !worst) worst = `${w}x${h} align ${align} -> ${fw}x${fh}`;
            }
        }
    }
    check('across sizes: the floor reached or the cap met, within the cap, aligned, the aspect ratio kept to a step a side', worst === '', worst);
}

{
    const exact = autoStreamBox({
        streamWidth: 1920, streamHeight: 1080,
        containerWidth: 1920, containerHeight: 1080,
        targetWidth: 1920, targetHeight: 1080, dpr: 1,
    });
    check('autoStreamBox exact fit keeps 1:1 size at (0, 0)',
        exact.exact && exact.width === 1920 && exact.height === 1080 && exact.left === 0 && exact.top === 0,
        JSON.stringify(exact));

    for (const gap of [1, 8, 15]) {
        const short = autoStreamBox({
            streamWidth: 1920 - gap, streamHeight: 1080 - gap,
            containerWidth: 1920, containerHeight: 1080,
            targetWidth: 1920, targetHeight: 1080, dpr: 1,
        });
        const expectedOffset = Math.floor(gap / 2); // an odd pixel goes right and down
        check(`autoStreamBox ${gap}px short draws 1:1 and centers`,
            short.exact && short.width === 1920 - gap && short.height === 1080 - gap
            && short.left === expectedOffset && short.top === expectedOffset,
            JSON.stringify(short));
    }

    const outside = autoStreamBox({
        streamWidth: 1920 - 17, streamHeight: 1080,
        containerWidth: 1920, containerHeight: 1080,
        targetWidth: 1920, targetHeight: 1080, dpr: 1,
    });
    check('autoStreamBox >16px short falls back to target box',
        !outside.exact && outside.width === 1920 && outside.height === 1080 && outside.left === 0 && outside.top === 0,
        JSON.stringify(outside));

    // Fractional DPR: 1672x937 CSS @ 1.5 DPR = 2508x1405.5 device px; realized 2504x1404 (gap 4x1.5 px).
    const fractional = autoStreamBox({
        streamWidth: 2504, streamHeight: 1404,
        containerWidth: 1672, containerHeight: 937,
        targetWidth: 1672, targetHeight: 937, dpr: 1.5,
    });
    const fracOk = fractional.exact
        && Math.abs(fractional.width * 1.5 - 2504) < 1e-6
        && Math.abs(fractional.height * 1.5 - 1404) < 1e-6
        && Math.abs(fractional.left * 1.5 - 2) < 1e-6
        && Math.abs(fractional.top) < 1e-6;
    check('autoStreamBox fractional DPR snaps 1:1 size and centering to whole device pixels',
        fracOk, JSON.stringify(fractional));

    // Fractional DPR rounding tolerance (-0.5 device px): 1406 vs 1405.5 device px.
    const fracHalfOver = autoStreamBox({
        streamWidth: 2508, streamHeight: 1406,
        containerWidth: 1672, containerHeight: 937,
        targetWidth: 1672, targetHeight: 937, dpr: 1.5,
    });
    check('autoStreamBox allows -0.5 device px fractional-DPR rounding without clamping to fallback',
        fracHalfOver.exact && fracHalfOver.top === 0, JSON.stringify(fracHalfOver));

    // Larger than container (e.g. floored stream or pre-resize shrink) falls back to target box.
    const larger = autoStreamBox({
        streamWidth: 1280, streamHeight: 720,
        containerWidth: 1000, containerHeight: 600,
        targetWidth: 1000, targetHeight: 600, dpr: 1,
    });
    check('autoStreamBox stream larger than container falls back to target box',
        !larger.exact && larger.width === 1000 && larger.height === 600 && larger.left === 0 && larger.top === 0,
        JSON.stringify(larger));

    const disallowed = autoStreamBox({
        streamWidth: 1908, streamHeight: 1072,
        containerWidth: 1920, containerHeight: 1080,
        targetWidth: 1920, targetHeight: 1080, dpr: 1, allowExact: false,
    });
    check('autoStreamBox allowExact=false falls back to target box',
        !disallowed.exact && disallowed.width === 1920 && disallowed.height === 1080,
        JSON.stringify(disallowed));

    // Capped auto-resolution target smaller than container centers the fallback box.
    const cappedFallback = autoStreamBox({
        streamWidth: 4080, streamHeight: 2096,
        containerWidth: 2560, containerHeight: 1316,
        targetWidth: 2040, targetHeight: 1048, dpr: 2,
    });
    check('autoStreamBox capped fallback centers within larger container',
        !cappedFallback.exact && cappedFallback.width === 2040 && cappedFallback.height === 1048
        && cappedFallback.left === 260 && cappedFallback.top === 134,
        JSON.stringify(cappedFallback));
}

console.log(`\n[stream-density] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
