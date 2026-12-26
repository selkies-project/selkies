/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Remembered decode pace across WebSockets sessions.
 *
 * A slow decoder that falls behind engages `DecodePace`, sends `DECODE_PACE`,
 * and persists the settled pace in `localStorage` keyed by origin, codec,
 * resolution, 4:4:4, and 10-bit. On reload, the next session opens at that pace
 * so the first 10 s show no `overload` resyncs; switching codec does not
 * inherit the pace or erase the previous codec's entry; a fast device stores
 * nothing; and when a previously slow device keeps up, `DecodePace` lifts
 * upward after `LIFT_S` (20 s) instead of staying stuck for the session.
 * A page whose video worker gave up decoding keeps the pace, and lifts it too.
 * Until a pace is learned, a key frame that finds the page's decoder behind is
 * decoded in place of its backlog, rather than shown once that has gone by.
 * @module
 */
import type { ConsoleMessage, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { ENGINES, launchBrowser } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { PAGE_TAP_JS } from '../lib/page.ts';
import { waitWsVideo, within } from '../lib/stream.ts';
import { isRecord, numberOr, stringOr } from '../../web/selkies-web-core/lib/narrow.ts';

const TURBO = { SELKIES_VIDEO_STREAMING_MODE: 'true' };
const KEY_JS = "(location.origin + location.pathname).replace(/[^a-zA-Z0-9._-]/g, '_') + '_decode_pace'";
const PACE_LOG = "its client's decoder keeps up with ";
const RESTORED_LOG = 'capturing at the chosen ';

/**
 * Wraps `VideoDecoder` on the page and inside any `Blob` worker so each decoded
 * chunk takes at least `slowMs` ms while reporting the queued chunks in
 * `decodeQueueSize`. Reads `localStorage.getItem('__slow_decode_ms')` at load
 * time so the suite can toggle slow vs. fast decoding across reloads.
 * @param failMs Where set, only a worker's decoder is slow, and it fails after
 *     that many ms.
 * @returns Classic init script source.
 */
function slowDecoderShimJs(failMs = 0): string {
    return `
    (() => {
      const slowMs = Number(localStorage.getItem('__slow_decode_ms') || 0);
      if (!(slowMs > 0)) return;
      function installSlowDecoder(scope, ms, failMs) {
        const Real = scope.VideoDecoder;
        if (!Real) return;
        if (failMs) scope.VideoDecoder = class extends Real {
          constructor(init) {
            super(init);
            setTimeout(() => { if (this.state === 'configured') init.error(new DOMException('Decode error', 'EncodingError')); }, failMs);
          }
        };
        const proto = Real.prototype;
        const origDecode = proto.decode;
        const origReset = proto.reset;
        const origClose = proto.close;
        const origQueueDesc = Object.getOwnPropertyDescriptor(proto, 'decodeQueueSize');
        const states = new WeakMap();
        const stateOf = (dec) => {
          let st = states.get(dec);
          if (!st) {
            st = { q: [], timer: null };
            states.set(dec, st);
          }
          return st;
        };
        const clear = (dec) => {
          const st = states.get(dec);
          if (!st) return;
          st.q.length = 0;
          if (st.timer !== null) { clearTimeout(st.timer); st.timer = null; }
        };
        const drain = (dec) => {
          const st = stateOf(dec);
          st.timer = null;
          if (!st.q.length || dec.state !== 'configured') { st.q.length = 0; return; }
          const chunk = st.q.shift();
          try { origDecode.call(dec, chunk); } catch {}
          if (st.q.length) st.timer = setTimeout(() => drain(dec), ms);
        };
        proto.decode = function(chunk) {
          const st = stateOf(this);
          st.q.push(chunk);
          if (st.timer === null) st.timer = setTimeout(() => drain(this), ms);
        };
        proto.reset = function() { clear(this); return origReset.call(this); };
        proto.close = function() { clear(this); return origClose.call(this); };
        if (origQueueDesc && origQueueDesc.get) {
          Object.defineProperty(proto, 'decodeQueueSize', {
            configurable: true,
            get() {
              const st = states.get(this);
              return origQueueDesc.get.call(this) + (st ? st.q.length : 0);
            },
          });
        }
      }
      if (!${failMs}) installSlowDecoder(window, slowMs, 0);
      const workerPrelude = '(' + installSlowDecoder.toString() + ')(self, ' + String(slowMs) + ', ${failMs});\\n';
      const origCreate = URL.createObjectURL.bind(URL);
      URL.createObjectURL = function(obj) {
        if (obj instanceof Blob && obj.type === 'text/javascript') {
          return origCreate(new Blob([workerPrelude, obj], { type: 'text/javascript' }));
        }
        return origCreate(obj);
      };
    })();
    `;
}

/** One stored entry read back from `<origin>_decode_pace`. */
interface StoredEntry {
    fps: number;
    path: string;
}

/**
 * Reads the persisted decode-pace map from the page's `localStorage`.
 * @param page The browser page.
 * @returns Map from stream sub-key to its parsed `{ fps, path }`.
 */
async function readStoredPaces(page: Page): Promise<Map<string, StoredEntry>> {
    const raw: unknown = await within(page.evaluate<unknown>(`JSON.parse(localStorage.getItem(${KEY_JS}) || 'null')`));
    const out = new Map<string, StoredEntry>();
    if (!isRecord(raw)) return out;
    for (const [k, v] of Object.entries(raw)) {
        if (!isRecord(v)) continue;
        const fps = numberOr(v.fps);
        const path = stringOr(v.path);
        if (fps !== undefined && path !== undefined) out.set(k, { fps, path });
    }
    return out;
}

/** Notes the chunks waiting in a page decoder as each key frame reaches it, and the decoder's resets. */
const KEYS_JS = `(() => {
  const proto = VideoDecoder.prototype;
  const { decode, reset } = proto;
  window.__keys = { behind: [], resets: 0, peak: 0 };
  proto.decode = function (chunk) {
    if (chunk.type === 'key') window.__keys.behind.push(this.decodeQueueSize);
    window.__keys.peak = Math.max(window.__keys.peak, this.decodeQueueSize);
    return decode.call(this, chunk);
  };
  proto.reset = function () { window.__keys.resets++; return reset.call(this); };
})();`;

test('backlog', async () => {
    const res = new Checks('decode-pace-backlog');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label: 'backlog', mode: 'websockets', env: { ...TURBO, SELKIES_USE_CPU: 'true' } });
        const browser = await launchBrowser('chromium');
        try {
            const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
            await context.addInitScript("localStorage.setItem('__slow_decode_ms', '100')");
            await context.addInitScript(slowDecoderShimJs());
            await context.addInitScript(KEYS_JS);
            const page = await context.newPage();
            await page.goto(url, { waitUntil: 'load' });
            res.check('video flowing', await waitWsVideo(page, 30));
            await sleep(10_000);
            const seen: unknown = await within(page.evaluate('window.__keys'));
            const { behind, resets } = isRecord(seen) ? seen : {};
            const keys = Array.isArray(behind) ? behind.map(Number) : [];
            res.check('key frames come to a decoder that is behind', keys.length > 1, seen);
            res.check('and each is decoded in place of what waited ahead of it', Number(resets) > 0 && keys.every((queued) => queued <= 6), seen);
        } finally {
            await browser.close();
        }
    } finally {
        await host.close();
    }
    res.finish();
});

