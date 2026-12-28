/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// An agent from outside at a session's desktop, end to end: let in with a key
// of its own, it works a terminal over the Model Context Protocol while a
// controller's page watches.
//
// The page says who is at work, and its buttons pause the agent, let it go on,
// and stop it. The agent holds back while the page's user moves the pointer,
// types what it was asked to otherwise, sees pictures only where its key was
// made with them, and is out once its key is revoked. One that may only look is
// offered nothing that acts.
//
// websockets: on X11. webrtc: the same over WebRTC. wayland: the server's own
// compositor, over WebSockets.
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';
import { fields, hasFields, isRecord, type Fields } from '../../web/selkies-web-core/lib/narrow.ts';

const VERSION = '2026-07-28';

/** What one call of a tool came to. */
interface Outcome {
    text: string;
    failed: boolean;
    picture: boolean;
    ms: number;
}

interface Answer { status: number; result: Fields }

/** The objects of a list. */
const listed = (value: unknown): Fields[] => (Array.isArray(value) ? value.filter(isRecord) : []);

/** An agent's own client, which keeps nothing between its requests. */
class Agent {
    readonly #address: string;
    readonly #key: string;
    #last = 0;

    constructor(address: string, key: string) {
        this.#address = address;
        this.#key = key;
    }

    async ask(method: string, params: Record<string, unknown> = {}): Promise<Answer> {
        this.#last += 1;
        const response = await fetch(this.#address, {
            method: 'POST',
            headers: {
                Authorization: `Bearer ${this.#key}`, 'Content-Type': 'application/json', Accept: 'application/json, text/event-stream',
                'MCP-Protocol-Version': VERSION, 'Mcp-Method': method, ...(typeof params.name === 'string' ? { 'Mcp-Name': params.name } : {}),
            },
            body: JSON.stringify({
                jsonrpc: '2.0', id: this.#last, method,
                params: {
                    ...params,
                    _meta: {
                        'io.modelcontextprotocol/protocolVersion': VERSION, 'io.modelcontextprotocol/clientCapabilities': {},
                        'io.modelcontextprotocol/clientInfo': { name: 'agents.spec', version: '1' },
                    },
                },
            }),
        });
        const body: unknown = await response.json().catch(() => ({}));
        return { status: response.status, result: fields(fields(body).result) };
    }

    async tools(): Promise<string[]> {
        return listed((await this.ask('tools/list')).result.tools).map(({ name }) => String(name));
    }

    async call(name: string, args: Record<string, unknown> = {}): Promise<Outcome> {
        const began = Date.now();
        const { result } = await this.ask('tools/call', { name, arguments: args });
        const content = listed(result.content);
        return {
            text: content.map(({ text }) => (typeof text === 'string' ? text : '')).join('\n'), failed: result.isError !== false,
            picture: content.some(({ type, mimeType }) => type === 'image' && mimeType === 'image/png'), ms: Date.now() - began,
        };
    }
}

interface Round { mode: 'websockets' | 'webrtc'; wayland: boolean }

