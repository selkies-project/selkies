/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A shortcut's key whose keyup never reaches the page, and a key held across
// a modifier tap, seen from the application.
//
// The OS, a window manager or a menu can swallow the keyup of a shortcut's key
// (Alt+S) while its modifier's keyup arrives. Held server-side, the key is
// repeated by the server's own autorepeat for as long as the heartbeat names
// it: the application has to see it let go, and not typed again. A game holds
// a movement key across a modifier tap (crouch on Control, walk on W), and
// that key has to stay held throughout, with no release in between. The page
// tells the two apart by the OS autorepeat, which a held key keeps giving
// once it is the newest pressed; so a key is let go only where the session
// has shown keys of its kind autorepeating, and only while no other key was
// pressed after it, the newest of which the OS repeats instead.
//
// Chrome takes the keys through CDP, where a keydown of a key already down is
// an autorepeat, so the page sees an OS autorepeat with the delay and interval
// below. What the application holds is read back as the X events a focused
// window on a private Xvfb receives (tools/x11_keyobs.c); the server repeats
// a held key there itself, after the Xvfb's delay (660 ms), which is the
// repeated letter a stuck key types.
import type { Browser, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { X11Keys, type XKey } from '../lib/keys.ts';
import { waitWsVideo } from '../lib/stream.ts';

// The OS autorepeat the page is shown, in milliseconds: shorter than the
// Xvfb's own delay, so a key let go when its autorepeat is overdue is let go
// before the server would first repeat it.
const REPEAT_DELAY_MS = 300;
const REPEAT_INTERVAL_MS = 40;
// How long a held key is watched for a release that must not come.
const HOLD_MS = 2500;
// How long a key whose keyup was lost may stay held.
const LOST_KEYUP_MS = 1500;

const XK = { a: 0x61, s: 0x73, w: 0x77, x: 0x78 } as const;
type Letter = keyof typeof XK;

/** What a run of X events did to one keysym. */
interface Seen {
    presses: number;
    /** Presses of the key already down: the X server's or the session's autorepeat. */
    repeats: number;
    releases: number;
    /** Whether the last event left it down. */
    down: boolean;
}

/**
 * Counts one keysym's events. The X server sends a window that has not asked
 * for detectable autorepeat each autorepeat as a release and a press at one
 * timestamp, which is a repeat, not a release.
 */
function seen(events: readonly XKey[], keysym: number): Seen {
    const out: Seen = { presses: 0, repeats: 0, releases: 0, down: false };
    for (let i = 0; i < events.length; i++) {
        const [pressed, keycode, , ks, time] = events[i];
        if (ks !== keysym) continue;
        const next = events[i + 1];
        if (!pressed && next !== undefined && next[0] && next[1] === keycode && next[4] === time) {
            out.repeats += 1;
            i += 1;
            out.down = true;
        } else if (pressed) {
            if (out.down) out.repeats += 1;
            else out.presses += 1;
            out.down = true;
        } else {
            out.releases += 1;
            out.down = false;
        }
    }
    return out;
}

/** Autorepeats of `key`, already down, every REPEAT_INTERVAL_MS for `ms`. */
async function repeat(page: Page, key: string, ms: number): Promise<void> {
    for (const until = performance.now() + ms; performance.now() < until;) {
        await sleep(REPEAT_INTERVAL_MS);
        await page.keyboard.down(key);
    }
}

/** A fresh page of the client on websockets, a session that has seen no key yet. */
async function openPage(browser: Browser, url: string): Promise<Page> {
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 } });
    await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
    const page = await ctx.newPage();
    await page.goto(`${url}/`, { waitUntil: 'load' });
    return page;
}

/**
 * Runs `act`, then reads what the application got.
 * @returns The X events since the last read.
 */
async function observed(obs: X11Keys, act: () => Promise<void>): Promise<XKey[]> {
    await obs.drain(0.05);
    await act();
    return obs.drain(0.1);
}

/** A key held across a modifier tap stays held all the while, and goes at its own keyup. */
async function staysHeld(res: Checks, obs: X11Keys, page: Page, name: string, held: Letter[], act: () => Promise<void>): Promise<void> {
    const events = await observed(obs, act);
    for (const key of held) {
        const s = seen(events, XK[key]);
        res.check(`${name}: ${key.toUpperCase()} stays held`, s.presses === 1 && s.releases === 0 && s.down, s);
    }
    const after = await observed(obs, async () => {
        for (const key of held) await page.keyboard.up(key);
    });
    for (const key of held) {
        const s = seen(after, XK[key]);
        res.check(`${name}: ${key.toUpperCase()} goes at its keyup`, s.releases === 1 && !s.down, s);
    }
}

