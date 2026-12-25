/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// What a page says about encoders its browser cannot play.
//
// Each dashboard layout's encoder menu lists every encoder the server allows
// and disables the ones this browser cannot play on the transport, each marked
// as unsupported by the browser, so a missing option reads as the browser's
// limit and never as a server feature left out. A stream the browser cannot
// play at all, from an encoder the server holds, is said on the page for the
// owner and a viewer alike: the WebSocket core learns it from the stream, the
// WebRTC core is told by the server once the browser's answer left the codec
// out. Chromium on Linux plays no H.265, which is the case driven here, and
// WebKit with its H.264 taken away, over WebSockets: its video worker goes on
// receiving that stream, whose frames start the page's. A page beside the
// display's owner is told the same of the owner's pick, and asks for an
// encoder it can play once the owner left and the display is its own.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { openVideoSettings } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo, within, type VideoSize } from '../lib/stream.ts';

const LAYOUTS = ['default', 'wish', 'edge'] as const;
const MODES = ['websockets', 'webrtc'] as const;
const UNSUPPORTED = 'Unsupported Browser';
/** The page's and its blob workers' VideoDecoder refusing H.264, as WebKit's does where GStreamer has no decoder for it. */
const NO_H264_JS = `
  (() => {
    const refuse = () => {
      const D = self.VideoDecoder;
      if (!D) return;
      const none = (cfg) => /^avc1/.test((cfg && cfg.codec) || '');
      const supported = D.isConfigSupported.bind(D), configure = D.prototype.configure;
      D.isConfigSupported = (cfg) => none(cfg) ? Promise.resolve({ supported: false, config: cfg }) : supported(cfg);
      D.prototype.configure = function (cfg) {
        if (none(cfg)) throw new DOMException('no H.264 decoder', 'NotSupportedError');
        return configure.call(this, cfg);
      };
    };
    refuse();
    const Real = window.Blob;
    window.Blob = class extends Real {
      constructor(parts = [], opts = {}) {
        super(/javascript/.test(opts.type || '') ? ['(' + refuse + ')();', ...parts] : parts, opts);
      }
    };
  })();
`;
// The key-frame requests the page sends through its transport (window.selkiesTransport).
const KEYFRAME_TAP_JS = `
  window.__keyframeAsks = 0;
  (() => {
    let transport = null;
    Object.defineProperty(window, 'selkiesTransport', {
      configurable: true,
      get: () => transport,
      set: (v) => {
        transport = v;
        if (v && v.send) {
          const send = v.send.bind(v);
          v.send = (m) => { if (m === 'REQUEST_KEYFRAME') window.__keyframeAsks++; return send(m); };
        }
      },
    });
  })();
`;
const H265 = 'H.265';
const H264 = 'H.264';

declare global {
    interface Window {
        __keyframeAsks?: number;
    }
}

function waitVideo(page: Page, mode: string): Promise<VideoSize | null> {
    return mode === 'webrtc' ? waitWrVideo(page, 45) : waitWsVideo(page, 30);
}

/**
 * The encoder menu's options as [text, disabled], the video settings opened
 * in `layout` first; null when the select never renders.
 */
async function encoderMenu(page: Page, layout: string): Promise<[string, boolean][] | null> {
    if (!(await openVideoSettings(page, layout, '#encoderSelect'))) return null;
    for (const until = Date.now() + 10_000; Date.now() < until;) {
        const options = await within(page.evaluate(() => [...document.querySelectorAll('#encoderSelect option')]
            .map((o): [string, boolean] => [o.textContent, o instanceof HTMLOptionElement && o.disabled])));
        if (options.length) return options;
        await sleep(300);
    }
    return null;
}

async function menuBlock(host: Host, dashboard: string, mode: string): Promise<Checks> {
    const res = new Checks(`encoder-menu-${dashboard}-${mode}`);
    const { url } = await host.start({ label: `menu-${dashboard}-${mode}`, mode, env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: dashboard } });
    try {
        const browser = await launchChromium();
        try {
            const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1 });
            await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
            const page = await ctx.newPage();
            await page.goto(url, { waitUntil: 'load' });
            res.check('video streams', (await waitVideo(page, mode)) !== null);
            const entries = await encoderMenu(page, dashboard);
            const byLabel = new Map<string, [string, boolean]>();
            for (const [text, disabled] of entries ?? []) {
                byLabel.set(text.replace(UNSUPPORTED, '').trim().replace(/^[()[\]]+|[()[\]]+$/g, '').trim(), [text, disabled]);
            }
            // Every full-frame codec, and JPEG over WebSockets only.
            res.check('every encoder the server allows is listed', entries !== null && entries.length === (mode === 'webrtc' ? 5 : 6), entries);
            const h265 = byLabel.get(H265);
            res.check('H.265, which this browser does not play, is listed disabled and marked as unsupported here',
                h265 !== undefined && h265[1] && h265[0].includes(UNSUPPORTED), h265 ?? null);
            const h264 = byLabel.get(H264);
            res.check('H.264 is listed, enabled, and unmarked', h264 !== undefined && !h264[1] && !h264[0].includes(UNSUPPORTED), h264 ?? null);
        } finally {
            await browser.close();
        }
    } finally {
        await host.stop();
    }
    return res;
}