async function round(host: Host, res: Checks, tag: string, { mode, wayland }: Round): Promise<void> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-agents-'));
    const typed = join(dir, 'typed');
    let program = 0;
    try {
        const { url } = await host.start({
            label: tag, mode, wayland,
            env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_WM: 'true', SELKIES_PELORUS: 'true', SELKIES_PELORUS_MCP: 'true', SELKIES_COMMAND_ENABLED: 'true', XDG_CONFIG_HOME: dir },
        });
        const api = `${url.replace(/\/$/, '')}/api/pelorus`;
        const letIn = async (name: string, acts: boolean, sees: boolean): Promise<{ id: string; token: string }> => {
            const answer = await fetch(`${api}/agents`, { method: 'POST', body: JSON.stringify({ name, acts, sees }) });
            const made: unknown = await answer.json();
            if (!hasFields(made, { id: 'string', token: 'string' })) throw new Error(`no key for ${name}: ${JSON.stringify(made)}`);
            return { id: String(made.id), token: String(made.token) };
        };
        const { page, browser } = await launchClient(url, { mode });
        try {
            res.check(`[${tag}] video flows`, Boolean(await (mode === 'webrtc' ? waitWrVideo(page, 90) : waitWsVideo(page, 60))), '');
            const helper = await letIn('Helper', true, false);
            const looker = await letIn('Looker', false, true);
            const agent = new Agent(`${api}/mcp?screenshots=1`, helper.token);
            const watcher = new Agent(`${api}/mcp?screenshots=0`, looker.token);
            const started = await agent.call('shell', { command: `xterm -T Notes -e sh -c 'cat > ${typed}' >/dev/null 2>&1 & echo $!` });
            program = Number(/^\d+$/m.exec(started.text)?.[0] ?? 0);
            res.check(`[${tag}] an agent starts a program`, !started.failed, started);
            let seen = await agent.call('look');
            for (let i = 0; i < 40 && !seen.text.includes('Notes'); i++) {
                await sleep(250);
                seen = await agent.call('look');
            }
            const number = /#(\d+)[^\n]*Notes/.exec(seen.text)?.[1];
            res.check(`[${tag}] and sees its window`, number !== undefined, seen.text);

            const notice = (words: string) => page.getByText(words, { exact: false }).first();
            await notice('An agent is at work: Helper').waitFor({ timeout: 5000 });
            res.check(`[${tag}] the page says who is at work`, true, '');

            const offered = await watcher.tools();
            res.check(`[${tag}] one that may only look is offered nothing that acts`, offered.join() === 'look,wait', offered);
            const pictures = new Agent(`${api}/mcp`, looker.token);
            const shot = await pictures.call('screenshot');
            res.check(`[${tag}] a picture comes where the key was made with them, whatever the address asks`, shot.picture && !(await agent.tools()).includes('screenshot'), shot.text);

            await agent.call('look', { window: Number(number) });
            const line = `written by an agent ${'x'.repeat(250)}`;
            const wrote = await agent.call('type', { text: line, enter: true });
            const inFile = (): string => (existsSync(typed) ? readFileSync(typed, 'utf8').trim() : '');
            for (let i = 0; i < 20 && inFile() !== line; i++) await sleep(100);
            res.check(`[${tag}] what it types arrives whole`, !wrote.failed && inFile() === line, { wrote, inFile: inFile() });

            await page.mouse.move(500, 400);
            await page.mouse.move(520, 410);
            const held = await agent.call('key', { keys: 'Return' });
            res.check(`[${tag}] it holds back while the user has the pointer, and is told to look again`,
                held.failed && held.ms > 2000 && held.ms < 9000 && held.text.includes('Look again'), held);
            const free = await agent.call('key', { keys: 'Return' });
            res.check(`[${tag}] and acts once the user is still`, !free.failed, free);

            await page.getByRole('button', { name: 'Pause', exact: true }).click();
            await notice('The agents are paused').waitFor({ timeout: 5000 });
            const paused = agent.call('look');
            await sleep(1500);
            await page.getByRole('button', { name: 'Let them go on' }).click();
            const resumed = await paused;
            res.check(`[${tag}] a pause holds its call until it is let go on`, !resumed.failed && resumed.ms > 1400, resumed);

            await sleep(3500);
            const text = 'y'.repeat(300);
            const typing = agent.call('type', { text });
            await sleep(1200);
            await page.getByRole('button', { name: 'Pause', exact: true }).click();
            await notice('The agents are paused').waitFor({ timeout: 5000 });
            await sleep(1500);
            await page.getByRole('button', { name: 'Let them go on' }).click();
            const typedOn = await typing;
            res.check(`[${tag}] a pause holds a text that is being typed, which goes on after it`, !typedOn.failed && typedOn.ms > 6000, typedOn);

            const long = agent.call('shell', { command: 'sleep 60', timeout: 60 });
            await sleep(4000);
            await page.getByRole('button', { name: 'Stop', exact: true }).click();
            const ended = await long;
            await notice('The agents are stopped').waitFor({ timeout: 5000 });
            const after = await agent.call('look');
            res.check(`[${tag}] a stop ends the call under way and refuses the next`, ended.failed && ended.ms < 15_000 && after.failed && after.ms < 1000, { ended, after });
            await page.getByRole('button', { name: 'Let them go on' }).click();
            await notice('An agent is at work').waitFor({ timeout: 5000 });

            const waiting = agent.call('wait', { seconds: 30 });
            await sleep(500);
            await fetch(`${api}/agents/${helper.id}`, { method: 'DELETE' });
            const revoked = await waiting;
            const gone = await agent.ask('tools/list');
            res.check(`[${tag}] a revoked key ends its call and opens nothing`, revoked.failed && revoked.ms < 5000 && gone.status === 401, { revoked, status: gone.status });
        } finally {
            await browser.close();
        }
    } finally {
        await host.stop();
        // What an agent leaves in the background outlives the server; on the display it would cover the next suite's picture
        if (program) try { process.kill(program); } catch { /* it ended with its display */ }
        rmSync(dir, { recursive: true, force: true });
    }
}

const ROUNDS: Record<string, Round> = {
    websockets: { mode: 'websockets', wayland: false },
    webrtc: { mode: 'webrtc', wayland: false },
    wayland: { mode: 'websockets', wayland: true },
};

for (const [name, options] of Object.entries(ROUNDS)) {
    test(name, async () => {
        const res = new Checks(`agents-${name}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await round(host, res, name, options);
        } finally {
            await host.close();
        }
        res.finish();
    });
}