/** Whether `done` held within `seconds`. */
async function until(done: () => Promise<boolean>, seconds: number): Promise<boolean> {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(250)) if (await done()) return true;
    return false;
}

test('handover', async () => {
    const res = new Checks('decode-pace-handover');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label: 'handover', mode: 'websockets', env: TURBO });
        const browser = await launchBrowser('firefox');
        try {
            const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
            await context.addInitScript("localStorage.setItem('__slow_decode_ms', '40')");
            await context.addInitScript(slowDecoderShimJs(12_000));
            const page = await context.newPage();
            const paces: number[] = [];
            page.on('console', (msg: ConsoleMessage) => {
                const m = /the decoder keeps up with (\d+) fps; asking for that/.exec(msg.text());
                if (m) paces.push(Number(m[1]));
            });
            await page.goto(url, { waitUntil: 'load' });
            res.check('video flowing', await waitWsVideo(page, 30));
            const divert = async (): Promise<boolean> => (await within(page.evaluate('window.videoDivertOn'))) === true;
            res.check('the video worker decodes', await until(divert, 10));
            res.check('the page takes the stream over from it', await until(async () => !(await divert()), 20));
            const learned = paces.at(-1) ?? 0;
            res.check('the worker had asked for a pace', learned >= 10 && learned < 60, paces);
            // Twenty seconds keeping up in a row lift it, and a page held up for one starts them over, or lowers it first.
            const asked = paces.length;
            const lifted = (): boolean => paces.some((pace, i) => i >= asked && pace > (paces[i - 1] ?? pace));
            res.check('and the page, whose decoder keeps up, lifts it', await until(() => Promise.resolve(lifted()), 60), paces);
        } finally {
            await browser.close();
        }
    } finally {
        await host.close();
    }
    res.finish();
});

