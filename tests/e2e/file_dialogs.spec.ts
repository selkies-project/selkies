/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The session's file dialogs answered from the browser (`file_dialogs`), end
// to end. An application's portal call (the suites' `portal-call` on the
// session bus) raises the dashboard's prompt. An open answered with a file
// picked in the page hands the application the uploaded bytes; a save accepted
// in the page reaches the browser with what the application wrote; a cancel
// answers the application cancelled. The session bus is the suite's
// own, which starts no installed portal.
//
// Session files answers either from the session's file manager folder: an
// open hands the application the file there, a save the path picked there.
// A dialog waiting while the page reloads shows on the reloaded page. A
// taken save's folder goes; an opened file's stays for its application until
// the next run, which clears it. After two refusals in a row an end to the
// dialogs is offered, and the Files dialog takes it back. A page with no dashboard declines, so its
// dialogs are cancelled at once rather than left to the timeouts.
//
// websockets: the window manager's portal, on X11, the sidebar layout, a
// browser with a save picker (the save goes into the file picked there, and
// closing the picker cancels).
// webrtc: the same with the sidebar hidden and no save picker (the save comes
// down as a download).
// wayland: the server's compositor, over websockets, the edge layout, a save
// picker.
// alone: no window manager, the server's own portal, over websockets, the
// toolbar layout, no save picker.
// rust: as websockets, on the Rust interface.
import { type ChildProcess, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { isRecord } from '../../web/selkies-web-core/lib/narrow.ts';
import { Checks } from '../lib/checks.ts';
import { control, named, sidebarSection } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin } from '../lib/host.ts';
import { layoutEnv, RUST } from '../lib/rust-interface.ts';
import { launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** A session bus of the suite's own, which activates nothing. */
async function privateBus(): Promise<{ address: string; stop: () => void }> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-dialogs-bus-'));
    const config = join(dir, 'session.conf');
    writeFileSync(config, `<busconfig><type>session</type><listen>unix:tmpdir=${dir}</listen>`
        + '<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy></busconfig>');
    const daemon = spawn('dbus-daemon', [`--config-file=${config}`, '--nofork', '--print-address=1'], { stdio: ['ignore', 'pipe', 'inherit'] });
    const address = await new Promise<string>((resolve, reject) => {
        createInterface({ input: daemon.stdout }).once('line', (line) => resolve(line.trim()));
        daemon.once('error', reject);
    });
    return { address, stop: () => { daemon.kill(); rmSync(dir, { recursive: true, force: true }); } };
}

/** An application's dialog: `asked` once the call returned, then the portal's answer. */
function application(bus: string, args: string[]): { asked: Promise<void>; answer: Promise<{ code: number; uris: string[] }>; process: ChildProcess } {
    const process = spawn(suitesBin('portal-call'), args, { env: { ...globalThis.process.env, DBUS_SESSION_BUS_ADDRESS: bus }, stdio: ['ignore', 'pipe', 'inherit'] });
    const lines = createInterface({ input: process.stdout });
    let asked!: () => void;
    const askedPromise = new Promise<void>((resolve) => { asked = resolve; });
    const answer = new Promise<{ code: number; uris: string[] }>((resolve, reject) => {
        lines.on('line', (line) => {
            if (line === 'asked') asked();
            else resolve(answerOf(line));
        });
        process.once('exit', (code) => reject(new Error(`portal-call exited ${code}`)));
    });
    return { asked: askedPromise, answer, process };
}

/** The portal's answer `portal-call` printed. */
function answerOf(line: string): { code: number; uris: string[] } {
    const value: unknown = JSON.parse(line);
    if (!isRecord(value) || typeof value.code !== 'number' || !Array.isArray(value.uris)) throw new Error(`not an answer: ${line}`);
    return { code: value.code, uris: value.uris.filter((u): u is string => typeof u === 'string') };
}

