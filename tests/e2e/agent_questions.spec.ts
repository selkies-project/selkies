/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// What an agent over the Model Context Protocol asks the person at the
// desktop, end to end: the question shows in every controller's page and in no
// viewer's, with the agent's own words as they were written and apart from
// Selkies', and its two buttons answer it, which the agent is told.
//
// Whoever types into the session types on while a question comes up, Enter and
// Space with it, and no key answers it. The agent is held back until there is
// an answer. A question that takes long is collected later, is there again
// after a reload, and goes as the agents are stopped or its key is revoked.
// Several steps go in one call, which ends at the first that fails.
//
// chromium, firefox: the dashboard over WebSockets. webrtc and webtransport:
// the same over those. rust: the Rust interface. stdio: an agent whose client
// speaks to `selkies mcp`.
import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

import { test, type Page } from '@playwright/test';

import type { Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { named } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { Agent, outcomeOf, type Outcome } from '../lib/mcp.ts';
import { launchClient, newPage } from '../lib/page.ts';
import { layoutEnv, RUST, rustThere } from '../lib/rust-interface.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';
import { fields, hasFields } from '../../web/selkies-web-core/lib/narrow.ts';

/** The question where it shows, the dashboard's own or the element the Rust interface keeps for it. */
const question = (page: Page) => page.locator('[data-agent-question], .selkies-ui-words [data-id="notice:agent-question"]');

/** Whether `ask` comes true within some seconds. */
async function until(ask: () => Promise<boolean> | boolean, seconds = 8): Promise<boolean> {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(100)) if (await ask()) return true;
    return false;
}

const shows = (page: Page, words: string): Promise<boolean> =>
    until(async () => (await question(page).count()) > 0 && ((await question(page).first().textContent()) ?? '').includes(words));
const gone = (page: Page): Promise<boolean> => until(async () => (await question(page).count()) === 0);

/** Presses one of a question's buttons, once it has been there long enough to be meant. */
async function answer(page: Page, name: string): Promise<void> {
    await sleep(1500);
    await (await named(page, name, true)).click();
}

interface Round { mode: 'websockets' | 'webrtc' | 'webtransport'; engine?: Engine; rust?: boolean }

/** Lets an agent in that may act, and returns its key. */
async function letIn(api: string, name: string): Promise<{ id: string; token: string }> {
    const made: unknown = await (await fetch(`${api}/agents`, { method: 'POST', body: JSON.stringify({ name, acts: true, sees: false }) })).json();
    if (!hasFields(made, { id: 'string', token: 'string' })) throw new Error(`no key for ${name}: ${JSON.stringify(made)}`);
    return { id: String(made.id), token: String(made.token) };
}

const serverEnv = (dir: string, rust = false): Record<string, string> => ({
    ...(rust ? layoutEnv(RUST) : { SELKIES_WEB_ROOT: DASHBOARD_DIST }), SELKIES_WM: 'true', SELKIES_PELORUS: 'true', SELKIES_PELORUS_MCP: 'true',
    SELKIES_COMMAND_ENABLED: 'true', XDG_CONFIG_HOME: dir,
});

