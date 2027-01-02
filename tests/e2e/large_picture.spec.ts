/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A window larger than an H.264 picture may be over WebRTC. Chromium drops the
// headers of one past level 5.2's 36,864 macroblocks as they arrive in RTP, so
// the page has to ask for less there, and for the whole size on every other
// codec and transport. A size the operator fixed is not the page's to change:
// the server's log names it. Past 4K x264 codes a picture in up to eight slices,
// and each engine's decoder has to put them together while everything moves.
import { spawn } from 'node:child_process';

import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { ENGINES } from '../lib/browsers.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin } from '../lib/host.ts';
import { launchClient, settingsChange } from '../lib/page.ts';
import { checkPicture, CLEAN_FRACTION, type Checked } from '../lib/scene.ts';
import { waitWrVideo, waitWsVideo, type VideoSize } from '../lib/stream.ts';

const WINDOW = { width: 4500, height: 3000 };
const WHOLE = '4080x2720';
const BOUNDED = '3744x2496';
const PRESET = '3540x2656';
const FIXED = ['5120', '2880'];

/**
 * Waits until the page shows a picture of `want`.
 * @param show Reads the picture's size, waiting a few seconds for one.
 * @param want The size, `WxH`.
 * @returns The last size seen.
 */
async function settled(show: () => Promise<VideoSize | null>, want: string): Promise<string> {
    let last = 'nothing';
    for (const until = Date.now() + 45_000; Date.now() < until;) {
        const size = await show();
        last = size ? `${size.w}x${size.h}` : 'nothing';
        if (last === want) break;
        await sleep(500);
    }
    return last;
}

test('webrtc', async () => {
    const res = new Checks('large-picture-webrtc');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label: 'webrtc', mode: 'webrtc', env: { SELKIES_ENCODER: 'h264enc,vp8enc' } });
        const client = await launchClient(url, { mode: 'webrtc', viewport: WINDOW });
        const show = (): Promise<VideoSize | null> => waitWrVideo(client.page, 5);
        try {
            const first = await settled(show, BOUNDED);
            res.check('an H.264 picture is shown, at the largest size its bound allows', first === BOUNDED, first);
            await settingsChange(client.page, { encoder: 'vp8enc' });
            const other = await settled(show, WHOLE);
            res.check('another codec has the whole size', other === WHOLE, other);
            await settingsChange(client.page, { encoder: 'h264enc' });
            const again = await settled(show, BOUNDED);
            res.check('back on H.264 the picture is within the bound again', again === BOUNDED, again);
            await client.page.evaluate(() => { window.postMessage({ type: 'setManualResolution', width: 4000, height: 3000 }, window.location.origin); });
            const preset = await settled(show, PRESET);
            res.check('so is a preset', preset === PRESET, preset);
            await settingsChange(client.page, { encoder: 'vp8enc' });
            const preset8 = await settled(show, '4000x3000');
            res.check('which another codec has whole', preset8 === '4000x3000', preset8);
            res.check('the server had nothing larger to tell of', !(await host.saw('larger than Chromium', 1)));
        } finally {
            await client.browser.close();
        }
    } finally {
        await host.stop();
        await host.close();
    }
    res.finish();
});

test('websockets', async () => {
    const res = new Checks('large-picture-websockets');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label: 'websockets', mode: 'websockets', env: { SELKIES_ENCODER: 'h264enc' } });
        const client = await launchClient(url, { mode: 'websockets', viewport: WINDOW });
        try {
            const size = await settled(() => waitWsVideo(client.page, 5), WHOLE);
            res.check('H.264 over a WebSocket has the whole size', size === WHOLE, size);
        } finally {
            await client.browser.close();
        }
    } finally {
        await host.stop();
        await host.close();
    }
    res.finish();
});

test('fixed', async () => {
    const res = new Checks('large-picture-fixed');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({
            label: 'fixed', mode: 'webrtc',
            env: { SELKIES_ENCODER: 'h264enc', SELKIES_MANUAL_WIDTH: FIXED[0], SELKIES_MANUAL_HEIGHT: FIXED[1] },
        });
        const client = await launchClient(url, { mode: 'webrtc', viewport: { width: 1280, height: 720 } });
        try {
            res.check('a fixed size past the bound is named in the log', await host.saw(`an H.264 picture of ${FIXED.join('x')} is larger than Chromium`, 45));
        } finally {
            await client.browser.close();
        }
    } finally {
        await host.stop();
        await host.close();
    }
    res.finish();
});

for (const engine of ENGINES) {
    test(`slices-${engine}`, async () => {
        const res = new Checks(`large-picture-slices-${engine}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const { url } = await host.start({ label: `slices-${engine}`, mode: 'websockets', env: { SELKIES_ENCODER: 'h264enc', SELKIES_FRAMERATE: '15' } });
            const client = await launchClient(url, { mode: 'websockets', engine, viewport: WINDOW });
            const [width, height] = WHOLE.split('x');
            let painter: ReturnType<typeof spawn> | null = null;
            try {
                const size = await settled(() => waitWsVideo(client.page, 5), WHOLE);
                res.check('the whole size is shown', size === WHOLE, size);
                painter = spawn(suitesBin('motion-scene'), [process.env.E2E_DISPLAY ?? '', width, height, '15'], { stdio: 'ignore' });
                const seen = new Map<number, Checked>();
                for (const until = Date.now() + 40_000; Date.now() < until && seen.size < 20;) {
                    const picture = await checkPicture(client.page);
                    // Between two pictures the code strip may be read half drawn.
                    if (picture && picture.ambiguous === 0 && picture.index > 0) seen.set(picture.index, picture);
                    await sleep(100);
                }
                const broken = [...seen.values()].filter((p) => p.mismatch > CLEAN_FRACTION);
                res.check('twenty moving pictures are read', seen.size >= 20, seen.size);
                res.check('and each is the one it says it is, in every slice', broken.length === 0, broken.slice(0, 3));
            } finally {
                painter?.kill();
                await client.browser.close();
            }
        } finally {
            await host.stop();
            await host.close();
        }
        res.finish();
    });
}
