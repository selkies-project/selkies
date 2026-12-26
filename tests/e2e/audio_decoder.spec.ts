/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * An error nothing in the audio decoder's worker catches. The page starts
 * another worker and the sound plays on in the context it had; a worker that
 * fails again soon after is not replaced, so one that always fails is started
 * twice and no more (`-always`). `socket-worker` has the session's socket read
 * in its worker, which feeds the decoder without the page, and `page-socket` on
 * the page (`?socket_worker=false`).
 * @module
 */
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { cutState, HOOKS, longestSilence, pageNow } from '../lib/cut.ts';
import { pulseSine, pulseUnload } from '../lib/desktop.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { waitWsVideo, within } from '../lib/stream.ts';

/**
 * Counts the audio decoder's workers and gives each a way to fail: at a word
 * on a channel, or by itself soon after it starts where `always` says.
 */
const failJs = (always: boolean): string => `(() => {
  window.__decoders = 0;
  const Real = window.Blob;
  window.Blob = class extends Real {
    constructor(parts = [], options = {}) {
      const decoder = typeof parts[0] === 'string' && parts[0].includes('initializeDecoderInWorker');
      if (decoder) window.__decoders++;
      super(decoder ? [...parts, ${JSON.stringify(always
        ? "setTimeout(() => { throw new Error('injected'); }, 200);"
        : "const failing = new BroadcastChannel('fail'); failing.onmessage = () => { throw new Error('injected'); };")}] : parts, options);
    }
  };
  window.__fail = () => { const line = new BroadcastChannel('fail'); line.postMessage(1); line.close(); };
})();`;

const decoders = (page: Page): Promise<number> => within(page.evaluate<number>('window.__decoders'));

/**
 * The longest the tone was silent in the last two seconds, in ms: all of them
 * where the level was not read. A single reading of nothing is one taken right
 * after another's.
 */
async function silence(page: Page): Promise<number> {
    const from = await pageNow(page) - 2000;
    const { levels } = await cutState(page);
    return levels.filter(([at]) => at >= from).length > 10 ? Math.round(longestSilence(levels, from)) : 2000;
}

/** One page playing a tone, `query` and `script` its own. */
async function playing(label: string, query: string, always: boolean, run: (res: Checks, page: Page) => Promise<void>): Promise<void> {
    const res = new Checks(`audio-decoder-${label}`);
    const host = new Host(suiteOf(import.meta.filename));
    let tone: string | null = null;
    try {
        const { url } = await host.start({ label, mode: 'websockets' });
        tone = pulseSine();
        const browser = await launchChromium();
        try {
            const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
            for (const content of [HOOKS, failJs(always)]) await page.addInitScript({ content });
            await page.goto(`${url}/${query}`, { waitUntil: 'load' });
            res.check('the page streams', (await waitWsVideo(page, 30)) !== null);
            await page.mouse.click(640, 360);
            await sleep(3000);
            await run(res, page);
        } finally {
            await browser.close();
        }
    } finally {
        pulseUnload(tone);
        await host.stop();
        await host.close();
    }
    res.finish();
}

for (const [label, query] of [['socket-worker', ''], ['page-socket', '?socket_worker=false']] as const) {
    test(label, () => playing(label, query, false, async (res, page) => {
        const { acs: made } = await cutState(page);
        const before = await silence(page);
        res.check('the tone plays, on one decoder', before < 250 && await decoders(page) === 1, [before, await decoders(page)]);
        await within(page.evaluate('window.__fail()'));
        await sleep(4000);
        const after = await silence(page);
        res.check('its worker failed, the tone plays on', after < 250, after);
        res.check('on another worker', await decoders(page) === 2, await decoders(page));
        const { acs } = await cutState(page);
        res.check('and in the context it had', acs === made, [made, acs]);
    }));

    test(`${label}-always`, () => playing(`${label}-always`, query, true, async (res, page) => {
        await sleep(3000);
        res.check('a worker that always fails is started twice and no more', await decoders(page) === 2, await decoders(page));
        await within(page.evaluate('window.selkiesTransport.close()'));
        await sleep(6000);
        res.check('and as often again on the next connection', await decoders(page) === 4, await decoders(page));
    }));
}
