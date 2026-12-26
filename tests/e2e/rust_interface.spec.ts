/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The Rust interface over a real session: it opens and closes by pointer and
// by keys and leaves the session its own while it is shut, a pick made in it
// is stored and sent as the dashboard stores and sends it and is there again
// after a reload, what the server locks is not offered, files are listed,
// found by typing, and put in new folders, and a viewer is offered nothing of
// the session's. The interface is one canvas, so a control is found through
// the interface's own agent (`window.__selkiesUiAgent`) and pressed where it
// is, with the browser's own pointer.
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { ENGINES, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { REPO, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { WIRE_TAP_JS } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** The assembled web bundle, the only one with the interface's module in it (`scripts/ci/build-web.sh`). */
const WEB = join(REPO, 'dist/web');

/** One control as the interface reports it. */
interface Control { id: string; label: string; rect: [number, number, number, number]; focused: boolean }

const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));

/** Everything the interface has on the screen. */
async function controls(page: Page): Promise<Control[]> {
    const told = await ev<{ tree?: { elements: Control[] } }>(page, `JSON.parse(window.__selkiesUiAgent('{"cmd":"layout"}'))`);
    return told.tree?.elements ?? [];
}

const find = async (page: Page, id: string): Promise<Control | undefined> => (await controls(page)).find((c) => c.id === id);

/** Waits for a control to show, or with `gone` to go. */
async function shows(page: Page, id: string, gone = false): Promise<boolean> {
    for (const end = Date.now() + 5000; Date.now() < end; await sleep(100)) {
        if (((await find(page, id)) !== undefined) !== gone) return true;
    }
    return false;
}

/** Presses a control, `at` a share of its width, scrolling it into sight first. */
async function press(page: Page, id: string, at = 0.5): Promise<boolean> {
    if (!(await shows(page, id))) return false;
    const height = page.viewportSize()?.height ?? 0;
    let held = await find(page, id);
    for (let tries = 0; held && held.rect[1] + held.rect[3] > height * 0.8 && tries < 8; tries += 1) {
        const before = held.rect[1];
        await page.mouse.move(held.rect[0] + 8, height * 0.6);
        await page.mouse.wheel(0, 240);
        await sleep(400);
        held = await find(page, id);
        if (held?.rect[1] === before) break;
    }
    if (!held) return false;
    const [x, y, w, h] = held.rect;
    await page.mouse.click(x + w * at, y + h * 0.6);
    await sleep(200);
    return true;
}

/** Whether the page sent a text with all of `parts` in it since the taps were last cleared. */
async function sent(page: Page, ...parts: string[]): Promise<boolean> {
    for (const end = Date.now() + 5000; Date.now() < end; await sleep(100)) {
        const texts = await ev<string[]>(page, 'window.__wireSent');
        if (texts.some((text) => parts.every((part) => text.includes(part)))) return true;
    }
    return false;
}

/** The stored settings, by their names without the page's prefix. */
const stored = (page: Page, name: string): Promise<string | null> => ev(page, `(() => {
  const key = Object.keys(localStorage).find((k) => k.endsWith('_${name}'));
  return key === undefined ? null : localStorage.getItem(key);
})()`);

const video = (page: Page, mode: string): ReturnType<typeof waitWsVideo> =>
    (mode === 'webrtc' ? waitWrVideo(page, 60) : waitWsVideo(page, 45));

async function open(page: Page): Promise<boolean> {
    if (await find(page, 'close_dashboard')) return true;
    await press(page, 'activator');
    return shows(page, 'close_dashboard');
}

