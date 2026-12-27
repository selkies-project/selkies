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
// picture: a picture opened full size says what it shows and closes by Escape,
// and the focus is back on the small one.
// draft: a prompt typed and not sent is there again when its tab is.
// composition: the Enter that commits an input method's text sends nothing, also
// as Safari reports it: after the composition's end, by its key code alone.
// close: a dialog's close button is named in the page's language.
// told: what a screen reader is told of the choices, the models, the tab in
// front and the log, and the model a key moves to in the search.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';

/** What `GET models` answers. */
const MODELS = {
    locked: false, efforts: ['low'], shell: false, windows: true, max_steps: 20, mcp: false, providers: [],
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

test('picture', () => pelorusPage('picture', {}, async (page, res) => {
    await page.getByRole('textbox').fill('look');
    await page.keyboard.press('Enter');
    const small = page.getByRole('button', { name: 'After' });
    await small.focus();
    await page.keyboard.press('Enter');
    const large = page.getByRole('dialog', { name: 'After' });
    await sleep(500);
    res.check('Enter on a picture opens a dialog named by it', await large.count() === 1);
    await page.keyboard.press('Escape');
    await sleep(500);
    res.check('Escape closes it', await page.getByRole('dialog').count() === 0);
    res.check('the focus is on the picture again', await small.evaluate((button) => button === document.activeElement));
    await small.click();
    await page.mouse.click(640, 400);
    await sleep(500);
    res.check('and a press anywhere closes it as before', await page.getByRole('dialog').count() === 0);
}));

test('draft', () => pelorusPage('draft', {}, async (page, res, sent) => {
    const box = page.getByRole('textbox');
    await box.fill('half a thought');
    await page.getByRole('button', { name: 'New chat' }).click();
    res.check('a new conversation starts with an empty prompt', await box.inputValue() === '', await box.inputValue());
    await page.getByRole('button', { name: 'Chat 1' }).click();
    res.check('the draft is there again on its own tab', await box.inputValue() === 'half a thought', await box.inputValue());
    await box.fill('whole');
    await page.keyboard.press('Enter');
    await sleep(500);
    res.check('and gone once it is sent', sent.length === 1 && await box.inputValue() === '', [sent.length, await box.inputValue()]);
}));

test('composition', () => pelorusPage('composition', {}, async (page, res, sent) => {
    const box = page.getByRole('textbox');
    await box.fill('\ud55c\uad6d\uc5b4');
    const enter = (init: { isComposing: boolean; keyCode: number }): Promise<void> => box.evaluate((element, by) => {
        element.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true, ...by }));
    }, init);
    await enter({ isComposing: true, keyCode: 229 });
    await enter({ isComposing: false, keyCode: 229 });
    await sleep(500);
    res.check('the Enter that commits a composition sends nothing', sent.length === 0, sent.length);
    await enter({ isComposing: false, keyCode: 13 });
    await sleep(500);
    res.check('the next one sends the prompt', sent.length === 1, sent.length);
}));

test('close', () => pelorusPage('close', { locale: 'de-DE' }, async (page, res) => {
    await page.getByRole('button', { name: 'Einstellungen' }).click();
    await page.getByRole('dialog').waitFor({ timeout: 5000 });
    const names = await page.locator('[data-slot="dialog-close"]').allInnerTexts();
    res.check("a dialog's close button is named in German", names.length === 1 && names[0].trim() === 'Schlie\u00dfen', names);
}));

/** What the accessibility tree says of the nodes in `roles`, as `role name`, with the state and value that go with it. */
async function told(page: Page, ...roles: string[]): Promise<string[]> {
    const cdp = await page.context().newCDPSession(page);
    const { nodes } = await cdp.send('Accessibility.getFullAXTree');
    await cdp.detach();
    return nodes.filter((n) => !n.ignored && roles.includes(String(n.role?.value))).map((n) => `${n.role?.value} ${n.name?.value}`);
}

test('told', () => pelorusPage('told', {}, async (page, res) => {
    const buttons = await told(page, 'button');
    res.check('a choice is told with what it is set to', buttons.includes('button Model: model') && buttons.includes('button Effort: low'), buttons);
    await page.getByRole('textbox').fill('look');
    await page.keyboard.press('Enter');
    await sleep(500);
    res.check('the conversation is a log, whose answers are read as they come', (await told(page, 'log')).length === 1 && await page.locator('[role="log"]').getByText('Done').count() === 1);
    await page.getByRole('button', { name: 'New chat' }).click();
    const front = await page.locator('button[aria-current="true"]').allInnerTexts();
    res.check('the tab in front is told', front.length === 1 && front[0] === 'Chat 2', front);
    await page.getByRole('button', { name: 'Settings' }).click();
    await page.getByRole('dialog').waitFor({ timeout: 5000 });
    const listed = await told(page, 'button');
    res.check('a button of a model names it', listed.includes('button Edit: One') && listed.includes('button Delete: One'), listed);
    await page.keyboard.press('Escape');
    await sleep(500);
    await page.locator('button:has-text("model")').first().click();
    const search = page.locator('input[aria-label="Search or type a model…"]');
    await search.fill('new-model');
    const active = await search.evaluate((input) => document.getElementById(input.getAttribute('aria-activedescendant') ?? '')?.innerText);
    res.check('the search tells the model Enter takes', active === 'Use “new-model”', active);
}));