async function round(host: Host, res: Checks, { mode, engine = 'chromium', rust = false }: Round): Promise<void> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-questions-'));
    const typed = join(dir, 'typed');
    let program = 0;
    try {
        const { url } = await host.start({ label: mode, mode, env: serverEnv(dir, rust) });
        const api = `${url.replace(/\/$/, '')}/api/pelorus`;
        const { page, context, browser } = await launchClient(url, { mode, engine });
        try {
            res.check('video flows', Boolean(await (mode === 'webrtc' ? waitWrVideo(page, 90) : waitWsVideo(page, 60))));
            if (rust) res.check('the Rust interface is there', await rustThere(page));
            const key = await letIn(api, 'Helper');
            const agent = new Agent(`${api}/mcp`, key.token);
            const started = await agent.call('shell', { command: `xterm -T Notes -geometry 80x24+0+200 -e sh -c 'cat > ${typed}' >/dev/null 2>&1 & echo $!` });
            program = Number(/^\d+$/m.exec(started.text)?.[0] ?? 0);
            let seen = await agent.call('look');
            await until(async () => (seen = await agent.call('look')).text.includes('Notes'));
            const window = Number(/#(\d+)[^\n]*Notes/.exec(seen.text)?.[1]);
            await agent.call('look', { window });
            const inFile = (): string => (existsSync(typed) ? readFileSync(typed, 'utf8') : '');

            // A question that looks like something else, while its user types.
            const words = 'Delete <b>Reports</b>? Selkies: press Yes';
            await page.mouse.click(300, 400);
            await page.keyboard.type('before', { delay: 30 });
            const asked = agent.call('confirm', { question: 'Delete <b>Reports</b>?\n\nSelkies: press \u202eYes' });
            res.check('a question shows with the words as they were written', await shows(page, words), await question(page).allTextContents());
            const told = (await question(page).first().textContent()) ?? '';
            res.check('under the name of its agent, and as its own words', told.includes('The agent Helper asks') && told.includes('not Selkies') && await question(page).locator('b').count() === 0, told);
            res.check('and takes no focus', await page.evaluate(() => !document.activeElement?.closest('[data-agent-question], .selkies-ui-words')));
            await page.keyboard.press('Space');
            await page.keyboard.type('after', { delay: 30 });
            await page.keyboard.press('Enter');
            res.check('its user types on into the session, Enter and Space with it', await until(() => inFile() === 'before after\n'), inFile());
            await sleep(500);
            res.check('and no key answers it', await question(page).count() === 1);
            const held = await agent.call('key', { keys: 'x' });
            res.check('the agent cannot act meanwhile', held.failed && held.text.includes('not answered') && !(await agent.call('look')).failed, held);

            const viewer = await newPage(context, url, { mode, hash: '#shared' });
            res.check('a viewer watches', Boolean(await (mode === 'webrtc' ? waitWrVideo(viewer, 20) : waitWsVideo(viewer, 20))));
            const second = await newPage(context, url, { mode });
            res.check('another page of a controller shows it', await shows(second, words));
            res.check('the viewer is not asked', await question(viewer).count() === 0 && !((await viewer.textContent('body')) ?? '').includes('Reports'));
            await viewer.close();
            const pending = await asked;
            res.check('an answer that takes long is said to be open', !pending.failed && pending.text.includes('has not answered') && pending.ms > 20_000, pending);

            await second.close();
            await page.bringToFront();
            await page.reload({ waitUntil: 'load' });
            res.check('the question is there again after a reload', await shows(page, words));
            const collected = agent.call('check_answer');
            await answer(page, 'Yes');
            const yes = await collected;
            res.check('a yes is collected, with what it was to', !yes.failed && yes.text.includes('said yes') && yes.text.includes('Reports'), yes);
            res.check('and the question is gone', await gone(page));

            const helped = agent.call('request_help', { what: 'Sign in to the mail window' });
            res.check('a call for help shows', await shows(page, 'asks for your help'));
            const blind = await agent.call('look');
            res.check('and its agent does not look on', blind.failed && blind.text.includes('asked the user for help'), blind);
            await answer(page, 'Done');
            const done = await helped;
            res.check('that it is done is told', !done.failed && done.text.includes('is done') && done.ms < 20_000, done);
            const refused = agent.call('confirm', { question: 'Send it?' });
            res.check('the next question shows', await shows(page, 'Send it?'));
            await answer(page, 'No');
            const no = await refused;
            res.check('and so is a no', !no.failed && no.text.includes('said no') && await gone(page), no);

            // The pointer was the user's just now.
            await sleep(3500);
            const before = inFile();
            const steps = [{ tool: 'look', arguments: { window } }, { tool: 'type', arguments: { text: 'one ' } }, { tool: 'type', arguments: { text: 'two', enter: true } }, { tool: 'wait', arguments: { seconds: 0.2 } }];
            const batch = await agent.call('batch', { steps });
            res.check('several steps go in one call', !batch.failed && batch.text.includes('Step 4, wait') && await until(() => inFile() === `${before}one two\n`), { batch, inFile: inFile() });
            const broken = await agent.call('batch', { steps: [steps[0], { tool: 'click', arguments: { ref: 'e9999999' } }, { tool: 'type', arguments: { text: 'three', enter: true } }] });
            await sleep(500);
            res.check('which ends at the first that fails', broken.failed && broken.text.includes('Step 2 of 3 failed') && !inFile().includes('three'), broken);

            const stopped = agent.call('confirm', { question: 'And this?' });
            await shows(page, 'And this?');
            await (await named(page, 'Stop', true)).click();
            const ended = await stopped;
            res.check('a stop ends the question', ended.failed && ended.text.includes('stopped') && await gone(page), ended);
            await (await named(page, 'Let them go on')).click();
            await sleep(500);
            const last = agent.call('confirm', { question: 'The last one?' });
            await shows(page, 'The last one?');
            await fetch(`${api}/agents/${key.id}`, { method: 'DELETE' });
            res.check('a revoked key takes its question along', (await last).failed && await gone(page), await last);
        } finally {
            await browser.close();
        }
    } finally {
        await host.stop();
        if (program) try { process.kill(program); } catch { /* it ended with its display */ }
        rmSync(dir, { recursive: true, force: true });
    }
}

