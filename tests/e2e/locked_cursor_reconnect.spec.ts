/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A held pointer lock asks a new connection for the composited cursor again,
// in Chromium, without a desktop or streaming server.
//
// Pointer lock hides the page's cursor and asks the server to composite one
// (`p,1`, `SET_NATIVE_CURSOR_RENDERING,1`). A server behind a new connection (a
// restart, a resize that replaced the capture) starts without that request,
// so without it again the locked pointer moves with no cursor drawn at all.
// The real Input module on the cursor fixture page holds a real lock taken by
// a click, and what has to hold is: the lock sends the request; the reconnect
// hook (`resumePointerLock`, what both transports call on connecting again)
// sends it again while the lock is held; and once the lock is released it
// sends nothing.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { REPO } from '../lib/env.ts';
import { serveTypeScript } from '../lib/static.ts';
import { within } from '../lib/stream.ts';

const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));
const COMPOSITE = ['p,1', 'SET_NATIVE_CURSOR_RENDERING,1'];
const cursorRequests = "sent.filter(s => s.startsWith('p,') || s.startsWith('SET_NATIVE_CURSOR_RENDERING,'))";

test('locked_cursor_reconnect', async () => {
    const res = new Checks('locked-cursor-reconnect');
    const served = await serveTypeScript(REPO);
    try {
        const browser = await launchChromium();
        try {
            const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
            await page.goto(`${served.url}/tests/tools/cursor_scaling_page.html`);
            await page.waitForFunction('window.ready');
            await ev(page, '(async () => { await decode(1920,1080); geometry(1280,720); })()');
            // A click is the user activation a lock needs; the Input locks its own element.
            await ev(page, "overlay.addEventListener('click', () => overlay.requestPointerLock(), { once: true })");
            await page.mouse.click(640, 360);
            await page.waitForFunction('document.pointerLockElement === overlay', undefined, { timeout: 5000 });
            // pointerlockchange reaches the Input after the lock is visible: wait for what it sends.
            await page.waitForFunction("sent.includes('SET_NATIVE_CURSOR_RENDERING,1')", undefined, { timeout: 5000 }).catch(() => {});
            res.check('the lock asks for the composited cursor', JSON.stringify(await ev<string[]>(page, cursorRequests)) === JSON.stringify(COMPOSITE),
                await ev<string[]>(page, cursorRequests));

            await ev(page, 'sent.length = 0; input.resumePointerLock()');
            const again = await ev<string[]>(page, cursorRequests);
            res.check('a reconnect under the lock asks again', JSON.stringify(again) === JSON.stringify(COMPOSITE), again);

            await ev(page, 'document.exitPointerLock()');
            await page.waitForFunction('document.pointerLockElement === null', undefined, { timeout: 5000 });
            await page.waitForFunction("sent.includes('SET_NATIVE_CURSOR_RENDERING,0')", undefined, { timeout: 5000 }).catch(() => {});
            await ev(page, 'sent.length = 0; input.resumePointerLock()');
            const unlocked = await ev<string[]>(page, cursorRequests);
            res.check('a reconnect without the lock asks nothing', unlocked.length === 0, unlocked);
            await page.close();
        } finally {
            await browser.close();
        }
    } finally {
        await served.close();
    }
    res.finish();
});