for (const engine of ENGINES) {
    test(engine, async () => {
        const res = new Checks(`decode-pace-${engine}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const started = await host.start({ label: engine, mode: 'websockets', env: TURBO });
            const browser = await launchBrowser(engine);
            try {
                const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
                await context.addInitScript(PAGE_TAP_JS);
                await context.addInitScript(slowDecoderShimJs());
                const page = await context.newPage();
                const consoleLines: string[] = [];
                page.on('console', (msg: ConsoleMessage) => { consoleLines.push(msg.text()); });

                // 1. Fast device keeps up: asks for nothing and stores nothing.
                await page.goto(`${started.url}/?mode=websockets`, { waitUntil: 'load' });
                res.check('fast device: video flowing', await waitWsVideo(page, 30));
                await sleep(5000);
                const fastStored = await readStoredPaces(page);
                const fastLog = await host.log();
                res.check('fast device: stores no decode pace', fastStored.size === 0, Object.fromEntries(fastStored));
                res.check('fast device: server receives no DECODE_PACE', !fastLog.includes(PACE_LOG));

                // 2. Session 1 with a slow decoder (~25 fps): falls behind, engages, persists.
                await within(page.evaluate("localStorage.setItem('__slow_decode_ms', '40')"));
                consoleLines.length = 0;
                await page.reload({ waitUntil: 'load' });
                res.check('session 1 (slow): video flowing', await waitWsVideo(page, 30));

                let stored = new Map<string, StoredEntry>();
                for (const until = Date.now() + 20_000; Date.now() < until;) {
                    stored = await readStoredPaces(page);
                    if (stored.size > 0) break;
                    await sleep(500);
                }
                const h264Key = [...stored.keys()].find((k) => k.startsWith('h264_'));
                const learnedFps = h264Key ? (stored.get(h264Key)?.fps ?? 0) : 0;
                res.check('session 1 (slow): learns and stores an H.264 pace below 60 fps',
                    Boolean(h264Key) && learnedFps >= 10 && learnedFps < 60, Object.fromEntries(stored));
                res.check('session 1 (slow): server applies the learned pace',
                    (await host.log()).includes(PACE_LOG));

                // 3. Session 2 reload with the same slow decoder: opens paced, zero overload resyncs in first 10 s.
                const logBeforeReload = (await host.log()).length;
                consoleLines.length = 0;
                await page.reload({ waitUntil: 'load' });
                res.check('session 2 (slow): video flowing', await waitWsVideo(page, 30));
                await sleep(10_000);
                const reloadLog = (await host.log()).slice(logBeforeReload);
                const recalledLine = consoleLines.find((l) => l.includes('starting from remembered pace'));
                const pathFlipLine = consoleLines.find((l) => l.includes('decoder path changed'));
                const reEngagedLines = consoleLines.filter((l) => l.includes('the decoder keeps up with '));
                const overloads = consoleLines.filter((l) => l.includes('keyframe requested: overload'));
                res.check('session 2 (slow): recalls remembered pace on connect', Boolean(recalledLine), recalledLine ?? '');
                res.check('session 2 (slow): no spurious hardware/software path flip before first frame', !pathFlipLine, pathFlipLine ?? '');
                res.check('session 2 (slow): server holds capture at remembered pace immediately',
                    reloadLog.includes(`${PACE_LOG}${learnedFps} fps`), reloadLog.split('\n').slice(-10).join('\n'));
                res.check('session 2 (slow): zero overload resyncs and no re-engage during the first 10 s',
                    overloads.length === 0 && reEngagedLines.length === 0,
                    { overloads, reEngagedLines });

                // 4. Switching codec does not inherit H.264's pace or erase H.264's stored entry.
                const logBeforeSwitch = (await host.log()).length;
                await within(page.evaluate("window.postMessage({ type: 'settings', settings: { encoder: 'vp9enc' } }, window.location.origin)"));
                let lifted = false;
                let switchLog = '';
                for (const until = Date.now() + 10_000; Date.now() < until;) {
                    switchLog = (await host.log()).slice(logBeforeSwitch);
                    if (switchLog.includes(RESTORED_LOG)) {
                        lifted = true;
                        break;
                    }
                    await sleep(300);
                }
                const afterSwitchStored = await readStoredPaces(page);
                const switchConsole = consoleLines.filter((l) => l.includes('[decode]'));
                res.check('codec switch: VP9 does not inherit H.264 pace', lifted,
                    { switchConsole, switchLogLines: switchLog.split('\n').filter((l) => l.includes('Display') || l.includes('Configuring')) });
                res.check('codec switch: H.264 entry stays intact in localStorage',
                    Boolean(h264Key && afterSwitchStored.get(h264Key)?.fps === learnedFps),
                    Object.fromEntries(afterSwitchStored));

                // Switch back to H.264, then check that another resolution does not inherit 1280x720's pace.
                await within(page.evaluate("window.postMessage({ type: 'settings', settings: { encoder: 'h264enc' } }, window.location.origin)"));
                await sleep(1000);
                await within(page.evaluate("localStorage.removeItem('__slow_decode_ms')"));
                await page.setViewportSize({ width: 960, height: 540 });
                consoleLines.length = 0;
                await page.reload({ waitUntil: 'load' });
                res.check('other resolution: video flowing at 960x540', await waitWsVideo(page, 30));
                await sleep(2000);
                const inheritedRes = consoleLines.some((l) => l.includes('starting from remembered pace'));
                res.check('other resolution: 960x540 does not inherit 1280x720 pace', !inheritedRes,
                    consoleLines.filter((l) => l.includes('[decode]')));

                // 5. Long-session recovery: device gets fast again at 1280x720 -> opens at remembered pace, then lifts after LIFT_S (20 s).
                await page.setViewportSize({ width: 1280, height: 720 });
                consoleLines.length = 0;
                await page.reload({ waitUntil: 'load' });
                res.check('recovery session (fast): video flowing', await waitWsVideo(page, 30));
                let liftedFps = 0;
                for (const until = Date.now() + 30_000; Date.now() < until;) {
                    for (const line of consoleLines) {
                        const m = /the decoder keeps up with (\d+) fps; asking for that/.exec(line);
                        if (m && Number(m[1]) > learnedFps) {
                            liftedFps = Number(m[1]);
                            break;
                        }
                    }
                    if (liftedFps > learnedFps) break;
                    await sleep(500);
                }
                res.check('recovery session (fast): remembered pace lifts upward after LIFT_S instead of sticking',
                    liftedFps > learnedFps, `learned=${learnedFps} lifted=${liftedFps}`);
            } finally {
                await browser.close();
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}
