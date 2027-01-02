/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * How a page hands on what an agent asks its user, and the answer
 * (lib/agents.ts): a question reaches the dashboards whole or not at all, a
 * press counts once the question has been there for a second and names it, and
 * none goes to the server for one that is gone or that is not the one shown.
 * The window and its clock are stand-ins.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { agentsOf, createAgents } from '../../web/selkies-web-core/lib/agents.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [agent-question] ${label}  ${JSON.stringify(detail)}`);
}

let now = 5000;
const posted: unknown[] = [];
const page = { location: { origin: 'https://desk.example' }, postMessage: (message: unknown) => { posted.push(message); } };
Object.defineProperty(globalThis, 'window', { value: page, configurable: true });
Object.defineProperty(globalThis, 'performance', { value: { now: () => now }, configurable: true });

const sent: string[] = [];
const agents = createAgents((message) => { sent.push(message); });
const asks = (id: string): Record<string, unknown> => ({ state: 'working', names: ['Helper'], question: { id, name: 'Helper', kind: 'confirm', text: '<b>Go?</b>' } });
const press = (action: string, id: unknown): string[] => {
    sent.length = 0;
    agents.control({ type: 'agentControl', action, id });
    return [...sent];
};

agents.receive(asks('a'));
check('a question is handed on as it was written', agentsOf(posted.at(-1)).question?.text === '<b>Go?</b>', posted.at(-1));
check('a press that comes with it counts for nothing', press('yes', 'a').length === 0);
now += 900;
agents.receive(asks('a'));
now += 150;
check('one a second later answers it, told again or not', press('yes', 'a').join() === 'agent,yes,a', sent);
check('a no does too', press('no', 'a').join() === 'agent,no,a', sent);
check('an answer to another question does not go', press('yes', 'b').length === 0 && press('yes', undefined).length === 0);
agents.receive(asks('b'));
check('the next one waits for its own second', press('yes', 'b').length === 0);
now += 1100;
check('and takes its own answer', press('yes', 'b').join() === 'agent,yes,b' && press('yes', 'a').length === 0);
check('the agents are paused whatever is asked', press('pause', undefined).join() === 'agent,pause', sent);
agents.receive({ state: 'working', names: ['Helper'] });
check('one that is gone takes none', press('yes', 'b').length === 0 && agentsOf(posted.at(-1)).question === null);
agents.receive(asks('c'));
agents.disconnected();
now += 2000;
check('nor one of a server out of reach', press('yes', 'c').length === 0 && agentsOf(posted.at(-1)).question === null);
for (const broken of [3, {}, { id: 'a', name: 'A', kind: 'password', text: 'x' }, { id: 'a', name: 'A', kind: 'help' }]) {
    check('what is no whole question is none', agentsOf({ state: 'working', names: [], question: broken }).question === null, broken);
}

process.exit(failed ? 1 : 0);
