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
import { named } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { Agent } from '../lib/mcp.ts';
import { launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';
import { hasFields } from '../../web/selkies-web-core/lib/narrow.ts';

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

            await (await named(page, 'Pause', true)).click();
            await notice('The agents are paused').waitFor({ timeout: 5000 });
            const paused = agent.call('look');
            await sleep(1500);
            await (await named(page, 'Let them go on')).click();
            const resumed = await paused;
            res.check(`[${tag}] a pause holds its call until it is let go on`, !resumed.failed && resumed.ms > 1400, resumed);

            await sleep(3500);
            const text = 'y'.repeat(300);
            const typing = agent.call('type', { text });
            await sleep(1200);
            await (await named(page, 'Pause', true)).click();
            await notice('The agents are paused').waitFor({ timeout: 5000 });
            await sleep(1500);
            await (await named(page, 'Let them go on')).click();
            const typedOn = await typing;
            res.check(`[${tag}] a pause holds a text that is being typed, which goes on after it`, !typedOn.failed && typedOn.ms > 6000, typedOn);

            const long = agent.call('shell', { command: 'sleep 60', timeout: 60 });
            await sleep(4000);
            await (await named(page, 'Stop', true)).click();
            const ended = await long;
            await notice('The agents are stopped').waitFor({ timeout: 5000 });
            const after = await agent.call('look');
            res.check(`[${tag}] a stop ends the call under way and refuses the next`, ended.failed && ended.ms < 15_000 && after.failed && after.ms < 1000, { ended, after });
            await (await named(page, 'Let them go on')).click();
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
