/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The dashboard of a host with monitors of its own (`tests/lib/monitors.ts`
// stands in for one): the grid of all displays, the settings shown for the
// display a page went to, the windows it opens for others, the display
// manager's links and answers, and what the dashboard does with files copied
// in the session.
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, launchChromium, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { control, named, sidebarOpen, sidebarSection, sliderShown } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { isRust, rustControl } from '../lib/rust-interface.ts';
import { standInMonitors } from '../lib/monitors.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

declare global {
    interface Window {
        /** The `SETTINGS` the page sent, and whether the host leaves a page's going to another display unanswered. */
        __switches: { sent: Record<string, unknown>[]; silent: boolean };
    }
}

/**
 * What a host with monitors says on the page's own socket as the page goes
 * from one to another, which the server behind it, of a Linux session, does
 * not: the core publishes the socket as `selkiesTransport` before it binds its
 * handlers, so it is said there. The session itself stays on the primary.
 */
const SWITCHING_JS = `(() => {
  const host = window.__switches = { sent: [], silent: false };
  let transport;
  Object.defineProperty(window, 'selkiesTransport', { configurable: true, get: () => transport, set: (socket) => {
    transport = socket;
    if (!socket) return;
    let take = null, last = null, current = null;
    const settings = () => JSON.stringify({ ...last, displayId: current ?? 'primary', settings: { ...last.settings, server_os: { value: 'windows' }, second_screen: { value: true } } });
    Object.defineProperty(socket, 'onmessage', { configurable: true, get: () => take, set: (handler) => {
      take = handler && ((event) => {
        if (typeof event.data !== 'string' || !event.data.startsWith('{') || !event.data.includes('"server_settings"')) return handler(event);
        last = JSON.parse(event.data);
        return handler({ data: settings(), at: event.at });
      });
    } });
    const send = socket.send.bind(socket);
    socket.send = (message) => {
      if (typeof message !== 'string' || !message.startsWith('SETTINGS,')) return send(message);
      const asked = JSON.parse(message.slice(9));
      host.sent.push(asked);
      if (!asked.displayId) return send(message);
      const went = current !== null && asked.displayId !== current;
      current = asked.displayId;
      if (went && !host.silent) setTimeout(() => { take({ data: settings() }); setTimeout(() => take({ data: 'DISPLAY_SWITCHED ' + current }), 200); }, 50);
      return send('SETTINGS,' + JSON.stringify({ ...asked, displayId: 'primary' }));
    };
  } });
})()`;

/** Text the page evaluates to. */
const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));

/** A page and what closes it with its browser and server. */
interface Opened {
    browser: Browser;
    context: BrowserContext;
    page: Page;
    url: string;
}

/** What `open` takes beside the host. */
interface OpenOptions {
    label: string;
    mode?: string;
    layout?: string;
    engine?: Engine;
    env?: Record<string, string>;
    args?: readonly string[];
    /** The origin the page opens under, in place of the server's, which then takes no socket of its. */
    origin?: (url: string) => string;
    /** A script more ahead of the page's own. */
    script?: string;
}

/** Opens the page of a host with three monitors on a server of `layout`, streaming. */
async function open(host: Host, { label, mode = 'websockets', layout = 'default', engine = 'chromium', env = {}, args = [], origin, script = '' }: OpenOptions): Promise<Opened> {
    const { url } = await host.start({ label, mode, env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: layout, SELKIES_ENABLE_SHARING: 'true', ...env } });
    const browser = engine === 'chromium' ? await launchChromium(args) : await launchBrowser(engine);
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 }, acceptDownloads: true });
    await context.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';\n${script}` });
    await standInMonitors(context);
    const page = await context.newPage();
    await page.goto(`${origin ? origin(url) : url}/monitors.html`, { waitUntil: 'load' });
    if (origin) await say(page);
    else if (mode === 'webrtc') await waitWrVideo(page, 45);
    else await waitWsVideo(page, 30);
    await page.locator('.display-switch-trigger, .edge-button, [data-id="activator"]').first().waitFor({ state: 'attached', timeout: 20_000 });
    await sleep(500);
    return { browser, context, page, url };
}

