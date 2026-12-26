/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A host with monitors of its own, stood in for on any other: the settings
 * such a host sends, laid over the server's as the core hands them to the
 * dashboard, and the display manager's routes, answered in the server's place.
 * The page to open is `/monitors.html`, which every build carries.
 * @module
 */
import type { BrowserContext } from '@playwright/test';

import { sleep } from './env.ts';

/** How long the stand-in takes to list and to save, long enough for a page to be seen waiting. */
const ANSWER_MS = 700;

/** What a test may set of the host. */
export interface HostMonitors {
    /** How many displays it has; three by default. */
    displays?: number;
    /** Whether the session is a virtual machine's, which has its own panel. */
    machine?: boolean;
    /** Leaves the grid's cells to the server; by default each opens an empty page. */
    liveCells?: boolean;
}

/**
 * Stand in for a host with monitors of its own on every page of `context`.
 * @param context The browser's context, before it opens the page.
 * @param host What the host has.
 */
export async function standInMonitors(context: BrowserContext, { displays = 3, machine = false, liveCells = false }: HostMonitors = {}): Promise<void> {
    const settings = JSON.stringify({ server_os: { value: 'windows' }, second_screen: { value: true }, display_count: { value: displays }, ...(machine ? { vm_controls: { value: true } } : {}) });
    await context.addInitScript({ content: `(() => { const post = window.postMessage.bind(window);
        window.postMessage = (message, ...rest) => post(message && message.type === 'serverSettings' ? { ...message, payload: { ...message.payload, ...${settings} } } : message, ...rest); })()` });
    if (!liveCells) await context.route((url) => url.searchParams.get('embed') === '1', (route) => route.fulfill({ contentType: 'text/html', body: '<title></title>' }));
    const driver = {
        supported: true, installed: true, online: true, editable: true, count: 1, minCount: 0, maxCount: 4,
        resolutions: [{ width: 1920, height: 1080, refreshRates: [60] }, { width: 2560, height: 1440, refreshRates: [60, 120] }],
        edid: { supported: true, mode: 'manual', profilePath: 'C:\\VirtualDisplayDriver', profileAvailable: true },
    };
    await context.route('**/api/displays**', async (route) => {
        const asked: unknown = route.request().method() === 'POST' ? route.request().postDataJSON() : {};
        const { edidMode, ...rest } = { edidMode: driver.edid.mode, ...(asked !== null && typeof asked === 'object' ? asked : {}) };
        Object.assign(driver, rest);
        driver.edid.mode = edidMode;
        await sleep(ANSWER_MS);
        await route.fulfill({ json: {
            status: 'ok', supported: true, driver,
            displays: Array.from({ length: displays }, (_, i) => ({
                id: i ? `display${i + 1}` : 'primary', number: i + 1, name: `\\\\.\\DISPLAY${i + 1}`, adapter: i ? 'Virtual Display Driver' : 'Display Adapter',
                virtualDisplay: i > 0, primary: i === 0, width: 1920, height: 1080, x: 1920 * i, y: 0,
            })),
        } });
    });
}