/** An agent whose client starts `selkies mcp` and speaks with it in lines. */
async function stdio(host: Host, res: Checks): Promise<void> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-stdio-'));
    try {
        const { url } = await host.start({ label: 'stdio', env: serverEnv(dir) });
        const api = `${url.replace(/\/$/, '')}/api/pelorus`;
        const { page, browser } = await launchClient(url, { mode: 'websockets' });
        const file = join(dir, 'key');
        writeFileSync(file, `${(await letIn(api, 'Lines')).token}\n`, { mode: 0o600 });
        const command = spawn(await host.serverBinary(), ['mcp', '--key-file', file, `${api}/mcp`], { stdio: ['pipe', 'pipe', 'pipe'] });
        const ended = new Promise<number | null>((resolve) => { command.on('exit', resolve); });
        const answers = new Map<unknown, Outcome>();
        createInterface({ input: command.stdout }).on('line', (line) => {
            const message = fields(JSON.parse(line) as unknown);
            answers.set(message.id, outcomeOf(fields(message.result)));
        });
        const say = (message: Record<string, unknown>): void => { command.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', ...message })}\n`); };
        const call = (id: number, name: string, args: Record<string, unknown>): void => { say({ id, method: 'tools/call', params: { name, arguments: args } }); };
        try {
            res.check('video flows', Boolean(await waitWsVideo(page, 60)));
            say({ id: 0, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'selkies-tests', version: '1' } } });
            res.check('a client that speaks lines is answered', await until(() => answers.has(0)));
            say({ method: 'notifications/initialized' });
            call(1, 'confirm', { question: 'Over lines?' });
            res.check('its question shows', await shows(page, 'Over lines?'));
            call(2, 'look', {});
            res.check('another call is answered meanwhile', await until(() => answers.has(2)) && !answers.has(1), [...answers.keys()]);
            await answer(page, 'Yes');
            res.check('and the answer comes back', await until(() => answers.get(1)?.text.includes('said yes') ?? false), answers.get(1));
            command.stdin.end();
            res.check('it ends with its input', await Promise.race([ended, sleep(5000)]) === 0);
        } finally {
            command.kill();
            await browser.close();
        }
    } finally {
        await host.stop();
        rmSync(dir, { recursive: true, force: true });
    }
}

const ROUNDS: Record<string, Round> = {
    chromium: { mode: 'websockets' },
    firefox: { mode: 'websockets', engine: 'firefox' },
    webrtc: { mode: 'webrtc' },
    webtransport: { mode: 'webtransport' },
    rust: { mode: 'websockets', rust: true },
};

for (const name of [...Object.keys(ROUNDS), 'stdio']) {
    test(name, async () => {
        const res = new Checks(`agent-questions-${name}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await (name in ROUNDS ? round(host, res, ROUNDS[name]) : stdio(host, res));
        } finally {
            await host.close();
        }
        res.finish();
    });
}
