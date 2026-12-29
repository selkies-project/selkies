/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The dashboard's clipboard direction switches, "Send to session" and
// "Receive from session", are each browser's pick: it holds across a reload,
// starts at the server's default for the direction (`--clipboard-send`,
// `--clipboard-receive`) where the browser has made none, and gives way to a
// locked default, which also hides the switch. The server's clipboard policy
// can only take a direction away, so with the clipboard enabled both ways a
// reload's settings must not turn a stored "off" back on. A closed direction
// keeps a session copy out of the browser's clipboard, or a browser copy out
// of the session's.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { gestures, pageWithClipboard } from '../lib/clipboard.ts';
import { control, openClipboardPanel, switchOn } from '../lib/dashboard.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { layoutEnv, RUST } from '../lib/rust-interface.ts';
import { within } from '../lib/stream.ts';

const SWITCHES = { send: '#clipboardUpToggle', receive: '#clipboardDownToggle' } as const;

/** Stores both direction picks as the dashboard's switches do, then reloads the page. */
async function storeAndReload(page: Page, on: boolean): Promise<void> {
    await within(page.evaluate((value) => {
        const prefix = (window.location.origin + window.location.pathname).replace(/[^a-zA-Z0-9._-]/g, '_');
        for (const key of ['clipboard_in_enabled', 'clipboard_out_enabled']) localStorage.setItem(`${prefix}_${key}`, String(value));
    }, on));
    await page.reload({ waitUntil: 'load' });
    await sleep(12_000);
}

/** The two switches as the clipboard panel shows them: on, off, or absent (null). */
async function switches(page: Page): Promise<Record<keyof typeof SWITCHES, boolean | null>> {
    await openClipboardPanel(page, 'default');
    const read = async (id: string): Promise<boolean | null> => {
        const found = await control(page, id);
        return (await found.count()) ? switchOn(found) : null;
    };
    return { send: await read(SWITCHES.send), receive: await read(SWITCHES.receive) };
}

const browserText = (page: Page): Promise<unknown> =>
    within(page.evaluate(() => navigator.clipboard.readText().catch((e: unknown) => `read failed: ${e instanceof Error ? e.name : String(e)}`)));

interface Gates { res: Checks; host: Host; page: Page }

/**
 * Checks both directions closed, or open: a session copy reaching the
 * browser's clipboard, and a browser copy the session's.
 */
async function checkDirections({ res, host, page }: Gates, open: boolean, why: string, round: number): Promise<void> {
    const kept = `kept in the browser ${round}`;
    await within(page.evaluate((t) => navigator.clipboard.writeText(t), kept));
    const copied = `session copy ${round}`;
    const source = await host.ownClipboard(null, { 'text/plain': copied, UTF8_STRING: copied });
    try {
        await gestures(page);
        const local = await browserText(page);
        res.check(`${why}: a session copy ${open ? 'reaches' : 'leaves alone'} the browser's clipboard`, local === (open ? copied : kept), local);
        const sent = `browser copy ${round}`;
        await within(page.evaluate((t) => navigator.clipboard.writeText(t), sent));
        await within(page.evaluate(() => { window.dispatchEvent(new Event('focus')); }));
        await sleep(2500);
        const session = (await host.x11Convert('UTF8_STRING'))?.toString() ?? null;
        res.check(`${why}: a browser copy ${open ? 'reaches' : 'leaves alone'} the session's clipboard`, session === (open ? sent : copied), session);
    } finally {
        await source.release();
    }
}

/** Turns both switches on through the panel, as a user does. */
async function clickOn(page: Page): Promise<void> {
    await openClipboardPanel(page, 'default');
    for (const id of Object.values(SWITCHES)) {
        const found = await control(page, id);
        if (!(await switchOn(found))) await found.click();
    }
    await sleep(1000);
}

const CELLS: Record<string, Record<string, string>> = {
    reload: {},
    defaults: { SELKIES_CLIPBOARD_SEND: 'false', SELKIES_CLIPBOARD_RECEIVE: 'false' },
    locked: { SELKIES_CLIPBOARD_SEND: 'false|locked', SELKIES_CLIPBOARD_RECEIVE: 'false|locked' },
};

for (const [cell, env] of Object.entries(CELLS)) {
    for (const which of ['websockets', 'webrtc', ...(cell === 'defaults' ? [] : [RUST])]) {
        test(cell === 'reload' ? which : `${cell}-${which}`, async () => {
            const mode = which === RUST ? 'websockets' : which;
            const res = new Checks(`clipdirections-${cell}-${which}`);
            const host = new Host(suiteOf(import.meta.filename));
            try {
                const { url } = await host.start({ label: `${cell}-${which}`, mode, env: { ...layoutEnv(which === RUST ? RUST : 'default'), ...env } });
                const [browser, page] = await pageWithClipboard(url, mode);
                const gates = { res, host, page };
                try {
                    if (cell === 'reload') {
                        await checkDirections(gates, true, 'both switches on', 1);
                        await storeAndReload(page, false);
                        const shown = await switches(page);
                        res.check('turned off and reloaded, both switches read off', shown.send === false && shown.receive === false, shown);
                        await checkDirections(gates, false, 'turned off and reloaded', 2);
                    } else if (cell === 'defaults') {
                        const shown = await switches(page);
                        res.check('a browser with no pick starts at the server\'s defaults, both off', shown.send === false && shown.receive === false, shown);
                        await checkDirections(gates, false, 'the defaults off', 1);
                    } else {
                        await storeAndReload(page, true);
                        const shown = await switches(page);
                        res.check('locked defaults hide both switches', shown.send === null && shown.receive === null, shown);
                        await checkDirections(gates, false, 'locked off over a stored pick on', 1);
                    }
                    if (cell !== 'locked') {
                        await clickOn(page);
                        await checkDirections(gates, true, 'switched on again', 3);
                    }
                } finally {
                    await browser.close();
                }
            } finally {
                await host.close();
            }
            res.finish();
        });
    }
}