/** Hands the dashboard the settings of a host with this many monitors, past the stand-in's count. */
const say = (page: Page, count = 3): Promise<void> => within(page.evaluate((value) => {
    window.dispatchEvent(new MessageEvent('message', { origin: location.origin, source: window,
        data: { type: 'serverSettings', payload: { server_os: { value: 'windows' }, second_screen: { value: true }, display_count: { value }, ui_show_sidebar: { value: true } } } }));
}, count));

/** Opens the sidebar's display switcher and presses the entry of this text. */
async function pickDisplay(page: Page, text: string): Promise<void> {
    await sidebarOpen(page);
    if (await isRust(page)) {
        await rustControl(page, 'classic:displays').click();
        const number = /\d/.exec(text)?.[0];
        await (number ? rustControl(page, `tool:display:${number === '1' ? 'primary' : `display${number}`}`) : rustControl(page, `tool:display:${text === 'grid' ? 'grid' : 'manager'}`)).click();
        await sleep(700);
        return;
    }
    await page.locator('.display-switch-trigger').click();
    await page.locator(`.display-switcher-menu .display-switcher-item:has-text("${text}")`).first().click();
    await sleep(700);
}

/** What the switcher says is shown. */
const shownDisplay = async (page: Page): Promise<string> => ((await isRust(page))
    ? (await rustControl(page, 'classic:displays').getAttribute('aria-label')) ?? '' : page.locator('.display-switch-trigger').innerText());

/** How the page stands with the grid: whether it is up, and how much of the window the stream's picture box takes. */
const gridState = (page: Page): Promise<{ up: boolean; marked: boolean; wide: boolean; taps: boolean }> => ev(page, `(() => {
    const overlay = document.getElementById('overlayInput');
    return { up: !!document.querySelector('.display-grid'), marked: document.documentElement.dataset.displayGrid === 'true',
        wide: overlay.getBoundingClientRect().width > innerWidth * 0.9, taps: getComputedStyle(overlay).pointerEvents !== 'none' };
})()`);

