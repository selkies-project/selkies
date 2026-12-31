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
// the session's. Opening it asks for no microphone, a chord it does not have
// while it is shut reaches the session alone, and where its module does not
// load the usual dashboard comes up. In a look that leaves the stream in sight
// the keyboard is the session's again once the pointer is over it. The
// interface is one canvas, so a control is found through the interface's own
// agent (`window.__selkiesUiAgent`) and pressed where it is, with the browser's
// own pointer.
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { ENGINES, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { REPO, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { PADS_INIT } from '../lib/pads.ts';
import { WIRE_TAP_JS } from '../lib/page.ts';
import { noisePng } from '../lib/png.ts';
import { rustClose, rustIsOpen, rustOpen, rustReach } from '../lib/rust-interface.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** The assembled web bundle, the only one with the interface's module in it (`scripts/ci/build-web.sh`). */
const WEB = join(REPO, 'dist/web');

/** One control as the interface reports it. */
interface Control { id: string; label: string; rect: [number, number, number, number]; focused: boolean; interactive: boolean }

const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));

/** Everything the interface has on the screen: nothing before it has come, which is after the picture. */
async function controls(page: Page): Promise<Control[]> {
    const told = await ev<{ tree?: { elements: Control[] } }>(page, `JSON.parse(window.__selkiesUiAgent?.('{"cmd":"layout"}') ?? '{}')`);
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

/** Whether `ask` comes true within some seconds. */
async function until(ask: () => Promise<boolean>): Promise<boolean> {
    for (const end = Date.now() + 15_000; Date.now() < end; await sleep(150)) if (await ask()) return true;
    return false;
}

/** Whether a control can be used, or `null` where it is not there. */
const enabled = async (page: Page, id: string): Promise<boolean | null> => (await find(page, id))?.interactive ?? null;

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

/** Whether the page asks the user for a file within some seconds. */
const chosen = (page: Page): Promise<boolean> => page.waitForEvent('filechooser', { timeout: 5000 }).then(() => true, () => false);

async function open(page: Page): Promise<boolean> {
    if (await find(page, 'close_dashboard')) return true;
    await press(page, 'activator');
    return shows(page, 'close_dashboard');
}

/** Counts the page's requests for a microphone or a camera and grants none, and gives it a machine without MIDI devices. */
const ASKED_JS = `window.__asked = 0;
if (window.MediaDevices) MediaDevices.prototype.getUserMedia = () => {
  window.__asked += 1;
  return Promise.reject(new DOMException('refused', 'NotAllowedError'));
};
if ('requestMIDIAccess' in navigator) navigator.requestMIDIAccess = () => Promise.resolve({ inputs: new Map(), outputs: new Map(), onstatechange: null });`;

/** Keeps the settings the core last handed the dashboard. */
const SETTINGS_JS = "window.addEventListener('message', (e) => { if (e.data?.type === 'serverSettings') window.__settings ??= e.data; });";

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
        await ctx.addInitScript({ content: ASKED_JS });
        await ctx.addInitScript({ content: SETTINGS_JS });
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
        res.check('a screen reader is told the way in from the stream', await ev<boolean>(page,
            "document.getElementById(document.getElementById('overlayInput').getAttribute('aria-describedby') ?? '') !== null"));
        await ev(page, 'window.__wireSent.length = 0');
        await page.keyboard.press('Control+Shift+KeyP');
        res.check('Ctrl+Shift+P is the session\'s', await sent(page, 'kd,80') && !(await find(page, 'close_dashboard')));

        res.check('a press on the handle opens it', await open(page));
        await ev(page, 'window.__wireSent.length = 0');
        await page.keyboard.press('ArrowDown');
        await sleep(300);
        res.check('open, a key is the interface\'s', !(await ev<string[]>(page, 'window.__wireSent')).some((text) => /^k[dc],/.test(text)));

        await sleep(500);
        res.check('opening it asks for no microphone', await ev<number>(page, 'window.__asked') === 0);

        res.check('what the server locked is not offered', !(await find(page, 'set:use_cpu')));
        await press(page, 'set:rate_control_mode:cbr');
        await press(page, 'set:video_bitrate', 0.5);
        const rate = Number(await stored(page, 'video_bitrate'));
        res.check('a slider\'s pick is stored', rate > 100, rate);
        res.check('and sent', await sent(page, 'SETTINGS', `"video_bitrate":${rate}`), rate);
        await ev(page, 'window.__wireSent.length = 0');
        await press(page, 'video:refresh');
        res.check('a new picture can be asked for', await sent(page, 'REQUEST_KEYFRAME'));
        await press(page, 'tab:2');
        if (mode === 'websockets') {
            await press(page, 'set:audio_codec:pcm');
            res.check('the sound can be had as it is', await stored(page, 'audio_codec') === 'pcm' && await sent(page, 'SETTINGS', '"audio_codec":"pcm"'));
            await press(page, 'set:audio_codec:opus');
            res.check('and compressed again', await until(async () => await stored(page, 'audio_codec') === 'opus'));
            await press(page, 'set:audio_target_buffer_ms', 0.99);
            const reserve = await stored(page, 'audio_target_buffer_ms');
            res.check('the size of its buffer is stored', Number(reserve) > 10, reserve);
            const packets = '.selkies-ui-words [data-id="set:audio_target_buffer_ms"]';
            res.check('and shown', await until(async () => (await page.locator(packets).getAttribute('aria-valuetext')) === `${reserve} ms`));
            await press(page, 'set:audio_low_latency_hint');
            res.check('the browser can be asked for low latency', await until(async () => await stored(page, 'audio_low_latency_hint') === 'true'));
            const hint = '.selkies-ui-words [data-id="set:audio_low_latency_hint"]';
            res.check('and the switch shows it', await until(async () => (await page.locator(hint).getAttribute('aria-checked')) === 'true'));
        } else {
            res.check('over WebRTC the sound has no other form', await shows(page, 'set:audio_volume') && !(await find(page, 'set:audio_codec:pcm')));
        }
        if (engine === 'chromium') {
            const midi = page.locator('.selkies-ui-words [data-id="tool:stream:midi"]');
            await press(page, 'tool:stream:midi');
            res.check('the MIDI devices can be handed over', await until(async () => await midi.getAttribute('aria-pressed') === 'true')
                && (await stored(page, 'midi_enabled')) === 'true');
            await press(page, 'tool:stream:midi');
            res.check('and taken back', await until(async () => await midi.getAttribute('aria-pressed') === 'false'));
        }
        if (engine === 'webkit') res.check('no switch for MIDI in a browser without it', await shows(page, 'stream:audio') && !(await find(page, 'tool:stream:midi')));
        if (engine === 'chromium') res.check('the speakers can be picked', await shows(page, 'list:audio_output'));
        await press(page, 'list:audio_input');
        res.check('opening the list of microphones does', await until(async () => await ev<number>(page, 'window.__asked') === 1));
        await page.keyboard.press('Escape');
        await shows(page, 'set:audio_input:', true);
        await press(page, 'tab:1');
        await press(page, 'set:hide_on_blur');
        res.check('a switch of the page\'s own is stored', (await stored(page, 'hide_on_blur')) === 'true');
        await press(page, 'set:hide_on_blur');

        await press(page, 'size:width');
        await page.keyboard.type('1234');
        await press(page, 'size:height');
        await page.keyboard.type('700');
        await press(page, 'size:apply');
        res.check('a size typed by hand is stored', (await stored(page, 'manual_width')) === '1234' && (await stored(page, 'manual_height')) === '700');
        res.check('and set', await sent(page, '1234', '700'));
        await press(page, 'list:resolution');
        await press(page, 'set:resolution:auto');

        await press(page, 'tab:4');
        await press(page, 'clipboard:box');
        await page.keyboard.insertText('first line\nsecond');
        await press(page, 'clipboard:send');
        const copied = Buffer.from('first line\nsecond').toString('base64');
        res.check('a text written in the clipboard\'s box goes to the session whole', await sent(page, copied));
        const picked = chosen(page);
        await press(page, 'tool:clipboard:picture');
        res.check('a picture for it can be picked', await picked);
        await press(page, 'set:enable_binary_clipboard');
        res.check('but not where pictures are off', await shows(page, 'tool:clipboard:picture', true));
        await press(page, 'set:enable_binary_clipboard');
        res.check('the paper to cite is linked', await shows(page, 'tool:about:paper'));

        res.check('nothing is said of printing before a document was printed', !(await find(page, 'tool:print:auto')));
        await ev(page, `window.postMessage({ type: 'printDocument', name: 'bill.pdf', size: 4,
            url: URL.createObjectURL(new Blob(['%PDF'], { type: 'application/pdf' })) }, window.location.origin)`);
        res.check('a printed document is listed', await shows(page, 'tool:print:save:0') && await shows(page, 'tool:print:print:0'));
        const bill = page.waitForEvent('download', { timeout: 5000 }).then((file) => file.suggestedFilename(), () => '');
        await press(page, 'tool:print:save:0');
        res.check('and saved', await bill === 'bill.pdf');
        await press(page, 'tool:print:auto');
        res.check('printing each by itself can be turned off', (await stored(page, 'print_auto')) === 'false');

        // What a host that streams its own monitors says, and what it lacks.
        await ev(page, `window.postMessage({ ...window.__settings, payload: { ...window.__settings.payload, server_os: { value: 'windows' },
            second_screen: { value: true }, gamepads_available: { value: false } } }, window.location.origin)`);
        await press(page, 'tab:3');
        res.check('a host without a gamepad driver says so', await shows(page, 'gamepad:unavailable') && !(await find(page, 'gamepad:touch_toggle')));
        await press(page, 'tab:1');
        res.check('a second screen can show the same picture', await shows(page, 'tool:display:duplicate'));
        await ev(page, 'window.postMessage(window.__settings, window.location.origin)');

        // What a screen reader has of it: the same controls as elements, used through them.
        const words = page.locator('.selkies-ui-words');
        const bitrate = words.locator('[data-id="set:video_bitrate"]');
        await press(page, 'tab:0');
        await bitrate.waitFor({ state: 'attached', timeout: 5000 });
        res.check('a slider is an element with its name and value', (await bitrate.getAttribute('aria-label') ?? '') !== ''
            && /\d/.test(await bitrate.getAttribute('aria-valuetext') ?? ''));
        await bitrate.evaluate((element: HTMLInputElement) => {
            element.value = '20';
            element.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await sleep(400);
        const slid = Number(await stored(page, 'video_bitrate'));
        res.check('moving the element moves the setting', slid > 0 && slid !== rate, [rate, slid]);
        await press(page, 'set:video_bitrate', 0.5);
        await words.getByRole('button', { name: /close/i }).first().waitFor({ state: 'attached', timeout: 5000 });
        await page.keyboard.press('Tab');
        await sleep(400);
        const focus = await ev<string | null>(page, "document.activeElement?.closest('.selkies-ui-words') ? document.activeElement.dataset.id : null");
        const ring = (await controls(page)).find((c) => c.focused)?.id;
        res.check('the page\'s focus follows the interface\'s', focus !== null && focus === ring, [focus, ring]);

        await words.locator('[data-id="files:open"]').evaluate((element: HTMLElement) => { element.click(); });
        res.check('the files of the session are listed', await shows(page, 'file:letter.txt') && await shows(page, 'file:inside'));
        const saved = page.waitForEvent('download', { timeout: 5000 }).then((file) => file.suggestedFilename(), () => '');
        await press(page, 'file:letter.txt');
        res.check('a press on a file saves it', await saved === 'letter.txt');
        const uploads = chosen(page);
        await press(page, 'files:upload');
        res.check('and one on the upload asks for files', await uploads);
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

        const say = (payload: Record<string, unknown>): Promise<unknown> => ev(page,
            `window.postMessage(${JSON.stringify({ type: 'fileUpload', payload: { fileName: 'letter.txt', ...payload } })}, location.origin)`);
        const said = page.locator('.selkies-ui-words [data-id="notice:letter.txt"]');
        const notice = (): Promise<string> => said.textContent({ timeout: 5000 }).then((words) => words ?? '', () => '');
        await say({ status: 'progress', progress: 40 });
        res.check('a notice of the page is the interface\'s to draw', /letter\.txt.*40/.test(await notice())
            && await page.locator('[data-sonner-toast]').count() === 0, await notice());
        res.check('and a screen reader is told of it', /letter\.txt/.test(await page.locator('[role="status"]').allTextContents().then((all) => all.join(' '))));
        await say({ status: 'error', message: 'no room' });
        await sleep(300);
        res.check('it changes in its place', /no room/.test(await notice()), await notice());
        await press(page, 'notice:letter.txt:close');
        await sleep(400);
        res.check('and goes when it is closed', await said.count() === 0);
        res.check('with nothing of it left for a screen reader', !/letter\.txt/.test(await page.locator('[role="status"]').allTextContents().then((all) => all.join(' '))));
        // Its time runs while the page is seen, which a download or a chooser may have covered.
        await page.bringToFront();
        await say({ status: 'end' });
        res.check('one that is over is said', /letter\.txt/.test(await notice()));
        await sleep(5000);
        res.check('and goes by itself', await said.count() === 0);

        // As a core tells of them (lib/agents.ts)
        const tell = (state: string, names: string[]): Promise<unknown> => ev(page,
            `window.postMessage(${JSON.stringify({ type: 'agents', state, names })}, location.origin)`);
        const atWork = page.locator('.selkies-ui-words [data-id="notice:agents"]');
        const agents = (): Promise<string> => atWork.textContent({ timeout: 5000 }).then((words) => words ?? '', () => '');
        await tell('working', ['Helper']);
        res.check('an agent at work is named over the picture', /Helper/.test(await agents()), await agents());
        await press(page, 'notice:agents:use');
        res.check('one press pauses it', await sent(page, 'agent,pause'));
        await sleep(600);
        res.check('and the notice stays until the server says so', await atWork.count() === 1);
        await tell('paused', ['Helper']);
        await until(async () => /paused/.test(await agents()));
        await press(page, 'notice:agents:use');
        res.check('one lets it go on', await sent(page, 'agent,resume'));
        await tell('working', ['Helper']);
        await until(async () => /Helper/.test(await agents()));
        await press(page, 'notice:agents:other');
        res.check('and one stops it', await sent(page, 'agent,stop'));
        await tell('none', []);
        res.check('it goes with the agent', await until(async () => await atWork.count() === 0));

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

/** A phone types with the keys its own keyboard lacks, held ones with the next. */
async function phone(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-phone');
    const { url } = await host.start({ label: 'phone', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 430, height: 860 }, hasTouch: true, isMobile: true, locale: 'en-US' });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45, 300)));
        await page.touchscreen.tap(200, 300);
        await shows(page, 'activator');
        const handle = await find(page, 'activator');
        const [x, y, w, h] = handle?.rect ?? [0, 0, 0, 0];
        await page.touchscreen.tap(x + w / 2, y + h / 2);
        res.check('a tap on the handle opens it', await shows(page, 'close_dashboard'));
        const tap = async (id: string): Promise<void> => {
            const [left, top, width, height] = (await find(page, id))?.rect ?? [0, 0, 0, 0];
            await page.touchscreen.tap(left + width / 2, top + height / 2);
        };
        const keyboard = page.locator('.virtual-keyboard-button');
        res.check('nothing of the page lies over it', !(await keyboard.isVisible()));
        res.check('the soft keys are there', await shows(page, 'tool:hold:ControlLeft'));
        // On a graphics card the drawer slides in, and a tap goes where the key was.
        const height = async (): Promise<number | undefined> => (await find(page, 'tool:hold:ControlLeft'))?.rect[1];
        await until(async () => {
            const at = await height();
            await sleep(100);
            return at === await height();
        });
        await tap('tool:hold:ControlLeft');
        res.check('one is held', await sent(page, 'kd,65507'));
        await tap('tool:key:Tab');
        res.check('and the next goes with it', await sent(page, 'kd,65289') && await sent(page, 'ku,65289'));
        await tap('tool:hold:ControlLeft');
        res.check('until it is let go', await sent(page, 'ku,65507'));
        await tap('chord:new');
        await page.keyboard.type('alt+shift+t');
        await page.keyboard.press('Enter');
        res.check('a chord of one\'s own is added', await shows(page, 'tool:chord:Alt+Shift+T'));
        await tap('tool:chord:Alt+Shift+T');
        res.check('and played', await sent(page, 'kd,65513') && await sent(page, 'kd,84') && await sent(page, 'ku,65513'));
        await tap('tool:chord:Alt+Shift+T:remove');
        res.check('and taken away', await shows(page, 'tool:chord:Alt+Shift+T', true));
        await tap('close_dashboard');
        await shows(page, 'close_dashboard', true);
        await sleep(300);
        res.check('shut, the keyboard button is back', await keyboard.isVisible());
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** A laptop with a touch screen: a finger works the interface, and nothing in it changes its size for that. */
async function touched(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-touched');
    const { url } = await host.start({ label: 'touched', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'classic' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1600, height: 900 }, locale: 'en-US' });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45)));
        res.check('its main pointer is a mouse', !(await ev<boolean>(page, "matchMedia('(pointer: coarse)').matches")));
        // The emulation of a touch screen would make it the main pointer.
        const screen = await ctx.newCDPSession(page);
        const tap = async (x: number, y: number): Promise<void> => {
            await screen.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] });
            await sleep(60);
            await screen.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
        };
        res.check('the interface is there', await shows(page, 'activator'));
        const slim = JSON.stringify((await find(page, 'activator'))?.rect);
        await tap(800, 400);
        await sleep(500);
        const handle = (await find(page, 'activator'))?.rect ?? [0, 0, 0, 0];
        res.check('a touch of the stream changes no size', JSON.stringify(handle) === slim, `${slim} ${JSON.stringify(handle)}`);
        const middle = handle[1] + handle[3] / 2;
        await page.mouse.move(handle[0] + 6, middle);
        await page.mouse.click(handle[0] + 6, middle);
        res.check('the mouse opens it', await shows(page, 'classic:menu'));
        await sleep(600);
        const sizes = async (): Promise<string> => JSON.stringify((await controls(page)).filter((c) => /^(classic:|stream:)/.test(c.id)).map((c) => [c.id, c.rect[2], c.rect[3]]));
        const before = await sizes();
        await page.mouse.click(handle[0] + 6, middle);
        res.check('and closes it', await shows(page, 'classic:menu', true));
        await page.mouse.move(800, 400);
        /** Whether what a client's input method composes reaches the session, for which the stream's own input has to have the focus. */
        const composes = async (text: string): Promise<boolean> => {
            await sleep(300);
            await ev(page, 'window.__wireSent.length = 0');
            await screen.send('Input.imeSetComposition', { text, selectionStart: 1, selectionEnd: 1 });
            await screen.send('Input.insertText', { text });
            return sent(page, `kd,${0x1000000 + (text.codePointAt(0) ?? 0)}`);
        };
        res.check('shut, the session is composed for', await composes('\ud55c'));
        await sleep(600);
        // A finger does not hit so slim a bar, and does not have to.
        await tap(30, middle);
        res.check('a finger near the bar opens it', await shows(page, 'classic:menu'));
        await sleep(600);
        const after = await sizes();
        res.check('with everything as large as for the mouse', after === before && before.length > 40, `${before} ${after}`);
        await tap(800, 400);
        res.check('a touch of the stream has it composed for beside the open interface', await composes('\uae00'));
        await ev(page, 'window.__wireSent.length = 0');
        await page.keyboard.press('b');
        res.check('and typed for', await sent(page, 'kd,98'));
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The drawer of Classic lies beside the stream as the dashboard's does: whoever opens it goes on in the session, and what began there ends there. */
async function drawer(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-drawer');
    const picture = noisePng(83, 40, 7);
    const { url } = await host.start({ label: 'drawer', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'classic', SELKIES_USE_CPU: 'true' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, locale: 'en-US' });
        await ctx.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: url });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45)));
        res.check('the interface is there', await shows(page, 'activator'));
        const screen = await ctx.newCDPSession(page);
        const tap = async (x: number, y: number): Promise<void> => {
            await screen.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] });
            await sleep(60);
            await screen.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
            await sleep(300);
        };
        const middle = async (id: string): Promise<[number, number]> => {
            const [x, y, w, h] = (await find(page, id))?.rect ?? [0, 0, 0, 0];
            return [x + w / 2, y + h / 2];
        };
        const opened = (gone = false): Promise<boolean> => shows(page, 'classic:menu', gone);
        const clear = (): Promise<unknown> => ev(page, 'window.__wireSent.length = 0');
        /** Whether a key, and what an input method composes, reach the session: the latter takes the focus on the stream's own input. */
        const typed = async (): Promise<boolean> => {
            await sleep(300);
            const composes = await ev<string>(page, 'document.activeElement.id') === 'overlayInput';
            await clear();
            await page.keyboard.press('q');
            await sleep(300);
            return composes && (await ev<string[]>(page, 'window.__wireSent')).includes('kd,113');
        };
        await page.mouse.click(900, 500);
        // Firefox marks every copy of a private window as password managers do theirs.
        const marked = await host.ownClipboard(null, { 'image/png': picture, 'x-kde-passwordManagerHint': 'secret' });
        res.check('a picture marked secret is copied out of the session', await until(() => ev(page, `navigator.clipboard.read().then(async ([item]) =>
            item.types.includes('image/png') && (await createImageBitmap(await item.getType('image/png'))).width === 83, () => false)`)));
        await marked.release();
        const handle = await middle('activator');
        await page.mouse.click(...handle);
        res.check('the mouse opens it', await opened());
        res.check('and the session has the keyboard, the pointer still on the handle', await typed());
        await press(page, 'section:video:head');
        res.check('a control pressed takes it', !(await typed()));
        await page.mouse.click(...await middle('activator'));
        res.check('shut from there', await opened(true));
        res.check('it is the session\'s', await typed());
        await tap(...handle);
        res.check('a finger opens it', await opened());
        res.check('and leaves the keyboard as well', await typed());

        await page.mouse.move(800, 400);
        await page.mouse.down();
        await page.mouse.move(500, 380, { steps: 3 });
        await page.mouse.move(120, 300, { steps: 3 });
        const held = await until(async () => (await host.buttonsHeld()).length > 0);
        await page.mouse.up();
        res.check('a drag of the session\'s let go over the drawer is let go there', held && await until(async () => (await host.buttonsHeld()).length === 0), await host.buttonsHeld());

        const soft = await middle('tool:hold:ControlLeft');
        await clear();
        await tap(...soft);
        await page.keyboard.press('c');
        await tap(...soft);
        await sleep(300);
        const keys = (await ev<string[]>(page, 'window.__wireSent')).filter((text) => /^k[du],/.test(text)).join(' ');
        res.check('a key goes with the soft Control', keys === 'kd,65507 kd,99 ku,99 ku,65507', keys);

        await press(page, 'classic:soft_keys_more');
        res.check('a chord of one\'s own is written', await press(page, 'chord:new'));
        await page.keyboard.type('Alt+Shift+T');
        // The Enter of an input method, as Safari sends it once the composition is over.
        const enter = { key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 229 };
        await screen.send('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...enter });
        await screen.send('Input.dispatchKeyEvent', { type: 'keyUp', ...enter });
        await sleep(700);
        res.check('the Enter that ends a composition does not add it', await find(page, 'tool:chord:Alt+Shift+T') === undefined);
        await page.keyboard.press('Enter');
        res.check('the next one does', await shows(page, 'tool:chord:Alt+Shift+T'));
        await page.mouse.click(900, 500);
        await screen.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: handle[0], y: handle[1] }] });
        await screen.send('Input.dispatchTouchEvent', { type: 'touchCancel', touchPoints: [] });
        await sleep(700);
        // It is open here: a press would have shut it.
        res.check('a touch of the handle the system takes back is none', await opened());

        await page.keyboard.press('Control+Alt+Shift+M');
        res.check('the chord with Alt leads the keyboard in', !(await typed()) && await opened());
        await page.keyboard.press('Control+Alt+Shift+M');
        res.check('and back, the drawer open', await typed() && await opened());
        await page.keyboard.press('Control+Shift+F');
        res.check('fullscreen shuts it', await opened(true) && await typed());
        await ev(page, 'document.exitFullscreen()');
        await sleep(800);
        await page.keyboard.press('Control+Shift+M');
        res.check('the chord alone opens it', await opened());
        res.check('and leaves the keyboard', await typed());
        await page.mouse.move(...await middle('activator'));
        await page.keyboard.press('Control+Shift+X');
        res.check('gaming mode shuts it', await opened(true));
        res.check('and has the pointer', await until(() => ev(page, 'document.pointerLockElement !== null')));
        await clear();
        await page.mouse.down();
        await page.mouse.up();
        res.check('whose presses are the game\'s wherever it was locked', await until(async () => (await ev<string[]>(page, 'window.__wireSent')).some((text) => /^m2,[^,]*,[^,]*,1,/.test(text))));
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** What a screen reader is told of a control: its state, or a slider's value. */
const told = (page: Page, id: string): Promise<string | null> => ev(page, `(() => {
  const held = document.querySelector('.selkies-ui-words [data-id="${id}"]');
  return held && ['aria-valuetext', 'aria-pressed', 'aria-checked'].map((name) => held.getAttribute(name)).find((value) => value !== null) || null;
})()`);