/** The status bar's text once it shows the undecodable-stream notice, else whatever it last showed. */
async function waitNotice(page: Page, notice: string, timeoutS = 40): Promise<string | null> {
    let shown: string | null = null;
    for (const until = Date.now() + timeoutS * 1000; Date.now() < until;) {
        shown = await within(page.evaluate(() => {
            const e = document.getElementById('status-display');
            return e && !e.classList.contains('hidden') ? e.textContent : null;
        }));
        if (shown?.includes(notice)) return shown;
        await sleep(500);
    }
    return shown;
}

/**
 * The server holding `codec` for browsers that play none: the owner's page and a
 * viewer's both say so for as long as it lasts instead of staying black and
 * quiet, and then ask for no key frame, which nothing they could play would
 * answer.
 */
async function pinnedBlock(host: Host, mode: string, codec: typeof H265 | typeof H264): Promise<Checks> {
    const name = `pinned-${codec === H265 ? 'h265' : 'h264'}-${mode}`;
    const notice = `${codec} video, which this browser cannot decode`;
    const res = new Checks(`encoder-${name}`);
    const { url } = await host.start({ label: name, mode, env: { SELKIES_ENCODER: codec === H265 ? 'h265enc' : 'h264enc' } });
    const browser = codec === H265 ? await launchChromium() : await launchBrowser('webkit');
    try {
        for (const [role, hash] of [['owner', ''], ['viewer', '#shared']] as const) {
            const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1 });
            try {
                await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
                await ctx.addInitScript({ content: KEYFRAME_TAP_JS });
                if (codec === H264) await ctx.addInitScript({ content: NO_H264_JS });
                const page = await ctx.newPage();
                const said: string[] = [];
                page.on('console', (m) => said.push(m.text()));
                await page.goto(`${url}/${hash}`, { waitUntil: 'load' });
                const shown = await waitNotice(page, notice);
                res.check(`${role}: the page says the session streams ${codec} video it cannot decode`, shown?.includes(notice), shown ?? said.slice(-3));
                const before = await within(page.evaluate(() => window.__keyframeAsks ?? 0));
                await sleep(5000);
                const asks = (await within(page.evaluate(() => window.__keyframeAsks ?? 0))) - before;
                if (mode === 'websockets') res.check(`${role}: then it asks for no key frame`, asks === 0, `${asks} in 5 s`);
                const still = await waitNotice(page, notice, 1);
                res.check(`${role}: the notice stands as the stream's frames keep coming`, still?.includes(notice), still);
            } finally {
                await ctx.close();
            }
        }
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** A page that cannot play the owner's stream, beside the owner and after it left. */
async function handoverBlock(host: Host): Promise<Checks> {
    const res = new Checks('encoder-handover');
    const { url } = await host.start({ label: 'handover' });
    const browser = await launchBrowser('chromium');
    try {
        const owner = await (await browser.newContext()).newPage();
        await owner.goto(url);
        res.check('the owner streams', await waitWsVideo(owner, 30) !== null);
        const context = await browser.newContext();
        await context.addInitScript({ content: NO_H264_JS });
        const beside = await context.newPage();
        await beside.goto(url);
        const shown = await waitNotice(beside, `${H264} video, which this browser cannot decode`, 15);
        res.check("a page beside it says its browser cannot play the owner's pick", shown?.includes('cannot decode'), shown);
        await owner.context().close();
        res.check('and plays the display once it is its own', await waitWsVideo(beside, 20) !== null);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

for (const which of ['menu', 'pinned', 'handover']) {
    test(which, async () => {
        const host = new Host(suiteOf(import.meta.filename));
        const failures: string[] = [];
        // Each block prints its count as it ends, as it would on its own.
        const ran = (res: Checks): void => {
            try {
                res.finish();
            } catch (e) {
                failures.push(String(e));
            }
        };
        try {
            if (which === 'menu') {
                for (const dashboard of LAYOUTS) {
                    for (const mode of MODES) ran(await menuBlock(host, dashboard, mode));
                }
            } else if (which === 'handover') {
                ran(await handoverBlock(host));
            } else {
                for (const mode of MODES) ran(await pinnedBlock(host, mode, H265));
                ran(await pinnedBlock(host, 'websockets', H264));
            }
        } finally {
            await host.close();
        }
        if (failures.length) throw new Error(failures.join('\n'));
    });
}
