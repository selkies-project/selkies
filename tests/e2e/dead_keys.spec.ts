/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Accents typed with dead keys, from a German keyboard to the application.
//
// Chromium runs in a window on an X server of its own with the German layout,
// and xdotool presses that server's keys, so the browser composes the accents
// itself as it does for a user: CDP's key events never reach its composer. The
// session is a second X server, where tools/x11_keyobs.c reads what arrives.
//
// Each sequence is typed with the keyboard taken as keys and composed text and
// then as keys only. A browser build without a toolkit composes nothing in a
// text field, so the first pass asks a plain field on the page's own browser
// what it holds after `^ e`, and is skipped where that is no ê.
import { spawnSync } from 'node:child_process';

import type { Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { onPath } from '../lib/desktop.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { X11Keys } from '../lib/keys.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';

// X keycodes of the German layout's keys: the circumflex is left of 1, the acute left of BackSpace.
const KEYCODES: Readonly<Record<string, number>> = { '^': 49, '´': 21, a: 38, b: 56, e: 26, x: 53, BackSpace: 22, Control: 37, Shift: 50 };
const XK_BACKSPACE = 0xFF08;
const XK_CONTROL_L = 0xFFE3;

/** What is pressed after an `a`, `+` holding a key and `-` letting it go, and the text it leaves. */
const SEQUENCES: readonly [keys: string, text: string][] = [
    ['^ e', 'aê'],
    ['´ e', 'aé'],
    ['+Shift ´ -Shift e', 'aè'],
    ['^ +Shift e -Shift', 'aÊ'],
    ['^ ^', 'a^'],
    ['^ x', 'a^x'],
    ['^ e ^ e b', 'aêêb'],
    ['^ BackSpace b', 'ab'],
    // A shortcut takes the key that has the character, which the session's US layout puts on 6.
    ['+Control ^ -Control b', 'aCtrl+6b'],
];

/** Runs xdotool on `display`. */
function xdotool(display: string, ...args: string[]): void {
    const run = spawnSync('xdotool', args, { env: { ...process.env, DISPLAY: display }, encoding: 'utf8', timeout: 20_000 });
    if (run.status !== 0) throw new Error(`xdotool ${args.join(' ')} exited ${run.status}: ${run.stderr}`);
}

/** Presses `keys` on `display`, one after another. */
async function press(display: string, keys: string): Promise<void> {
    for (const token of keys.split(' ')) {
        const [, action, key] = /^([+-]?)(.+)$/.exec(token)!;
        xdotool(display, { '+': 'keydown', '-': 'keyup' }[action] ?? 'key', String(KEYCODES[key]));
        await sleep(60);
    }
}

/** The text the session's key events type, and the keys still down after them. */
async function arrived(keys: X11Keys): Promise<{ text: string; held: number }> {
    const text: string[] = [];
    const down = new Map<number, number>();
    for (const [pressed, keycode, , keysym] of await keys.drain(0.8)) {
        if (!pressed) {
            down.delete(keycode);
            continue;
        }
        down.set(keycode, keysym);
        if (keysym === XK_BACKSPACE) text.pop();
        else if (keysym < 0xFF00) text.push(([...down.values()].includes(XK_CONTROL_L) ? 'Ctrl+' : '') + String.fromCodePoint(keysym));
    }
    return { text: text.join(''), held: down.size };
}

/** Whether a plain field of this browser composes a dead key. */
async function composes(page: Page, display: string): Promise<boolean> {
    await page.setContent('<input id="field" style="position:fixed;inset:0">');
    await page.locator('#field').click();
    await press(display, '^ e');
    await sleep(300);
    return await page.locator('#field').inputValue() === 'ê';
}

for (const mode of ['websockets', 'webrtc']) {
    test(mode === 'websockets' ? 'ws' : 'wr', async () => {
        for (const tool of ['setxkbmap', 'xdotool']) if (onPath(tool) === null) throw new Error(`${tool} is not installed`);
        const res = new Checks(`dead-keys-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const session = await host.xvfb(1280, 720, ['-s', '0', '-dpms']);
            const desk = await host.xvfb(1280, 900, ['-s', '0', '-dpms']);
            spawnSync('setxkbmap', ['-display', session.display, 'us'], { timeout: 20_000 });
            const layout = spawnSync('setxkbmap', ['-display', desk.display, 'de'], { timeout: 20_000 });
            res.check('the browser has the German layout', layout.status === 0);
            const { url } = await host.start({ label: mode, mode, display: session.display });
            const keys = new X11Keys(session.display);
            await keys.focused();
            const browser = await chromium.launch({
                headless: false, executablePath: process.env.E2E_CHROME || undefined,
                args: ['--no-sandbox', '--ozone-platform=x11', '--window-position=0,0', '--window-size=1280,900'],
                env: { ...process.env, DISPLAY: desk.display, GTK_IM_MODULE: '' },
            });
            try {
                const context = await browser.newContext({ viewport: null });
                await context.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
                const plain = await context.newPage();
                const composing = await composes(plain, desk.display);
                await plain.close();
                const page = await context.newPage();
                await page.goto(`${url}/`, { waitUntil: 'load' });
                res.check('video flowing', Boolean(await (mode === 'websockets' ? waitWsVideo(page, 30) : waitWrVideo(page))));
                xdotool(desk.display, 'mousemove', '640', '500', 'click', '1');
                await sleep(500);
                for (const keysOnly of [false, true]) {
                    const label = keysOnly ? 'keys only' : 'keys and composed text';
                    if (!keysOnly && !composing) {
                        res.skip(label, 'this browser composes no dead key in a text field');
                        continue;
                    }
                    await page.evaluate((value) => { window.postMessage({ type: 'setKeyboardKeysOnly', value }, window.location.origin); }, keysOnly);
                    await sleep(300);
                    for (const [sequence, wanted] of SEQUENCES) {
                        await keys.drain(0.1);
                        await press(desk.display, `a ${sequence}`);
                        const { text, held } = await arrived(keys);
                        res.check(`${label}: ${sequence} types ${wanted.slice(1)}`, text === wanted && held === 0, `${JSON.stringify(text)}, ${held} held`);
                    }
                }
            } finally {
                await browser.close();
            }
            keys.close();
            await desk.release();
            await host.stop();
            await session.release();
        } finally {
            await host.close();
        }
        res.finish();
    });
}