async function run(res: Checks, host: Host): Promise<void> {
    const xvfb = await host.xvfb(1280, 720, ['-s', '0', '-dpms']);
    let obs: X11Keys | null = null;
    try {
        const { url } = await host.start({ label: 'websockets', mode: 'websockets', display: xvfb.display });
        obs = new X11Keys(xvfb.display);
        res.check('the key window has the focus', await obs.focused());
        const browser = await launchChromium();
        try {
            // A session that has shown no autorepeat: nothing to tell a held
            // key by, so a key held across Control's tap stays held.
            let page = await openPage(browser, url);
            res.check('video flowing', Boolean(await waitWsVideo(page, 30)));
            await page.mouse.click(640, 360);
            await sleep(500);
            const kb = (): Page['keyboard'] => page.keyboard;
            await staysHeld(res, obs, page, 'no autorepeat seen, Control tapped over W', ['w'], async () => {
                await kb().down('Control');
                await kb().down('w');
                await sleep(100);
                await kb().up('Control');
                await sleep(HOLD_MS);
            });
            await page.context().close();

            page = await openPage(browser, url);
            res.check('video flowing again', Boolean(await waitWsVideo(page, 30)));
            await page.mouse.click(640, 360);
            await sleep(500);
            // A letter held long enough to autorepeat, which shows the
            // session's autorepeat and its timing.
            await observed(obs, async () => {
                await kb().down('x');
                await sleep(REPEAT_DELAY_MS);
                await kb().down('x');
                await repeat(page, 'x', 4 * REPEAT_INTERVAL_MS);
                await kb().up('x');
            });

            // Alt+S whose S keyup never comes: S has to go once its
            // autorepeat is overdue, before the server repeats it.
            const lost = await observed(obs, async () => {
                await kb().down('Alt');
                await kb().down('s');
                await sleep(100);
                await kb().up('Alt');
                await sleep(LOST_KEYUP_MS);
            });
            const s = seen(lost, XK.s);
            res.check(`Alt+S with its S keyup lost: S goes within ${LOST_KEYUP_MS} ms`, s.releases === 1 && !s.down, s);
            res.check('Alt+S with its S keyup lost: S is not typed again', s.presses === 1 && s.repeats === 0, s);
            await kb().up('s');

            await staysHeld(res, obs, page, 'W repeating as Control goes up', ['w'], async () => {
                await kb().down('Control');
                await kb().down('w');
                await sleep(REPEAT_DELAY_MS);
                await repeat(page, 'w', 300);
                await kb().up('Control');
                await repeat(page, 'w', HOLD_MS);
            });
            await staysHeld(res, obs, page, 'Control up before W first repeats', ['w'], async () => {
                await kb().down('Control');
                await kb().down('w');
                await sleep(100);
                await kb().up('Control');
                await sleep(REPEAT_DELAY_MS - 100);
                await repeat(page, 'w', HOLD_MS);
            });
            // The OS repeats only the newest key, A; W gives no autorepeat.
            await staysHeld(res, obs, page, 'W and A held across Control', ['w', 'a'], async () => {
                await kb().down('Control');
                await kb().down('w');
                await sleep(100);
                await kb().down('a');
                await sleep(REPEAT_DELAY_MS);
                await repeat(page, 'a', 200);
                await kb().up('Control');
                await repeat(page, 'a', HOLD_MS);
            });
            // Windows repeats a modifier too, so a second crouch takes W's
            // autorepeat, which does not come back once Control goes up.
            await staysHeld(res, obs, page, 'Control tapped twice over W', ['w'], async () => {
                await kb().down('Control');
                await kb().down('w');
                await sleep(REPEAT_DELAY_MS);
                await repeat(page, 'w', 200);
                await kb().up('Control');
                await repeat(page, 'w', 500);
                await kb().down('Control');
                await sleep(REPEAT_DELAY_MS);
                await repeat(page, 'Control', 300);
                await kb().up('Control');
                await sleep(HOLD_MS);
            });
            await page.context().close();
        } finally {
            await browser.close();
        }
    } finally {
        obs?.close();
        await host.stop();
        await xvfb.release();
    }
}

test('chord_keys', async () => {
    const res = new Checks('chord-keys');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        await run(res, host);
    } finally {
        await host.close();
    }
    res.finish();
});
