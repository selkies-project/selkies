/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A page's `pagePing` (lib/page-ping.ts), driven as plain logic: the pings a
 * core keeps, and the socket worker's source over a stand-in WebSocket.
 *
 * Pinned for the pings: a reply goes to the window that asked, with its own
 * `id`, once; `closed` answers one asked with no connection, and everything
 * outstanding when the connection is dropped or the page unloads, after which
 * a late echo answers nothing; past PINGS_MAX a ping is neither sent nor
 * answered. Pinned for the worker: a ping and the busy probe are numbered
 * apart on one counter, so neither's echo is taken for the other's, and a new
 * socket answers no ping of the old one.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { type Fields, fields, numberOr } from '../../web/selkies-web-core/lib/narrow.ts';
import { createPagePings, PINGS_MAX } from '../../web/selkies-web-core/lib/page-ping.ts';
import { CORE, post, readSource, startWorker, workerSource, type WorkerScope } from './core_source.ts';
import { standIn } from './stand_in.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, got: unknown, want: unknown): void {
    const ok = JSON.stringify(got) === JSON.stringify(want);
    if (ok) passed++;
    else failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [page-ping] ${label}  ${JSON.stringify(ok ? got : { got, want })}`);
}

let clock = 1000;
const ticks: (() => void)[] = [];
let unload = (): void => {};
Object.assign(globalThis, {
    performance: { now: () => clock, timeOrigin: 0 },
    setInterval: (fn: () => void): number => ticks.push(fn),
    clearInterval: (): void => {},
    window: {
        location: { origin: 'https://core' },
        addEventListener: (type: string, fn: () => void): void => { if (type === 'pagehide') unload = fn; },
    },
});

/** A window that asks, and what was posted to it, with the origin it was posted to. */
function asker(): { source: Window; got: unknown[] } {
    const got: unknown[] = [];
    const source = standIn<Window>({ parent: undefined, postMessage: (message: unknown, origin: unknown): void => { got.push([message, origin]); } });
    return { source, got };
}
/** A reply as `asker` records it. */
const pong = (rest: Fields): unknown => [{ type: 'pagePong', ...rest }, 'https://core'];

const pings = createPagePings();
const wire: number[] = [];
const send = (key: number): boolean => { wire.push(key); return true; };
const one = asker();
const two = asker();

pings.ask({ any: 'id' }, one.source, send);
pings.ask('b', two.source, send);
clock += 90_000;
pings.answered(wire[0]);
pings.answered(wire[0]);
pings.answered(wire[1] + 1);
check('an echo answers the window that asked, once, however late', one.got, [pong({ id: { any: 'id' }, rtt_ms: 90_000 })]);
check('and no other', two.got, []);
pings.closed();
pings.answered(wire[1]);
check('a dropped connection answers what was outstanding, and its late echo nothing', two.got, [pong({ id: 'b', error: 'closed' })]);
pings.ask('c', two.source, () => false);
check('a ping with no connection is answered at once', two.got.at(-1), pong({ id: 'c', error: 'closed' }));
pings.ask('d', two.source, send);
unload();
check('an unload answers what was outstanding', two.got.at(-1), pong({ id: 'd', error: 'closed' }));
pings.ask('e', null, send);
check('a message from no window is not sent', wire.length, 3);

const many = asker();
wire.length = 0;
for (let i = 0; i <= PINGS_MAX; i++) pings.ask(i, many.source, send);
check('past the cap a ping is neither sent nor answered', [wire.length, many.got.length], [PINGS_MAX, 0]);
pings.answered(wire[0]);
pings.ask('next', many.source, send);
check('and an answer makes room for the next', [wire.length, many.got.length], [PINGS_MAX + 1, 1]);

/** The worker's socket: the audit sets what it still counts. */
class FakeWebSocket {
    static last: FakeWebSocket | null = null;
    readyState = 1;
    bufferedAmount = 0;
    sent: unknown[] = [];
    onmessage: ((event: { data: unknown }) => void) | null = null;
    constructor() { FakeWebSocket.last = this; }
    send(data: unknown): void { this.sent.push(data); }
    close(): void {}
}
Object.assign(globalThis, { WebSocket: FakeWebSocket });

const toPage: Fields[] = [];
const scope: WorkerScope = { postMessage: (m) => toPage.push(fields(m)), onmessage: null };
startWorker(workerSource(readSource(CORE), 'SOCKET_WORKER_SRC'), 'socket-worker.js', scope);
/** Opens a socket in the worker. */
const open = (): FakeWebSocket => {
    post(scope, { type: 'open', url: 'ws://stub', primary: true });
    if (!FakeWebSocket.last) throw new Error('the worker opened no socket');
    return FakeWebSocket.last;
};
/** The page's numbers of the pings the worker answered. */
const pongs = (): unknown[] => toPage.filter((m) => m.type === 'pagePong').map((m) => m.key);
/** The count the worker last reported. */
const counted = (): number | undefined => numberOr(toPage.filter((m) => m.type === 'buffered').at(-1)?.amount);

// Firefox, as the probe audit has it: a message stays counted after it went out, so the worker sends its probe.
const socket = open();
post(scope, { type: 'pagePing', key: 41 });
socket.bufferedAmount = 199_992;
post(scope, { type: 'send', data: new ArrayBuffer(200_000) });
for (let i = 0; i < 40; i++) { clock += 10; for (const tick of ticks) tick(); }
post(scope, { type: 'pagePing', key: 42 });
const sent = socket.sent.filter((d) => typeof d === 'string');
check('the probe goes out between two pings, each with its own number', sent, ['_sent,1', '_sent,2', '_sent,3']);
for (const data of ['_sent,1', '_sent,3']) socket.onmessage?.({ data });
check('a ping is answered by its own echo', pongs(), [41, 42]);
check('which leaves the probe waiting', counted(), 199_992);
socket.onmessage?.({ data: '_sent,2' });
check('the probe takes its own echo for the count', [pongs(), (counted() ?? Infinity) < 1000], [[41, 42], true]);
post(scope, { type: 'pagePing', key: 43 });
open().onmessage?.({ data: '_sent,4' });
check('a new socket answers no ping of the old one', pongs(), [41, 42]);
check('no echo is handed on as a message', toPage.filter((m) => m.type === 'message').length, 0);

console.log(`[page-ping] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