// The browser's save picker as a page script stands it in: the file it gives
// is a real one, in the origin's private file system, which the test reads.
const PICKER_JS = `window.__picked = [];
window.showSaveFilePicker = async (options) => {
    window.__picked.push(options.suggestedName);
    return (await navigator.storage.getDirectory()).getFileHandle(options.suggestedName, { create: true });
};`;
const PICKER_CLOSED_JS = 'window.showSaveFilePicker = () => Promise.reject(new DOMException("closed", "AbortError"));';
// A browser with no save picker, as Firefox and Safari are.
const NO_PICKER_JS = 'window.showSaveFilePicker = undefined;';
const READ_PICKED_JS = `async (name) => {
    try {
        return await (await (await (await navigator.storage.getDirectory()).getFileHandle(name)).getFile()).text();
    } catch {
        return '';
    }
}`;

/** The path a `file://` URI names. */
const pathOf = (uri: string): string => decodeURIComponent(new URL(uri).pathname);

/** The prompt's button named `name`, once it shows. */
async function button(page: Page, name: string) {
    const control = page.getByRole('dialog').getByRole('button', { name });
    await control.waitFor({ timeout: 15000 });
    return control;
}

interface Round { mode: string; wayland: boolean; wm: boolean; ui: Record<string, string>; picker: boolean }

