/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Large clipboard (multipart) parity: push a ~2 MB text payload from the X
// server to the page (server->client), on both transports. Confirms the
// multipart chunked path carries a payload of many chunks whole.
//
// The other way over a slow uplink, where a large copy takes seconds: a newer
// copy made meanwhile, on this computer or in the session, is what the session
// holds in the end, also where it is what the session held before, and the
// dashboard's clipboard box, clicked and left as it was, ends no image upload.
// The uplink is the bwrelay program over WebSockets, and over WebRTC UDP
// relays in this process, which the page reaches the server through alone;
// cutting those while the dashboard sends an image makes the page reconnect in
// place, and a copy made after that still reaches the session.
import { type ChildProcess, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';

import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { pickClipboardImage } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin } from '../lib/host.ts';
import { type Client, launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';
import { makeRelay, Shaper, SHAPED_JS, type Relay } from '../lib/udprelay.ts';

for (const mode of ['websockets', 'webtransport', 'webrtc']) {
    test(mode, async () => {
        const res = new Checks(`bigclip-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const { url } = await host.start({ label: mode, mode });
            const client = await launchClient(url, { mode });
            try {
                const { page } = client;
                const info = mode === 'webrtc' ? await waitWrVideo(page, 45) : await waitWsVideo(page);
                res.check('video up', info !== null, info);
                await sleep(1500);
                const big = `BIGCLIP-${'x'.repeat(2 * 1024 * 1024)}`;
                const owner = await host.ownClipboard(big);
                await page.waitForTimeout(3500);
                const got = await within(page.evaluate('window.__clipMsgs.map(m => ({text: m.text, t: m.totalLength}))'));
                await owner.release();
                // The live text is posted as a truncated preview (bounded
                // memory in the dashboard); the authoritative signal is
                // totalLength and the real browser clipboard holding the full
                // payload.
                const lengths = (Array.isArray(got) ? got : []).map((g): unknown => (g !== null && typeof g === 'object' ? Reflect.get(g, 't') : undefined));
                const okLen = lengths.some((t) => typeof t === 'number' && t >= 2_000_000);
                let local = '';
                try {
                    const read = await within(page.evaluate('navigator.clipboard.readText()'));
                    local = typeof read === 'string' ? read : '';
                } catch (e) {
                    process.stdout.write(`clipboard read err: ${String(e).slice(0, 80)}\n`);
                }
                const okLocal = local.startsWith('BIGCLIP-') && local.length >= 2_000_000;
                res.check('server->client large clipboard totalLength arrives', okLen, `totalLengths ${JSON.stringify(lengths)}`);
                res.check('server->client large clipboard lands in navigator.clipboard', okLocal, `local len ${local.length}`);
                await sleep(500);
            } finally {
                await client.browser.close();
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}

const RELAY_PORT = Number(process.env.E2E_CLIPBOARD_PORT ?? '18217');
const UP_KBIT = 10_000;
/** Random bytes, so nothing on the way compresses them, sent as base64 text. */
const LARGE_BYTES = 6_000_000;
/**
 * How long the large copy takes up the line: its text is base64, and the
 * page sends text chunks in base64 again. Waiting twice that lets its end
 * land on a page that does not stop it.
 */
const LARGE_SEND_MS = (LARGE_BYTES * 4 / 3 * 4 / 3 * 8) / UP_KBIT;

for (const mode of ['websockets', 'webrtc'] as const) {
    test(`uplink-${mode}`, async () => {
        const res = new Checks(`bigclip-uplink-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        const env = { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default' };
        const { port, url } = await host.start({
            label: `uplink-${mode}`, mode,
            env: mode === 'webrtc' ? { ...env, SELKIES_STUN_HOST: '', SELKIES_TURN_REST_URI: '' } : env,
        });
        let bwrelay: ChildProcess | null = null;
        const relays: Relay[] = [];
        try {
            let client: Client;
            if (mode === 'websockets') {
                bwrelay = spawn(suitesBin('bwrelay'), [String(RELAY_PORT), String(port), '50000', String(UP_KBIT)], { stdio: 'ignore' });
                await sleep(500);
                client = await launchClient(`http://127.0.0.1:${RELAY_PORT}`, { mode });
            } else {
                const up = new Shaper(UP_KBIT * 1000);
                const down = new Shaper();
                client = await launchClient(url, {
                    mode,
                    prepare: async (context) => {
                        await context.exposeFunction('__shapedRelay', async (address: string, relayPort: number) => {
                            const relay = await makeRelay([address, Number(relayPort)], up, down);
                            relays.push(relay);
                            return relay.address;
                        });
                        await context.addInitScript({ content: SHAPED_JS });
                    },
                });
            }
            try {
                const { page } = client;
                res.check('video up', await (mode === 'websockets' ? waitWsVideo(page) : waitWrVideo(page, 45)) !== null);
                await sleep(1500);
                /** Copies in another window, then comes back to the page. */
                const copy = (text: string): Promise<void> => within(page.evaluate(async (t) => {
                    await navigator.clipboard.writeText(t);
                    window.dispatchEvent(new Event('focus'));
                }, text));
                const held = async (): Promise<string> => (await host.x11Clipboard() ?? '').slice(0, 20);
                const holds = async (text: string, timeoutS: number): Promise<boolean> => {
                    for (const end = Date.now() + timeoutS * 1000; Date.now() < end; await sleep(250)) if (await held() === text) return true;
                    return false;
                };
                for (const [what, newer] of [['a newer copy', 'newer'], ['copying again what the session holds', 'held before']] as const) {
                    await copy(newer === 'newer' ? 'start' : newer);
                    const ready = await holds(newer === 'newer' ? 'start' : newer, 10);
                    await copy(randomBytes(LARGE_BYTES).toString('base64'));
                    await sleep(1000);
                    await copy(newer);
                    await sleep(2 * LARGE_SEND_MS);
                    const after = await held();
                    res.check(`${what} outlasts a large one still being sent`, ready && after === newer, `ready=${ready} after="${after}"`);
                }
                {
                    const inSession = 'made in the session';
                    await copy('start');
                    const ready = await holds('start', 10);
                    const large = randomBytes(LARGE_BYTES).toString('base64');
                    await copy(large);
                    await sleep(1000);
                    const owner = await host.ownClipboard(inSession);
                    await sleep(2 * LARGE_SEND_MS);
                    const after = await held();
                    await owner.release();
                    res.check('a copy made in the session outlasts a large one still being sent', ready && after === inSession, `ready=${ready} after="${after}"`);
                    await copy(large);
                    const again = await holds(large.slice(0, 20), 2 * LARGE_SEND_MS / 1000);
                    res.check('... and the large one copied again reaches the session', again, `held="${await held()}"`);
                }
                // A copy made here leaves the box showing older text than the session holds.
                await copy('start');
                const ready = await holds('start', 10);
                const picked = await pickClipboardImage(page, 'default', { name: 'large.png', mimeType: 'image/png', buffer: randomBytes(LARGE_BYTES) });
                await page.locator('#dashboardClipboardTextarea').first().click();
                await within(page.evaluate(() => { if (document.activeElement instanceof HTMLElement) document.activeElement.blur(); }));
                await sleep(2 * LARGE_SEND_MS);
                const after = await held();
                res.check('an image still being sent outlasts the clipboard box left as it was', ready && picked && after !== 'start', `ready=${ready} picked=${picked} after="${after}"`);
                if (mode === 'webrtc') {
                    // The media path drops while the dashboard sends an image, and the page reconnects in place.
                    const sending = await pickClipboardImage(page, 'default', { name: 'cut.png', mimeType: 'image/png', buffer: randomBytes(LARGE_BYTES) });
                    await sleep(1000);
                    for (const relay of relays.splice(0)) relay.close();
                    for (const end = Date.now() + 60_000; Date.now() < end && relays.length === 0;) await sleep(250);
                    const back = relays.length > 0 && await waitWrVideo(page, 45) !== null;
                    await sleep(2000);
                    await copy('after the reconnect');
                    const arrived = await holds('after the reconnect', 15);
                    res.check('a copy made after a reconnect in place reaches the session', sending && back && arrived, `sending=${sending} back=${back} held="${await held()}"`);
                }
            } finally {
                await client.browser.close();
            }
        } finally {
            bwrelay?.kill();
            for (const relay of relays) relay.close();
            await host.close();
        }
        res.finish();
    });
}
