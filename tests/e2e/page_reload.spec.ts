/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A page that lost one of its files while it loaded loads itself again.
//
// A network change drops the requests under way, and a browser asks once for
// each module script and stylesheet a page names. The first request for one of
// them fails here as it does then, each in turn on every page the builds make:
// with nobody touching it the page loads a second time and comes up whole, with
// its stream and every stylesheet. So does one whose dashboard fails after the
// core has begun to stream. A page that loses nothing loads once. While the
// server refuses the page or says nothing, the page stays as it is and asks
// again, and it loads again at the first answer. A file that is not there at all
// ends in a notice naming it after three reloads, and the page rests there.
// Behind a proxy whose policy refuses the scripts written into the page, the
// dashboard, which one of them asks for, comes as well.
import { readdirSync } from 'node:fs';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { CORE_DIST, DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { waitWsVideo, within } from '../lib/stream.ts';
import { workerPolicyProxy } from '../lib/worker-policy.ts';

/** An opened page. */
interface Opened {
    page: Page;
    /** How many times it has loaded. */
    loads: () => number;
    /** Waits until it has loaded `times` times: a reload fails any call the page is answering. */
    loaded: (times: number) => Promise<void>;
}

/** Open the client in a context of its own, `prepare` setting up what fails. */
async function open(browser: Browser, url: string, prepare: (context: BrowserContext) => Promise<void>): Promise<Opened> {
    const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
    await prepare(context);
    const page = await context.newPage();
    let loads = 0;
    // Not by `load`, which a stream may hold back (`lostBehindStream`)
    page.on('domcontentloaded', () => { loads++; });
    await page.goto(url, { waitUntil: 'domcontentloaded' });
    const loaded = async (times: number): Promise<void> => {
        for (const until = Date.now() + 15_000; loads < times && Date.now() < until;) await sleep(100);
    };
    return { page, loads: () => loads, loaded };
}

/**
 * The pages a build made, by the path each is served at. Every host serves them
 * all: `monitors.html` is the entry page only where the server streams the
 * host's own monitors, and a file of the client elsewhere.
 */
function pagesOf(dist: string): string[] {
    return readdirSync(dist, { recursive: true, encoding: 'utf8' }).filter((f) => f.endsWith('.html')).map((f) => f.replace(/index\.html$/, ''));
}

/** The module scripts and stylesheets the served page names, by file name. */
async function filesOf(url: string): Promise<string[]> {
    const html = await (await fetch(url)).text();
    return [...html.matchAll(/<(?:script type="(?:module|after-core)"|link rel="stylesheet")[^>]* (?:src|href)="[^"]*?([^/"]+)"/g)].map((m) => m[1]);
}

/** The stylesheets the page names and has no rules of: Chromium keeps a sheet for a file that failed, and refuses its rules. */
function bare(page: Page): Promise<string[]> {
    return within(page.evaluate(() => [...document.querySelectorAll<HTMLLinkElement>('link[rel=stylesheet]')].filter((l) => {
        try {
            return !l.sheet?.cssRules.length;
        } catch {
            return true;
        }
    }).map((l) => l.href)));
}

/** Whether the page has come up: with a picture where it carries the core, else (Pelorus) with its content. */
async function isUp(page: Page, core: boolean): Promise<boolean> {
    if (core) return await waitWsVideo(page, 15) !== null;
    return page.locator('#root > *').first().waitFor({ timeout: 15_000 }).then(() => true, () => false);
}

async function lostFiles(res: Checks, browser: Browser, url: string, label: string): Promise<void> {
    const files = await filesOf(url);
    res.check(`${label}: the page names its files`, files.length > 0, files);
    for (const file of [null, ...files]) {
        const { page, loads, loaded } = await open(browser, url, async (context) => {
            if (file) await context.route(`**/${file}`, (route) => route.abort('internetdisconnected'), { times: 1 });
        });
        const what = `${label}, ${file ? `${file} lost` : 'nothing lost'}`;
        const wanted = file ? 2 : 1;
        await loaded(wanted);
        // Long enough for a reload nothing called for
        if (!file) await sleep(2000);
        res.check(`${what}: the page comes up`, await isUp(page, files.includes('selkies-core.js')), '');
        res.check(`${what}: with every stylesheet`, (await bare(page)).length === 0, await bare(page));
        res.check(`${what}: the page loaded ${file ? 'twice' : 'once'}`, loads() === wanted, `${loads()} loads`);
        await page.context().close();
    }
}

/** Opens a page until the server, its first frames out, has none more to send, and says whether that came. */
async function stillScreen(browser: Browser, url: string): Promise<boolean> {
    const { page } = await open(browser, url, async () => {});
    const chunks = (): Promise<number> => within(page.evaluate(() => Number(Reflect.get(window, 'videoChunksReceived')) || 0));
    await waitWsVideo(page, 15);
    let still = false;
    for (let last = await chunks(), until = Date.now() + 20_000; !still && Date.now() < until;) {
        await sleep(1500);
        const now = await chunks();
        still = now === last;
        last = now;
    }
    await page.context().close();
    return still;
}

/**
 * The dashboard's own script, the last the page names ahead of its stylesheets,
 * fails once the core streams. The screen is still, so the page is sent one
 * frame, its `<video>` gets none, and the window's `load` does not come.
 */
async function lostBehindStream(res: Checks, browser: Browser, url: string): Promise<void> {
    const file = (await filesOf(url)).filter((f) => f.endsWith('.js') && f !== 'selkies-core.js').at(-1);
    let streamed = false;
    res.check(`${file} lost behind the stream: the screen stands still`, await stillScreen(browser, url), '');
    const { page, loads, loaded } = await open(browser, url, async (context) => {
        await context.route(`**/${file}`, async (route) => {
            streamed = await waitWsVideo(context.pages()[0], 15) !== null;
            await route.abort('internetdisconnected');
        }, { times: 1 });
    });
    await loaded(2);
    const mounted = await page.locator('#dashboard-root > *').first().waitFor({ state: 'attached', timeout: 15_000 }).then(() => true, () => false);
    res.check(`${file} lost behind the stream: the page streams`, streamed, '');
    res.check(`${file} lost behind the stream: it loads again and has its dashboard`, mounted && loads() === 2, `${loads()} loads`);
    await page.context().close();
}

/**
 * The page lost its core and the server leaves its first question open: it
 * refuses the connection, or takes the request and says nothing, which the page
 * gives up on also in an engine without `AbortSignal.timeout`.
 */
async function serverAway(res: Checks, browser: Browser, url: string, silent: boolean): Promise<void> {
    const what = silent ? 'server silent' : 'server away';
    let refused = 0;
    let loadsThen = 0;
    const { page, loads, loaded } = await open(browser, url, async (context) => {
        if (silent) await context.addInitScript(() => { Reflect.deleteProperty(AbortSignal, 'timeout'); });
        await context.route('**/selkies-core.js', (route) => route.abort('internetdisconnected'), { times: 1 });
        await context.route(url, async (route) => {
            if (route.request().method() !== 'HEAD' || refused === 1) {
                await route.continue();
                return;
            }
            refused++;
            loadsThen = loads();
            if (!silent) await route.abort('connectionrefused');
        });
    });
    await loaded(2);
    const info = await waitWsVideo(page, 15);
    res.check(`${what}: the page asks for it and stays`, refused === 1 && loadsThen === 1, `${refused} asked, ${loadsThen} loads`);
    res.check(`${what}: and streams once it answers`, info !== null && loads() === 2, `${loads()} loads`);
    await page.context().close();
}

async function missingFile(res: Checks, browser: Browser, url: string): Promise<void> {
    // The scripts after the first import it, so each of them fails with it.
    const [file] = await filesOf(url);
    const { page, loads } = await open(browser, url, async (context) => {
        await context.route(`**/${file}`, (route) => route.fulfill({ status: 404 }));
    });
    const notice = page.getByRole('alert');
    const said = await notice.textContent({ timeout: 20_000 }).catch(() => '');
    res.check('missing file: a notice names it', said?.includes(`/${file} `), said);
    res.check('missing file: after three reloads', loads() === 4, `${loads()} loads`);
    await sleep(6000);
    res.check('missing file: the page rests there', loads() === 4 && await notice.isVisible(), `${loads()} loads`);
    await page.context().close();
}

/** A proxy's policy lets the page run its files and none of the scripts written into it. */
async function strictPolicy(res: Checks, browser: Browser, url: string): Promise<void> {
    const proxy = await workerPolicyProxy(url, "script-src 'self' blob: 'wasm-unsafe-eval'");
    try {
        const { page } = await open(browser, `${proxy.url}/`, async () => {});
        const mounted = page.locator('#dashboard-root > *').first().waitFor({ state: 'attached', timeout: 15_000 }).then(() => true, () => false);
        res.check('strict policy: the page streams', await isUp(page, true), '');
        res.check('strict policy: and has its dashboard', await mounted, '');
        await page.context().close();
    } finally {
        await proxy.close();
    }
}

test('page_reload', async () => {
    const res = new Checks('page-reload');
    const host = new Host(suiteOf(import.meta.filename));
    const browser = await launchChromium();
    try {
        let { url } = await host.start({ label: 'core', env: { SELKIES_WEB_ROOT: CORE_DIST } });
        await lostFiles(res, browser, `${url}/`, 'core page');
        await host.stop();
        ({ url } = await host.start({ label: 'dashboard', env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_PELORUS: 'true' } }));
        for (const path of pagesOf(DASHBOARD_DIST)) await lostFiles(res, browser, `${url}/${path}`, `dashboard /${path}`);
        await lostBehindStream(res, browser, `${url}/`);
        for (const silent of [false, true]) await serverAway(res, browser, `${url}/`, silent);
        await missingFile(res, browser, `${url}/`);
        await strictPolicy(res, browser, url);
    } finally {
        await browser.close();
        await host.stop();
        await host.close();
    }
    res.finish();
});