async function round(host: Host, res: Checks, tag: string, { mode, wayland, wm, ui, picker }: Round): Promise<void> {
    const bus = await privateBus();
    const apps: ChildProcess[] = [];
    const files = realpathSync(mkdtempSync(join(tmpdir(), 'selkies-dialogs-files-')));
    writeFileSync(join(files, 'in session.txt'), 'session bytes');
    mkdirSync(join(files, 'sub'));
    const session = {
        SELKIES_FILE_DIALOGS: 'true', DBUS_SESSION_BUS_ADDRESS: bus.address, FILE_MANAGER_PATH: files, ...(wm ? { SELKIES_WM: 'true' } : {}),
    };
    const server = { label: tag, mode, wayland, env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, ...ui, ...session } };
    const waitVideo = (page: Page) => (mode === 'webrtc' ? waitWrVideo(page, 90) : waitWsVideo(page, 60));
    let openedFolder = '';
    try {
        const { url } = await host.start(server);
        const client = await launchClient(url, { mode });
        try {
            const { page } = client;
            res.check(`[${tag}] video flows`, Boolean(await waitVideo(page)), '');

            const open = application(bus.address, ['OpenFile', 'open1']);
            apps.push(open.process);
            await within(open.asked, 'the application', 15);
            const choose = await button(page, 'Choose from this computer');
            const [chooser] = await Promise.all([page.waitForEvent('filechooser'), choose.click()]);
            await chooser.setFiles({ name: 'picked file.txt', mimeType: 'text/plain', buffer: Buffer.from('picked bytes') });
            const opened = await within(open.answer, 'the portal', 30);
            const openedBytes = opened.uris.length === 1 ? readFileSync(pathOf(opened.uris[0]), 'utf8') : '';
            res.check(`[${tag}] an open hands the application the file picked in the page`,
                opened.code === 0 && opened.uris[0]?.endsWith('/picked%20file.txt') && openedBytes === 'picked bytes', opened);
            res.check(`[${tag}] and the prompt goes`, (await page.getByRole('dialog').count()) === 0, '');
            if (opened.uris.length === 1) openedFolder = dirname(pathOf(opened.uris[0]));

            await page.evaluate(picker ? PICKER_JS : NO_PICKER_JS);
            const save = application(bus.address, ['SaveFile', 'save1', 'report.txt']);
            apps.push(save.process);
            await within(save.asked, 'the application', 15);
            const download = picker ? null : page.waitForEvent('download', { timeout: 30000 });
            await (await button(page, 'Save to this computer')).click();
            const saved = await within(save.answer, 'the portal', 30);
            if (saved.code === 0 && saved.uris.length === 1) {
                const target = pathOf(saved.uris[0]);
                writeFileSync(`${target}.part`, 'written by the application');
                renameSync(`${target}.part`, target);
            }
            if (download) {
                const file = await download;
                const downloaded = readFileSync(await file.path(), 'utf8');
                res.check(`[${tag}] a save comes down with what the application wrote`,
                    saved.code === 0 && file.suggestedFilename() === 'report.txt' && downloaded === 'written by the application',
                    { saved, name: file.suggestedFilename(), downloaded });
            } else {
                let written = '';
                for (const until = Date.now() + 15000; Date.now() < until && written === '';) {
                    written = String(await page.evaluate(`(${READ_PICKED_JS})('report.txt')`));
                    if (written === '') await sleep(200);
                }
                const proposed = await page.evaluate('window.__picked');
                res.check(`[${tag}] a save goes into the file picked in the browser's save picker`,
                    saved.code === 0 && written === 'written by the application' && JSON.stringify(proposed) === '["report.txt"]',
                    { written, proposed, saved });

                await page.evaluate(PICKER_CLOSED_JS);
                const closed = application(bus.address, ['SaveFile', 'save2', 'other.txt']);
                apps.push(closed.process);
                await within(closed.asked, 'the application', 15);
                await (await button(page, 'Save to this computer')).click();
                const answer = await within(closed.answer, 'the portal', 30);
                res.check(`[${tag}] closing the save picker cancels the dialog`, answer.code === 1, answer);
            }
            const saveFolder = saved.uris.length === 1 ? dirname(pathOf(saved.uris[0])) : '';
            res.check(`[${tag}] and its folder goes once taken`, saveFolder !== '' && !existsSync(saveFolder), saveFolder);
            res.check(`[${tag}] while the opened file stays for its application`, existsSync(openedFolder), openedFolder);

            const cancel = application(bus.address, ['OpenFile', 'cancel1']);
            apps.push(cancel.process);
            await within(cancel.asked, 'the application', 15);
            await (await button(page, 'Cancel')).click();
            const cancelled = await within(cancel.answer, 'the portal', 30);
            res.check(`[${tag}] a cancel answers the application cancelled`, cancelled.code === 1 && cancelled.uris.length === 0, cancelled);

            const fromSession = application(bus.address, ['OpenFile', 'session1']);
            apps.push(fromSession.process);
            await within(fromSession.asked, 'the application', 15);
            await (await button(page, 'Session files')).click();
            await page.getByRole('option', { name: 'in session.txt' }).click();
            await (await button(page, 'Open')).click();
            const sessionOpen = await within(fromSession.answer, 'the portal', 30);
            res.check(`[${tag}] an open from the session's files hands the application that file`,
                sessionOpen.code === 0 && sessionOpen.uris.length === 1 && pathOf(sessionOpen.uris[0]) === join(files, 'in session.txt'), sessionOpen);

            const intoSession = application(bus.address, ['SaveFile', 'session2', 'kept.txt']);
            apps.push(intoSession.process);
            await within(intoSession.asked, 'the application', 15);
            await (await button(page, 'Session files')).click();
            await page.getByRole('option', { name: 'in session.txt' }).click();
            const replace = await button(page, 'Replace');
            res.check(`[${tag}] a name already there asks to replace it`,
                await replace.isVisible() && await page.getByText('in session.txt is already here').isVisible(), '');
            await page.getByRole('option', { name: 'sub/' }).click();
            await (await button(page, 'Save here')).click();
            const sessionSave = await within(intoSession.answer, 'the portal', 30);
            res.check(`[${tag}] a save into the session's files gets the path picked there`,
                sessionSave.code === 0 && sessionSave.uris.length === 1 && pathOf(sessionSave.uris[0]) === join(files, 'sub', 'in session.txt'),
                sessionSave);

            const reload = application(bus.address, ['OpenFile', 'reload1']);
            apps.push(reload.process);
            await within(reload.asked, 'the application', 15);
            await button(page, 'Cancel');
            await page.reload({ waitUntil: 'load' });
            await waitVideo(page);
            await (await button(page, 'Cancel')).click();
            const reloaded = await within(reload.answer, 'the portal', 30);
            res.check(`[${tag}] a dialog waiting through a reload shows on the reloaded page`, reloaded.code === 1, reloaded);

            const never = 'No more from this session';
            const offers: number[] = [];
            for (const [name, press] of [['again1', 'Cancel'], ['again2', never]]) {
                const asks = application(bus.address, ['OpenFile', name]);
                apps.push(asks.process);
                await within(asks.asked, 'the application', 15);
                await button(page, 'Cancel');
                offers.push(await page.getByRole('dialog').getByRole('button', { name: never }).count());
                await (await button(page, press)).click();
                await within(asks.answer, 'the portal', 30);
            }
            res.check(`[${tag}] an end to the dialogs is offered after two refusals in a row`, JSON.stringify(offers) === '[0,1]', offers);
            const ended = application(bus.address, ['OpenFile', 'ended1']);
            apps.push(ended.process);
            const unasked = await within(ended.answer, 'the portal', 30);
            res.check(`[${tag}] and once taken the next is answered cancelled without a prompt`,
                unasked.code === 1 && (await page.getByRole('dialog').count()) === 0, unasked);

            // The sidebar's Files section opens the Files dialog, which takes it back.
            if (!('SELKIES_UI_LAYOUT' in ui) && !('SELKIES_UI_SHOW_SIDEBAR' in ui)) {
                await sidebarSection(page, 'Files');
                await (await control(page, '#files-content button:has-text("Download Files")')).click();
                await (await named(page, 'Let it ask again')).click();
                const says = page.getByText('You let this session ask for no more files.');
                const gone = await says.waitFor({ state: 'detached', timeout: 5000 }).then(() => true, () => false);
                await page.keyboard.press('Escape');
                const anew = application(bus.address, ['OpenFile', 'anew1']);
                apps.push(anew.process);
                await within(anew.asked, 'the application', 15);
                await (await button(page, 'Cancel')).click();
                const asked = await within(anew.answer, 'the portal', 30);
                res.check(`[${tag}] the Files dialog says that it is so and takes it back`, gone && asked.code === 1, asked);
            }
        } finally {
            await client.browser.close();
        }
        await host.stop();
        const again = await host.start({ label: `${tag}-again`, mode, wayland, env: session });
        for (const until = Date.now() + 5000; Date.now() < until && existsSync(openedFolder);) await sleep(100);
        res.check(`[${tag}] the next run clears what the last one opened`, openedFolder !== '' && !existsSync(openedFolder), openedFolder);
        const bare = await launchClient(again.url, { mode });
        try {
            await waitVideo(bare.page);
            const declined = application(bus.address, ['OpenFile', 'bare1']);
            apps.push(declined.process);
            const asked = Date.now();
            const answer = await within(declined.answer, 'the portal', 30);
            const seconds = (Date.now() - asked) / 1000;
            res.check(`[${tag}] a page without the dashboard declines, cancelling at once`, answer.code === 1 && seconds < 5, { answer, seconds });
        } finally {
            await bare.browser.close();
        }
    } finally {
        for (const app of apps) app.kill();
        await host.stop();
        bus.stop();
        rmSync(files, { recursive: true, force: true });
    }
}

const ROUNDS: Record<string, Round> = {
    websockets: { mode: 'websockets', wayland: false, wm: true, ui: {}, picker: true },
    webrtc: { mode: 'webrtc', wayland: false, wm: true, ui: { SELKIES_UI_SHOW_SIDEBAR: 'false' }, picker: false },
    wayland: { mode: 'websockets', wayland: true, wm: true, ui: { SELKIES_UI_LAYOUT: 'edge' }, picker: true },
    alone: { mode: 'websockets', wayland: false, wm: false, ui: { SELKIES_UI_LAYOUT: 'wish' }, picker: false },
    rust: { mode: 'websockets', wayland: false, wm: true, ui: layoutEnv(RUST), picker: true },
};

for (const [which, round_] of Object.entries(ROUNDS)) {
    test(which, async () => {
        const res = new Checks(`file-dialogs-${which}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await round(host, res, which, round_);
        } finally {
            await host.close();
        }
        res.finish();
    });
}