/** The grid of all displays: its cells lead out of it, the first one too, and it goes with the monitors. */
async function gridBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-grid');
    const { browser, page } = await open(host, { label: 'monitors-grid' });
    try {
        await pickDisplay(page, 'grid');
        const up = await gridState(page);
        const cells = await page.locator('.display-grid-cell').count();
        res.check('the grid comes up over the stream, a cell for each display', up.up && !up.wide && cells === 3, [up, cells]);
        await page.locator('.display-grid-cell > button').first().click();
        await sleep(500);
        const left = await gridState(page);
        res.check('a press on the first display leaves it on that one', !left.up && !left.marked && left.wide && left.taps, left);
        if (!left.up) await pickDisplay(page, 'grid');
        const again = await gridState(page);
        await say(page, 1);
        await sleep(800);
        const lone = await gridState(page);
        res.check('a host left with one monitor has the stream fill the page again', again.up && !lone.up && !lone.marked && lone.wide && lone.taps, [again, lone]);
        await say(page, 3);
        await sleep(500);
        const back = await gridState(page);
        res.check('and stays so as its monitors come back', !back.up && !back.marked, back);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The settings panels show what is picked for the display the page streams, as it goes from one to another. */
async function settingsBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-settings');
    const picks = { framerate: '30', framerate_display2: '120', manual_width: '1280', manual_height: '720' };
    const stored = `{ const app = (location.origin + location.pathname).replace(/[^a-zA-Z0-9._-]/g, '_');
        for (const [name, value] of Object.entries(${JSON.stringify(picks)})) localStorage.setItem(app + '_' + name, value); }`;
    const { browser, page } = await open(host, { label: 'monitors-settings', script: `${stored}\n${SWITCHING_JS}` });
    const shown = async (): Promise<string[]> => {
        await sidebarSection(page, 'Screen');
        await sidebarSection(page, 'Video');
        return [(await sliderShown(page, '#framerateSlider')) ?? '', await (await control(page, '#manualWidthInput')).inputValue(), await (await control(page, '#manualHeightInput')).inputValue()];
    };
    const current = (): Promise<string> => shownDisplay(page);
    try {
        const first = await shown();
        await pickDisplay(page, 'Display 2');
        await sleep(1000);
        const second = await shown();
        await pickDisplay(page, 'Display 1');
        await sleep(1000);
        const again = await shown();
        const asked = (await page.evaluate(() => window.__switches.sent)).map(({ displayId, framerate }) => `${String(displayId)} ${String(framerate)}`);
        res.check('they show the picks of the display it opened on', first[0].includes('30') && first[1] === '1280' && first[2] === '720', first);
        res.check('and those of the one it went to', second[0].includes('120') && second[1] === '' && second[2] === '', second);
        res.check('which the host is asked for', asked.includes('display2 120') && !asked.includes('display2 30'), asked);
        res.check('and coming back takes nothing over', again.join() === first.join() && asked.at(-1) === 'primary 30', [again, asked.at(-1)]);
        await page.evaluate(() => { window.__switches.silent = true; });
        await pickDisplay(page, 'Display 2');
        await page.evaluate(() => { window.selkiesTransport?.close(); });
        await sleep(4000);
        res.check('a page cut off as it went is known to stream the display it comes back on', (await current()).includes('2'), await current());
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** What the user switched on the primary can be switched back on the display the page went to: the video off, and a microphone on. */
async function switchesBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-switches');
    const { browser, context, page, url } = await open(host, {
        label: 'monitors-switches', script: SWITCHING_JS, args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream'],
    });
    const rust = await isRust(page);
    /** The Rust interface's ids of the two, by the words the sidebar has for them. */
    const ids: Record<string, string> = { 'Microphone': 'stream:microphone', 'Video Stream': 'stream:video' };
    const tiles = async (): Promise<string[]> => (rust ? Promise.all(Object.entries(ids).reverse().map(async ([name, id]) => {
        const one = rustControl(page, id);
        return (await one.count()) ? `${name} ${await one.getAttribute('aria-pressed')}` : '';
    })).then((all) => all.filter(Boolean)) : page.locator('.sidebar .sidebar-action-buttons:not(.display-switcher) .action-button').evaluateAll((all) => all.map((one) => `${one.getAttribute('aria-label')} ${one.getAttribute('aria-pressed')}`)));
    const tile = (name: string): Promise<void> => (rust ? rustControl(page, ids[name] ?? '') : page.locator(`.sidebar .sidebar-action-buttons:not(.display-switcher) .action-button[aria-label="${name}"]`)).click({ timeout: 5000 });
    try {
        await context.grantPermissions(['microphone'], { origin: url });
        await sidebarOpen(page);
        await tile('Microphone');
        await sleep(1500);
        await tile('Video Stream');
        await sleep(800);
        const primary = await tiles();
        await pickDisplay(page, 'Display 2');
        await sleep(1000);
        const moved = await tiles();
        res.check('the display it went to has the two switches', moved.join() === 'Video Stream false,Microphone true', [primary, moved]);
        if (moved.length === 2) {
            await tile('Microphone');
            await tile('Video Stream');
            await sleep(1500);
        }
        await pickDisplay(page, 'Display 1');
        await sleep(1000);
        const back = await tiles();
        res.check('which turn them back', back.includes('Video Stream true') && back.includes('Microphone false'), back);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** A window opened for a display leaves the page it came from its own, and finds its display without the browser's storage. */
async function windowsBlock(host: Host, engine: Engine): Promise<Checks> {
    const res = new Checks(`host-monitors-windows-${engine}`);
    // A window the page opens is refused too, ahead of its own scripts, as the browser would.
    const refuse = `if (location.search.includes('refuse')) {
        const refuse = (at, names) => { for (const name of names) Object.defineProperty(at, name, { configurable: true, get: () => { throw new DOMException('refused', 'SecurityError'); } }); };
        refuse(window, ['localStorage', 'sessionStorage']);
        const open = window.open.bind(window);
        window.open = (...asked) => { const opened = open(...asked); refuse(opened, ['sessionStorage']); return opened; };
    }`;
    const { browser, context, page, url } = await open(host, { label: `monitors-windows-${engine}`, engine, script: refuse });
    /** The window that opens for the display of this number, once its dashboard says which one it streams. */
    const ownWindow = async (from: Page, number: number): Promise<{ other: Page; at: string }> => {
        const next = context.waitForEvent('page', { timeout: 15_000 });
        await sidebarOpen(from);
        if (await isRust(from)) {
            await rustControl(from, 'classic:displays').click();
            await rustControl(from, `tool:display:window:${number === 1 ? 'primary' : `display${number}`}`).click();
        } else {
            await from.locator('.display-switch-trigger').click();
            await from.locator('.display-switcher-open-window').nth(number - 1).click();
        }
        const other = await next;
        await other.locator('.display-switch-trigger, [data-id="activator"]').first().waitFor({ state: 'attached', timeout: 30_000 });
        await sleep(2000);
        if (await isRust(other)) await sidebarOpen(other);
        return { other, at: await shownDisplay(other) };
    };
    try {
        const { other: twin, at } = await ownWindow(page, 1);
        await waitWsVideo(twin, 30);
        await sleep(2000);
        const live = await Promise.all([page, twin].map((one) => ev<boolean>(one, 'window.selkiesTransport.readyState === 1')));
        res.check('a window opened on the display a page streams leaves that page its stream', at.includes('1') && live.join() === 'true,true', [at, live]);
        await twin.close();
        const bare = await context.newPage();
        await bare.goto(`${url}/monitors.html?refuse=1`, { waitUntil: 'load' });
        await bare.locator('.display-switch-trigger, [data-id="activator"]').first().waitFor({ state: 'attached', timeout: 20_000 });
        await sleep(1000);
        const { other, at: opened } = await ownWindow(bare, 2);
        res.check('one opened for another is on that one where the browser refuses the page storage', opened.includes('2'), [opened, other.url()]);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The origin a page opens under that no browser takes for a secure one. */
const PLAIN_HOST = 'plain.test';

/** The display manager: its links are copied on a page of plain HTTP too, and what was added or changed stays through its other changes. */
async function managerBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-manager');
    const { browser, context, page, url } = await open(host, {
        label: 'monitors-manager', args: [`--host-resolver-rules=MAP ${PLAIN_HOST} 127.0.0.1`], origin: (at) => at.replace(/\/\/[^:/]+/, `//${PLAIN_HOST}`),
    });
    try {
        await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: new URL(url).origin });
        // The clipboard is the browser's, so a page of a secure origin reads what the plain one copied.
        const reader = await context.newPage();
        await reader.route('**/*', (route) => route.fulfill({ contentType: 'text/html', body: '<p>reader</p>' }));
        await reader.goto(url);
        await page.bringToFront();
        await pickDisplay(page, 'Manage');
        const row = page.locator('.display-manager-display-row').nth(1);
        await row.waitFor({ timeout: 10_000 });
        const plain = await ev<boolean>(page, 'isSecureContext === false && navigator.clipboard === undefined');
        await row.locator('button').nth(2).click();
        await sleep(800);
        const failed = await page.locator('[data-sonner-toast][data-type="error"]').count();
        await reader.bringToFront();
        const copied = await reader.evaluate(() => navigator.clipboard.readText());
        await page.bringToFront();
        res.check("a display's link is copied on a page served over plain HTTP", plain && failed === 0 && copied === `${page.url().replace(/[?#].*$/, '')}?display=2&view=1`, [plain, failed, copied]);

        const sizes = page.locator('.display-manager-resolution-size');
        await page.locator('.display-manager-add-row input').nth(0).fill('3840');
        await page.locator('.display-manager-add-row input').nth(1).fill('2160');
        await page.locator('.display-manager-add-row button').first().click();
        const added = await sizes.allInnerTexts();
        await page.locator('.display-manager-mode-buttons button').nth(1).click();
        await sleep(1500);
        const kept = await sizes.allInnerTexts();
        res.check('a size added stays as the source of the sizes changes', added.length === 3 && kept.join() === added.join(), [added, kept]);

        // The next list the page asks for is the one of now, and comes late.
        const old = await page.evaluate(async () => (await fetch('api/displays')).text());
        await page.route('**/api/displays', async (route) => { await sleep(2500); await route.fulfill({ contentType: 'application/json', body: old }); }, { times: 1 });
        const count = page.locator('.display-manager-count');
        const before = await count.innerText();
        await page.locator('.display-manager-footer button').first().click();
        await page.locator('.display-manager-count-control button').nth(1).click();
        await sleep(1500);
        const then = await count.innerText();
        await sleep(2000);
        const last = await count.innerText();
        res.check('a list asked for before a change does not undo it', then === String(Number(before) + 1) && last === then, [before, then, last]);

        for (const remove = page.locator('.display-manager-resolution-remove'); await remove.count();) await remove.first().click();
        const change = page.waitForRequest((request) => request.method() === 'POST');
        await page.locator('.display-manager-count-control button').first().click();
        const body = (await change).postData();
        res.check('and an empty list of sizes, which the driver refuses, goes with no other change', body === JSON.stringify({ count: Number(before) }), body);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** How many files the copy offers: past what a browser takes from a page at once. */
const COPIED = 14;

/** Files copied in the session's desktop are all saved from the one press. */
async function copiedFilesBlock(host: Host, engine: Engine): Promise<Checks> {
    const res = new Checks(`host-copied-files-${engine}`);
    const files = mkdtempSync(join(tmpdir(), 'selkies-copied-files-'));
    const names = Array.from({ length: COPIED }, (_, i) => `file${i + 1}.txt`);
    mkdirSync(join(files, 'copied'));
    for (const name of names) writeFileSync(join(files, 'copied', name), name);
    const { browser, page } = await open(host, { label: `copied-files-${engine}`, engine, env: { FILE_MANAGER_PATH: files, SELKIES_FILE_MANAGER_PATH: files } });
    try {
        const saved: string[] = [];
        page.on('download', (download) => { saved.push(download.suggestedFilename()); });
        await page.evaluate((paths) => { window.postMessage({ type: 'clipboardFiles', files: paths.map((path) => ({ path, directory: false })) }, location.origin); }, names.map((name) => `copied/${name}`));
        await ((await isRust(page)) ? await named(page, 'Download', true) : page.locator('[data-sonner-toast] button[data-action]')).click({ timeout: 5000 });
        for (const until = Date.now() + 15_000; Date.now() < until && saved.length < COPIED;) await sleep(250);
        res.check('every file copied is saved', names.every((name) => saved.includes(name)) && saved.length === COPIED, saved);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** A player's page of a host without gamepads says so, though it hears of the host before its own script is there. */
async function playerBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-player');
    const { browser, context, url } = await open(host, { label: 'player' });
    try {
        await context.addInitScript({ content: `{ const post = window.postMessage.bind(window);
            window.postMessage = (message, ...rest) => {
                if (message && message.type === 'serverSettings') { window.__told = true; message = { ...message, payload: { ...message.payload, gamepads_available: { value: false } } }; }
                return post(message, ...rest);
            }; }` });
        const player = await context.newPage();
        const told: boolean[] = [];
        await player.route('**/assets/*.js', async (route) => {
            await player.waitForFunction('window.__told === true', null, { timeout: 20_000 }).then(() => told.push(true), () => told.push(false));
            await route.continue();
        });
        await player.goto(`${url}/monitors.html#player2`, { waitUntil: 'commit' });
        const said = await player.locator('.no-gamepads-notice').waitFor({ timeout: 30_000 }).then(() => true, () => false);
        const buttons = await player.locator('#player-ui-root button').count();
        res.check('a player on a host without gamepads is told, and has no button for one', said && buttons === 0 && told.length > 0 && !told.includes(false), [said, buttons, told]);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** Escape shuts the menu a button of the edge's fan opened, and the fan stays. */
async function fanMenuBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-fan');
    const { browser, page } = await open(host, { label: 'monitors-fan', layout: 'edge' });
    try {
        await page.locator('.edge-button').first().click();
        await sleep(600);
        const button = page.locator('[data-edge-fan] .display-switcher-button');
        await button.click({ timeout: 5000 });
        await sleep(500);
        const opened = await page.locator('[role="menu"]').count();
        await page.keyboard.press('Escape');
        await sleep(600);
        const now = [await page.locator('[role="menu"]').count(), await button.count()];
        res.check('Escape shuts the menu of displays before the fan', opened === 1 && now.join() === '0,1', [opened, now]);
        await page.keyboard.press('Escape');
        await sleep(600);
        res.check('and then the fan', await button.count() === 0);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The grid asked for from another display, which over WebRTC a load of the page lies between. */
async function gridReloadBlock(host: Host): Promise<Checks> {
    const res = new Checks('host-monitors-grid-webrtc');
    const { browser, page } = await open(host, { label: 'monitors-grid-webrtc', mode: 'webrtc' });
    try {
        await pickDisplay(page, 'Display 2');
        await sleep(4000);
        await page.locator('.toggle-handle, [data-id="activator"]').first().waitFor({ state: 'attached', timeout: 20_000 });
        await sidebarOpen(page);
        const at = await shownDisplay(page);
        await pickDisplay(page, 'grid');
        await sleep(4000);
        await page.locator('.toggle-handle, [data-id="activator"]').first().waitFor({ state: 'attached', timeout: 20_000 });
        const up = await page.locator('.display-grid').waitFor({ timeout: 20_000 }).then(() => true, () => false);
        res.check('the grid comes up once the page is back on the first display', at.includes('2') && up, [at, up]);
        await page.reload({ waitUntil: 'load' });
        await sleep(1000);
        res.check('and only that once', await page.locator('.display-grid').count() === 0);
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

const RUNS: Record<string, (host: Host) => Promise<Checks[]>> = {
    grid: async (h) => [await gridBlock(h)],
    'webrtc-grid': async (h) => [await gridReloadBlock(h)],
    settings: async (h) => [await settingsBlock(h)],
    switches: async (h) => [await switchesBlock(h)],
    windows: async (h) => [await windowsBlock(h, 'chromium'), await windowsBlock(h, 'firefox')],
    manager: async (h) => [await managerBlock(h)],
    'copied-files': async (h) => [await copiedFilesBlock(h, 'chromium'), await copiedFilesBlock(h, 'firefox'), await copiedFilesBlock(h, 'webkit')],
    player: async (h) => [await playerBlock(h)],
    'fan-menu': async (h) => [await fanMenuBlock(h)],
};

for (const [which, run] of Object.entries(RUNS)) {
    test(which, async () => {
        const host = new Host(suiteOf(import.meta.filename));
        const failures: string[] = [];
        try {
            for (const res of await run(host)) {
                try { res.finish(); } catch (e) { failures.push(String(e)); }
            }
        } finally {
            await host.close();
        }
        if (failures.length) throw new Error(failures.join('\n'));
    });
}