async function cell(host: Host, engine: Engine, mode: string): Promise<Checks> {
    const tag = `${engine}-${mode}`;
    const res = new Checks(`rust-interface-${tag}`);
    const folder = mkdtempSync(join(tmpdir(), 'selkies-rust-interface-'));
    writeFileSync(join(folder, 'letter.txt'), 'hello');
    writeFileSync(join(folder, 'picture.png'), 'x');
    mkdirSync(join(folder, 'inside'));
    const { url } = await host.start({
        label: tag, mode,
        env: {
            SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'tactile', SELKIES_FILE_MANAGER_PATH: folder,
            SELKIES_USE_CPU: 'true|locked', SELKIES_FILE_TRANSFERS: 'upload,download',
        },
    });
    const browser = await launchBrowser(engine);
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        const errors: string[] = [];
        page.on('pageerror', (e) => errors.push(e.message));
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await video(page, mode)));
        res.check('the handle is there and nothing else is open', await shows(page, 'activator') && !(await find(page, 'close_dashboard')));

        await page.mouse.click(640, 600);
        await ev(page, 'window.__wireSent.length = 0');
        await page.keyboard.press('q');
        res.check('shut, a key is the session\'s', await sent(page, 'kd,') || await sent(page, 'kc,'));

        res.check('a press on the handle opens it', await open(page));
        await ev(page, 'window.__wireSent.length = 0');
        await page.keyboard.press('ArrowDown');
        await sleep(300);
        res.check('open, a key is the interface\'s', !(await ev<string[]>(page, 'window.__wireSent')).some((text) => /^k[dc],/.test(text)));

        res.check('what the server locked is not offered', !(await find(page, 'set:use_cpu')));
        await press(page, 'set:rate_control_mode:cbr');
        await press(page, 'set:video_bitrate', 0.5);
        const rate = Number(await stored(page, 'video_bitrate'));
        res.check('a slider\'s pick is stored', rate > 100, rate);
        res.check('and sent', await sent(page, 'SETTINGS', `"video_bitrate":${rate}`), rate);
        await press(page, 'tab:1');
        await press(page, 'set:hide_on_blur');
        res.check('a switch of the page\'s own is stored', (await stored(page, 'hide_on_blur')) === 'true');
        await press(page, 'set:hide_on_blur');

        await press(page, 'files:open');
        res.check('the files of the session are listed', await shows(page, 'file:letter.txt') && await shows(page, 'file:inside'));
        await press(page, 'files:find');
        await page.keyboard.type('pict');
        res.check('typing finds the ones that match', await shows(page, 'file:letter.txt', true) && await shows(page, 'file:picture.png'));
        await press(page, 'files:mkdir_open');
        await press(page, 'files:name');
        await page.keyboard.type('Nëw folder');
        await page.keyboard.press('Enter');
        await sleep(1000);
        res.check('a folder is made under the name typed', existsSync(join(folder, 'Nëw folder')));
        await page.keyboard.press('Escape');
        res.check('Escape closes the dialog and leaves the panels', await shows(page, 'files:refresh', true) && Boolean(await find(page, 'close_dashboard')));
        await page.keyboard.press('Escape');
        res.check('and then the panels', await shows(page, 'close_dashboard', true));

        await page.keyboard.press('Control+Shift+KeyM');
        res.check('Ctrl+Shift+M opens it', await shows(page, 'close_dashboard'));
        await page.mouse.click(20, 20);
        res.check('a press beside it closes it', await shows(page, 'close_dashboard', true));

        await page.reload({ waitUntil: 'load' });
        await video(page, mode);
        await open(page);
        const values = await ev<string>(page, 'window.__selkiesUiAgent(\'{"cmd":"layout"}\')');
        res.check('after a reload the pick is there again', Number(await stored(page, 'video_bitrate')) === rate && values.includes('set:video_bitrate'));
        res.check('nothing failed in the page', errors.length === 0, errors);
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** A view-only page draws the interface with nothing of the session's in it. */
async function viewer(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-viewer');
    const { url } = await host.start({ label: 'viewer', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
        const page = await ctx.newPage();
        await page.goto(`${url}/?view=1`, { waitUntil: 'load' });
        await video(page, 'websockets');
        res.check('it opens', await open(page));
        const ids = (await controls(page)).map((c) => c.id);
        const session = ids.filter((id) => /^(stream:|preset:|files:|apps:|set:(video|audio_bit|encoder|framerate|transport))/.test(id));
        res.check('nothing of the session\'s is offered', ids.length > 3 && session.length === 0, session);
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

for (const engine of ENGINES) {
    for (const mode of engine === 'chromium' ? ['websockets', 'webrtc'] : ['websockets']) {
        test(`${engine}-${mode}`, async () => {
            const host = new Host(suiteOf(import.meta.filename));
            try {
                (await cell(host, engine, mode)).finish();
            } finally {
                await host.close();
            }
        });
    }
}

test('viewer', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await viewer(host)).finish();
    } finally {
        await host.close();
    }
});