/** The interface shows what the page does and has, not what was last pressed, and keeps it where the dashboard finds it. */
async function truth(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-truth');
    const { url } = await host.start({ label: 'truth', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'classic' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1000, height: 1400 }, locale: 'en-US', colorScheme: 'dark' });
        // Refused after a while, as by a user who reads the question; and a browser that knows no screens.
        await ctx.addInitScript({ content: `MediaDevices.prototype.getUserMedia = () => new Promise((_, refuse) => {
          setTimeout(() => { refuse(new DOMException('refused', 'NotAllowedError')); }, 300);
        });
        delete window.getScreenDetails;
        window.__frames = 0;
        const frame = window.requestAnimationFrame.bind(window);
        window.requestAnimationFrame = (run) => frame((now) => { window.__frames += 1; run(now); });` });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45)));
        await sleep(1500);
        const handle = (await find(page, 'activator'))?.rect ?? [0, 0, 0, 0];
        const turn = async (): Promise<void> => {
            await page.mouse.click(handle[0] + 6, handle[1] + handle[3] / 2);
            await sleep(700);
        };
        await turn();
        res.check('it opens', await shows(page, 'classic:menu'));

        // Over the interface, which then has the keyboard as well.
        await page.mouse.move(150, 1350);
        await page.mouse.wheel(0, 0);
        await sleep(1500);
        const before = await ev<number>(page, 'window.__frames');
        await sleep(3000);
        const frames = await ev<number>(page, 'window.__frames') - before;
        res.check('open and at rest it does not draw frame after frame', frames < 40, frames);

        for (const id of ['stream:microphone', 'stream:webcam']) {
            const was = await told(page, id);
            await press(page, id);
            await sleep(1200);
            res.check(`${id} is off as the browser refused it`, was === 'false' && await told(page, id) === 'false', `${was} ${await told(page, id)}`);
        }

        await press(page, 'section:screen:head');
        const preedit = page.locator('[data-id="set:ime_preedit"]');
        await press(page, 'set:ime_preedit');
        res.check('a switch whose setting is a word shows what was picked', await until(async () => (await preedit.getAttribute('aria-checked')) === 'true')
            && (await stored(page, 'ime_preedit')) === 'page', [await preedit.getAttribute('aria-checked'), await stored(page, 'ime_preedit')]);
        await press(page, 'set:ime_preedit');
        await press(page, 'section:screen:head');

        /** The ground of a section's head, which tells the light look from the dark one. */
        const ground = async (): Promise<string> => JSON.stringify(await ev(page, `JSON.parse(window.__selkiesUiAgent('{"cmd":"layout"}')).tree.elements.find(({ id }) => id === 'section:video:head').bg`));
        const dark = await ground();
        await press(page, 'classic:menu');
        await press(page, 'theme:toggle');
        if (!(await find(page, 'classic:translucency'))) await press(page, 'classic:menu');
        await press(page, 'classic:translucency');
        await sleep(500);
        await page.mouse.click(700, 300);
        await sleep(500);
        const light = await ground();
        await page.setViewportSize({ width: 1040, height: 1400 });
        await sleep(700);
        res.check('the theme that was picked stays as the window changes', light !== dark && await ground() === light, `${dark} ${light} ${await ground()}`);
        res.check('how see-through it is, is kept as the dashboard keeps it', /^[1-3]$/.test(await stored(page, 'bar_translucency') ?? ''), await stored(page, 'bar_translucency'));

        await press(page, 'section:screen:head');
        await sleep(600);
        for (const again of ['', ' again']) {
            await press(page, 'display2:open_picker');
            res.check(`another screen${again}: it asks for the side`, await shows(page, 'display2:launch:right'));
            await press(page, 'modal:close');
            await shows(page, 'modal:close', true);
        }
        await press(page, 'section:screen:head');
        await sleep(600);

        await ev(page, `window.postMessage({ type: 'mediaPlayer', players: [], player: {
          id: 'p', name: 'P', state: 'playing', title: 'T', artist: 'A', album: '', artwork: '', canNext: true, canPrevious: true, canSeek: true,
          shuffle: null, repeat: null, volume: 0.5, rate: 1, length: 200, position: 10, at: performance.now(),
        } }, location.origin)`);
        await press(page, 'section:media:head');
        await sleep(1000);
        const at = await told(page, 'slider:media_seek');
        res.check('the position of a track goes on', at !== null && await until(async () => await told(page, 'slider:media_seek') !== at), at);
        await press(page, 'section:media:head');
        await sleep(600);

        await press(page, 'section:stats:head');
        await sleep(600);
        await press(page, 'classic:stats_strip');
        await sleep(300);
        res.check('the figures over the stream are kept as the dashboard keeps them', await stored(page, 'stats_strip') === 'true');

        /** Has the page take its tab for one that is not seen. */
        const hide = (hidden: boolean): Promise<void> => ev(page, `(() => {
          Object.defineProperty(document, 'hidden', { configurable: true, get: () => ${hidden} });
          document.dispatchEvent(new Event('visibilitychange'));
        })()`);
        const note = 'notice:held.txt:close';
        await hide(true);
        await ev(page, "window.postMessage({ type: 'fileUpload', payload: { status: 'end', fileName: 'held.txt' } }, location.origin)");
        await sleep(5500);
        await hide(false);
        res.check('a notice waits for the tab to be seen', await shows(page, note));
        res.check('and has its time from then on', await until(async () => await find(page, note) === undefined));

        // As a page of the dashboard left them.
        await ev(page, `Object.keys(localStorage).filter((key) => key.endsWith('_stats_strip')).forEach((key) => { localStorage.setItem(key, 'false'); })`);
        await page.reload({ waitUntil: 'load' });
        await waitWsVideo(page, 45);
        res.check('the interface is there again', await shows(page, 'activator'));
        res.check('without the figures the dashboard was told to leave out', !(await controls(page)).some(({ id }) => id.startsWith('cstrip:')));
        await page.keyboard.press('Control+Shift+X');
        res.check('its handle goes with gaming mode', await shows(page, 'activator', true));
        await ev(page, 'document.exitFullscreen().catch(() => {})');
        res.check('and is there after it', await shows(page, 'activator'));
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** Beside a look that leaves the stream in sight the keyboard goes where the pointer does, but for a field that is written in. */
async function beside(host: Host, engine: Engine): Promise<Checks> {
    const res = new Checks(`rust-interface-beside-${engine}`);
    const { url } = await host.start({ label: `beside-${engine}`, mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'pulse' } });
    const browser = await launchBrowser(engine);
    try {
        const ctx = await browser.newContext({ viewport: { width: 1600, height: 900 }, locale: 'en-US' });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await video(page, 'websockets')));
        /** Whether a key that is pressed now reaches the session. */
        const typed = async (key: string): Promise<boolean> => {
            await sleep(300);
            await ev(page, 'window.__wireSent.length = 0');
            await page.keyboard.press(key);
            await sleep(500);
            return (await ev<string[]>(page, 'window.__wireSent')).some((text) => /^k[dc],/.test(text));
        };
        res.check('a press on the handle opens it', await open(page));
        await press(page, 'tab:3');
        res.check('pressed, it has the keyboard', !(await typed('q')));
        await page.mouse.move(700, 450);
        res.check('the pointer over the stream, the session has it', await typed('q'));
        res.check('and the interface stays open', await find(page, 'close_dashboard') !== undefined);
        await press(page, 'tab:1');
        res.check('a list is opened', await press(page, 'list:resolution') && await shows(page, 'set:resolution:auto'));
        await page.mouse.move(700, 450);
        await page.mouse.click(700, 450);
        res.check('a press beside it closes it', await shows(page, 'set:resolution:auto', true) && await find(page, 'close_dashboard') !== undefined);
        await page.mouse.move(720, 460);
        res.check('and the session has the keyboard', await typed('q'));
        await press(page, 'tab:4');
        res.check('a field is pressed', await press(page, 'clipboard:box'));
        await page.mouse.move(700, 450);
        res.check('a field keeps it', !(await typed('q')));
        await ev(page, 'window.__wireSent = []');
        await page.mouse.click(700, 450);
        res.check('and sends what was written in it as it is left', await sent(page, Buffer.from('q').toString('base64')));
        res.check('until a press on the stream', await typed('q'));
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The ways in and out by key, and a dialog of the page's own over a look that has the whole window. */
async function ways(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-ways');
    const browser = await launchBrowser('chromium');
    try {
        for (const look of ['classic', 'tactile']) {
            const { url } = await host.start({ label: `ways-${look}`, mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: look } });
            const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
            await ctx.addInitScript({ content: WIRE_TAP_JS });
            await ctx.addInitScript({ content: PADS_INIT });
            const page = await ctx.newPage();
            await page.goto(`${url}/`, { waitUntil: 'load' });
            await waitWsVideo(page, 45);
            await shows(page, 'activator');
            const at = (): Promise<string> => ev(page, 'document.activeElement?.id ?? ""');
            /** The keys that reach the session while `act` runs. */
            const typed = async (...presses: string[]): Promise<string> => {
                await ev(page, 'window.__wireSent = []');
                for (const key of presses) await page.keyboard.press(key);
                await sleep(500);
                return (await ev<string[]>(page, 'window.__wireSent')).filter((text) => text.startsWith('kd,')).join(' ');
            };
            const opened = (): Promise<boolean> => shows(page, 'close_dashboard').then(async (there) => there || await find(page, 'classic:menu') !== undefined);
            await ev(page, "document.getElementById('overlayInput').focus()");
            await page.keyboard.press('Control+Alt+Shift+M');
            res.check(`${look}: the hotkey with Alt opens it`, await opened());
            res.check(`${look}: and leads the keyboard in, which the session does not have then`, await typed('Tab', 'Tab') === '' && await at() !== 'overlayInput');
            await page.keyboard.press('Control+Alt+Shift+M');
            const back = await typed('a');
            res.check(`${look}: pressed again it gives it back`, back === 'kd,97', back);
            // Whatever shuts it, what was typed in the clipboard's box is sent.
            await ev(page, "window.__texts = []; window.addEventListener('message', (e) => { if (e.data?.type === 'clipboardUpdateFromUI') window.__texts.push(e.data.text); })");
            for (const key of ['Escape', 'Control+Shift+M']) {
                const box = await rustReach(page, 'clipboard:box');
                await box?.fill(`typed before ${key}`);
                await page.keyboard.press(key);
                await sleep(600);
                const texts = await ev<string[]>(page, 'window.__texts');
                res.check(`${look}: ${key} sends what was typed in the clipboard's box`, texts.at(-1) === `typed before ${key}`, texts);
            }
            // An application of the session asks for a file while the interface is open.
            await ev(page, "window.__answers = []; window.addEventListener('message', (e) => { if (e.data?.type === 'fileDialogAnswer') window.__answers.push(e.data.action); })");
            const ask = (id: string): Promise<void> => ev(page, `window.postMessage({ type: 'fileDialog', request: { id: '${id}', mode: 'open', title: 'Open', accept_label: 'Open', name: '', multiple: false, directory: false, accept: [] } }, window.location.origin)`);
            const dialog = page.locator('[data-slot="dialog-content"]');
            await rustOpen(page);
            await ask('clicked');
            await dialog.waitFor({ timeout: 5000 });
            await sleep(400);
            const button = await dialog.locator('button:has-text("Cancel")').boundingBox();
            if (button) await page.mouse.click(button.x + button.width / 2, button.y + button.height / 2);
            res.check(`${look}: the page's dialog over it takes the pointer`, await until(async () => (await ev<string[]>(page, 'window.__answers')).join() === 'cancel'), await ev(page, 'window.__answers'));
            await ask('escaped');
            await dialog.waitFor({ timeout: 5000 });
            await sleep(400);
            res.check(`${look}: and the keyboard, Escape for one`, await typed('Escape') === '' && await until(async () => (await ev<string[]>(page, 'window.__answers')).length === 2));
            res.check(`${look}: and the interface stays open under it`, await rustIsOpen(page));
            await rustClose(page);
            // A pad has the interface from its Guide on, and the session has it at rest until it is given back.
            await ev(page, "(() => { const e = new Event('gamepadconnected'); e.gamepad = window.__pads[0]; window.dispatchEvent(e); })()");
            await sleep(500);
            const pushed = async (pad: number, button: number): Promise<string> => {
                await ev(page, 'window.__wireSent = []');
                for (const value of [1, 0]) {
                    await ev(page, `window.__padPress(${pad}, ${button}, ${value})`);
                    await sleep(150);
                }
                return (await ev<string[]>(page, 'window.__wireSent')).filter((text) => text.startsWith('js,b,')).join(' ');
            };
            const focus = (): Promise<string> => ev(page, 'document.activeElement?.dataset?.id ?? ""');
            await pushed(0, 0);
            await pushed(0, 16);
            res.check(`${look}: a pad's Guide opens it`, await rustIsOpen(page));
            const [down, from, further, to] = [await pushed(0, 13), await focus(), await pushed(0, 13), await focus()];
            res.check(`${look}: the pad walks it, and presses nothing in the session`, down + further === '' && from !== to, [down, further, from, to]);
            const second = await pushed(1, 0);
            res.check(`${look}: where another pad plays on`, /js,b,\d,0,1 js,b,\d,0,0/.test(second) && await focus() === to, [second, await focus()]);
            await pushed(0, 16);
            const again = await pushed(0, 0);
            res.check(`${look}: shut, the pad is the session's again`, !(await rustIsOpen(page)) && /js,b,\d,0,1 js,b,\d,0,0/.test(again), again);
            // A notice shut by key gives the keyboard back to the stream, not to the page.
            await ev(page, "window.postMessage({ type: 'fileUpload', payload: { status: 'error', fileName: 'one.txt', message: 'full' } }, window.location.origin)");
            const close = page.locator('.selkies-ui-words [data-id="notice:one.txt:close"]');
            await close.waitFor({ timeout: 5000 });
            await close.focus();
            res.check(`${look}: a notice's button takes Enter`, await typed('Enter') === '' && await close.count() === 0);
            res.check(`${look}: and the stream has the keyboard after it`, await at() === 'overlayInput', await at());
            await ctx.close();
            await host.stop();
        }
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** Without its module the page has the usual dashboard, and says so. */
async function missing(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-missing');
    const { url } = await host.start({ label: 'missing', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true' } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
        await ctx.route('**/selkies_ui_wasm.wasm', (route) => route.fulfill({ status: 404 }));
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        await video(page, 'websockets');
        res.check('the usual dashboard is there', await until(async () => await page.locator('.edge-button, .toolbar, .sidebar').count() > 0));
        res.check('and nothing of the interface', await page.locator('#selkies-rust-ui-canvas').count() === 0);
        res.check('the user is told', await until(async () => await page.getByText('did not load').count() > 0));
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
        await shows(page, 'activator');
        await sleep(500);
        // A viewer's stream takes no key, so Tab leaves it.
        const walked = async (): Promise<string> => {
            await page.keyboard.press('Tab');
            await sleep(300);
            return ev(page, "document.activeElement?.dataset?.id ?? ''");
        };
        const reached = await walked() || await walked() || await walked();
        const ring = await ev<boolean>(page, `(() => {
            const handle = document.activeElement.getBoundingClientRect();
            return [...document.querySelectorAll('#dashboard-root div')].some((el) => {
                const [r, style] = [el.getBoundingClientRect(), getComputedStyle(el)];
                return style.outlineStyle === 'solid' && r.width > 0 && Math.abs(r.x - handle.x) < 2 && Math.abs(r.y - handle.y) < 2;
            });
        })()`);
        res.check('which shows that it has the focus', ring);
        await page.keyboard.press('Enter');
        res.check('Tab finds its handle, and Enter opens it', reached === 'activator' && await shows(page, 'close_dashboard'), reached);
        const inside = [await walked(), await walked()];
        res.check('where Tab goes on', inside.every((id) => id !== '' && id !== 'activator') && inside[0] !== inside[1], inside);
        await page.keyboard.press('Escape');
        res.check('Escape shuts it', await shows(page, 'close_dashboard', true));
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

/** The interface opens every display the server allows, each a page of its own, and then says why there is no other. */
async function displays(host: Host, most: number): Promise<Checks> {
    const res = new Checks(`rust-interface-displays-${most}`);
    const { url } = await host.start({ label: `displays-${most}`, mode: 'websockets', env: {
        SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'tactile', SELKIES_MAX_DISPLAYS: String(most),
    } });
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
        await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('the primary streams', Boolean(await video(page, 'websockets')));
        const add = 'display2:open_picker';
        const pages: Page[] = [];
        for (const [at, side] of (['right', 'down', 'left'] as const).slice(0, most - 1).entries()) {
            await page.bringToFront();
            await open(page);
            await press(page, 'tab:1');
            res.check(`${at + 1} open: another can be added`, await until(async () => await enabled(page, add) === true));
            const opening = ctx.waitForEvent('page', { timeout: 15_000 }).catch(() => null);
            await press(page, add);
            await press(page, `display2:launch:${side}`);
            const added = await opening;
            res.check(`display${at + 2} opens`, added !== null);
            if (!added) break;
            pages.push(added);
            res.check(`display${at + 2} streams`, Boolean(await video(added, 'websockets')));
            const beside = (): Promise<number> => ev(added, 'window.webrtcInput?._layout?.rects.length ?? 1');
            res.check(`and stands among ${at + 2}`, await until(async () => await beside() === at + 2), await beside());
        }
        await page.bringToFront();
        await open(page);
        await press(page, 'tab:1');
        res.check(`${most} open: no other can be added`, await until(async () => await enabled(page, add) === false));
        const last = pages.at(-1);
        if (last) {
            await last.bringToFront();
            res.check('the last one has the interface', await open(last));
            await press(last, 'tab:1');
            res.check('and adds none itself', !(await find(last, add)));
            await last.close();
            await page.bringToFront();
            res.check('as it is shut, another can be added again', await until(async () => await enabled(page, add) === true));
        }
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** What the interface is drawn on at a screen's scale: a pixel for each of the screen's, solid under a system's high contrast, and with a graphics card again after its context was lost. */
async function crisp(host: Host): Promise<Checks> {
    const res = new Checks('rust-interface-crisp');
    const { url } = await host.start({ label: 'crisp', mode: 'websockets', env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true' } });
    const browser = await launchBrowser('chromium');
    try {
        // At 1.5 a window as wide as this ends within a pixel.
        const ctx = await browser.newContext({ viewport: { width: 1001, height: 701 }, deviceScaleFactor: 1.5, locale: 'en-US' });
        await ctx.addInitScript({ content: `(() => {
          window.__clears = 0;
          const clear = WebGL2RenderingContext.prototype.clear;
          WebGL2RenderingContext.prototype.clear = function (...a) { window.__clears += 1; return clear.apply(this, a); };
        })()` });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45)));
        res.check('it opens', await open(page));
        const [width, height, across, down] = await ev<[number, number, number, number]>(page, `(() => {
          const canvas = document.getElementById('selkies-rust-ui-canvas');
          const box = canvas.getBoundingClientRect();
          return [canvas.width, canvas.height, box.width * devicePixelRatio, box.height * devicePixelRatio];
        })()`);
        res.check('it has a pixel for each of the screen\'s', width > 1500 && height > 1050
            && Math.abs(width - across) < 0.05 && Math.abs(height - down) < 0.05, [width, height, across, down]);
        /** How much of it is glass, or null where a graphics card draws it, whose picture is gone once it shows. */
        const glass = (): Promise<number | null> => ev(page, `(() => {
          const canvas = document.getElementById('selkies-rust-ui-canvas');
          const seen = canvas.getContext('2d')?.getImageData(0, 0, canvas.width, canvas.height).data;
          return seen ? seen.reduce((sum, alpha, i) => sum + (i % 4 === 3 && alpha > 150 && alpha < 250 ? 1 : 0), 0) : null;
        })()`);
        const usual = await glass();
        await page.emulateMedia({ forcedColors: 'active' });
        await sleep(500);
        const plain = await glass();
        res.check('it is solid under a system\'s high contrast', usual === null || (usual > 50_000 && plain !== null && plain < usual / 5), [usual, plain]);
        await page.emulateMedia({ forcedColors: null });
        const lost = await ev<boolean>(page, `(() => {
          const gl = document.getElementById('selkies-rust-ui-canvas').getContext('webgl2');
          window.__loss = gl?.getExtension('WEBGL_lose_context');
          window.__loss?.loseContext();
          return Boolean(gl);
        })()`);
        if (lost) {
            await sleep(500);
            await ev(page, 'void (window.__clears = 0, window.__loss.restoreContext())');
            res.check('it is drawn again after a loss', await until(() => ev<boolean>(page, 'window.__clears > 0')));
            res.check('and a press still opens a panel', await press(page, 'close_dashboard') && await shows(page, 'close_dashboard', true));
        }
        await ctx.close();
    } finally {
        await browser.close();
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

test('phone', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await phone(host)).finish();
    } finally {
        await host.close();
    }
});

test('truth', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await truth(host)).finish();
    } finally {
        await host.close();
    }
});

test('crisp', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await crisp(host)).finish();
    } finally {
        await host.close();
    }
});

test('touched', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await touched(host)).finish();
    } finally {
        await host.close();
    }
});

test('drawer', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await drawer(host)).finish();
    } finally {
        await host.close();
    }
});

for (const most of [2, 4]) {
    test(`displays-${most}`, async () => {
        const host = new Host(suiteOf(import.meta.filename));
        try {
            (await displays(host, most)).finish();
        } finally {
            await host.close();
        }
    });
}

for (const engine of ENGINES) {
    test(`beside-${engine}`, async () => {
        const host = new Host(suiteOf(import.meta.filename));
        try {
            (await beside(host, engine)).finish();
        } finally {
            await host.close();
        }
    });
}

test('ways', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await ways(host)).finish();
    } finally {
        await host.close();
    }
});

test('missing', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await missing(host)).finish();
    } finally {
        await host.close();
    }
});

test('viewer', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await viewer(host)).finish();
    } finally {
        await host.close();
    }
});
