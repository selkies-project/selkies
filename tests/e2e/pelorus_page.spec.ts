/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The Pelorus page over a stand-in of its API: one model, and a run that
// answers at once with the screen before and after, so no agent and no
// provider is needed.
//
// theme: the first press of the theme button changes the theme, whichever one
// the browser stored.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';

/** What `GET models` answers. */
const MODELS = {
    locked: false, efforts: ['low'], shell: false, windows: true, max_steps: 20, providers: [],
    models: [{ id: 'one', name: 'One', provider: 'stand-in', endpoint: '', model: 'model', effort: 'low', vision: false,
        has_key: true, sealed: '', default: true, editable: true, usable: true }],
};

/** What the page under test is opened with. */
interface Opened {
    /** Its `localStorage` before it loads. */
    stored?: Record<string, string>;
    locale?: string;
}

/** The page, its API answered here; `sent` holds the task of each run it started. */
async function pelorusPage(label: string, opened: Opened, run: (page: Page, res: Checks, sent: string[]) => Promise<void>): Promise<void> {
    const res = new Checks(`pelorus-${label}`);
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label, mode: 'websockets', env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_PELORUS: 'true' } });
        const browser = await launchChromium();
        try {
            const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, colorScheme: 'light', locale: opened.locale ?? 'en-US' });
            await ctx.addInitScript((stored: Record<string, string>) => {
                for (const [key, value] of Object.entries(stored)) if (localStorage.getItem(key) === null) localStorage.setItem(key, value);
            }, opened.stored ?? {});
            const page = await ctx.newPage();
            const sent: string[] = [];
            await page.route('**/api/pelorus/**', (route) => {
                if (!route.request().url().endsWith('/run')) return route.fulfill({ json: MODELS });
                sent.push(route.request().postData() ?? '');
                const events = [{ type: 'start', session: 's', model: 'model' }, { type: 'screen', when: 'start', image: 'AAAA' }, { type: 'step', number: 1 },
                    { type: 'text', text: 'Looking' }, { type: 'done', success: true, text: 'Done' }, { type: 'screen', when: 'end', image: 'AAAA' }];
                return route.fulfill({ contentType: 'text/event-stream', body: events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join('') });
            });
            await page.goto(`${url.replace(/\/$/, '')}/pelorus/`, { waitUntil: 'load' });
            await page.locator('[data-testid="pelorus-page"]').waitFor({ timeout: 15_000 });
            await run(page, res, sent);
        } finally {
            await browser.close();
            await host.stop();
        }
    } finally {
        await host.close();
    }
    res.finish();
}

test('theme', () => pelorusPage('theme', { stored: { theme: 'system' } }, async (page, res) => {
    const dark = (): Promise<boolean> => page.evaluate(() => document.documentElement.classList.contains('dark'));
    res.check('a stored system theme shows the light computer light', !(await dark()));
    await page.getByRole('button', { name: 'Toggle theme' }).click();
    await sleep(300);
    res.check('the first press of the theme button shows it dark', await dark());
}));
