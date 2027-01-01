/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The sockets the WebRTC signaling client opens after one of its own ends.
 *
 * A browser reports a socket the network took as `error` and then `close`,
 * and one whose handshake failed the same way. `WebRTCSignaling`
 * (lib/signaling.ts) runs over a stand-in WebSocket, so it is pinned that
 * either is answered with one new socket: a second would register with the
 * session of the first, which the server then closes, and that close would be
 * answered with another. It also pins what the client says first: its hello
 * and its request for a session together, or the hello alone where it resumes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
export {};

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [signaling-reconnect] ${label}  ${JSON.stringify(detail)}`);
}

/** The sockets the client opened, in order. */
const sockets: FakeWebSocket[] = [];
class FakeWebSocket extends EventTarget {
  static OPEN = 1;
  OPEN = 1;
  CLOSED = 3;
  readyState = 0;
  onmessage: ((event: { data: string }) => void) | null = null;
  constructor() { super(); sockets.push(this); }
  /** The lines the client sent. */
  sent: string[] = [];
  send(line: string): void { this.sent.push(line); }
  /** The first word of each. */
  words(): string { return this.sent.map((line) => line.split(' ')[0]).join(); }
  close(): void { this.readyState = 3; }
  /** The server takes the session on. */
  async accept(...lines: string[]): Promise<void> {
    this.readyState = 1;
    this.dispatchEvent(new Event('open'));
    await wait(5);
    for (const data of lines) this.onmessage?.({ data });
  }
  /** The network takes the socket. */
  fail(): void {
    this.readyState = 3;
    this.dispatchEvent(new Event('error'));
    this.dispatchEvent(Object.assign(new Event('close'), { code: 1006, reason: '' }));
  }
}
const wait = (ms: number): Promise<void> => new Promise((resolve) => { setTimeout(resolve, ms); });
const store = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const page = globalThis;
Object.assign(page, {
  window: page, addEventListener: () => {}, location: new URL('http://session/'), localStorage: store, sessionStorage: store,
  document: { baseURI: 'http://session/' }, WebSocket: FakeWebSocket,
});
const said = console.log;
const { WebRTCSignaling } = await import('../../web/selkies-web-core/lib/signaling.ts');

/** The last socket opened. */
function newest(): FakeWebSocket {
  const socket = sockets.at(-1);
  if (!socket) throw new Error('no socket was opened');
  return socket;
}

// A codec probe from a lost socket can finish after its replacement opens.
const finish: ((codecs: string[]) => void)[] = [];
const probing = new WebRTCSignaling(new URL('ws://session/signaling'), 'controller', 1, false, undefined, 'primary', 'right');
probing.ondisconnect = (reconnect) => { if (reconnect) probing.connect(); };
probing.capabilities = () => new Promise<string[]>((resolve) => { finish.push(resolve); });
probing.connect();
const oldKey = probing.resume_key;
await newest().accept();
console.log = () => {};
newest().fail();
console.log = said;
await newest().accept();
const reopened = newest();
finish[0]([]);
finish[1]([]);
await wait(5);
const hellos = reopened.sent.filter((line) => line.startsWith('HELLO '));
check('an old codec probe cannot register a replacement with a stale resume key', oldKey !== probing.resume_key && hellos.length === 1 && hellos[0].includes(probing.resume_key) && !hellos[0].includes(oldKey), hellos);
probing.leave();

sockets.length = 0;

const signaling = new WebRTCSignaling(new URL('ws://session/signaling'), 'controller', 1, false, undefined, 'primary', 'right');
signaling.resumable = () => true;
signaling.ondisconnect = () => {};
signaling.connect();
newest().fail();
await wait(700);
check('a handshake that failed is tried again once', sockets.length === 2, sockets.length);

await newest().accept();
check('a session is asked for along with the hello', newest().words() === 'HELLO,SESSION', newest().words());
for (const data of ['HELLO', 'SESSION_OK 7']) newest().onmessage?.({ data });
const before = sockets.length;
console.log = () => {};
newest().fail();
console.log = said;
await newest().accept('RESUMED 7');
check('a client that resumes sends its hello alone', newest().words() === 'HELLO', newest().words());
await wait(700);
check('a session the network cut is resumed over one socket', sockets.length === before + 1 && newest().readyState === 1, sockets.length - before);

const old = newest();
await old.accept('ERROR peer server not found');
old.sent = [];
await wait(1100);
check('a missing server peer is retried on the same open socket', old.sent.includes('SESSION server'), old.sent);
old.sent = [];
await old.accept('ERROR peer server not found');
old.fail();
const replacement = newest();
await replacement.accept('RESUMED 7');
await wait(1100);
check('a retry from the old socket does not request a session on its replacement',
  !replacement.sent.includes('SESSION server'), replacement.sent);
const { serverAnswers } = await import('../../web/selkies-web-core/lib/util.ts');
const { serverUnavailable } = await import('../../web/selkies-web-core/lib/server-unavailable.ts');
for (const status of [520, 521, 522, 523, 524, 525, 526, 530]) {
  Object.assign(globalThis, { fetch: () => Promise.resolve(new Response(null, { status })) });
  check(`Cloudflare ${status} does not count as an answering server`, await serverAnswers('https://session/') === null);
}
Object.assign(globalThis, { fetch: () => Promise.resolve(new Response(null, { status: 409 })) });
check('a transport mode response still counts as an answer', (await serverAnswers('https://session/'))?.status === 409);

// Drive the inline lost-file handler through its DOM events and first probe.
const { reloadOnLostFile } = await import('../../web/selkies-web-core/lib/page-reload.ts');
class Script {
  src = 'https://session/assets/core.js';
  matches(): boolean { return true; }
}
const script = new Script();
const listeners = new Map<string, (event: object) => void>();
let timer: (() => void) | undefined;
let reloads = 0;
const originalTimer = globalThis.setTimeout;
Object.assign(globalThis, {
  HTMLScriptElement: Script, HTMLLinkElement: class {},
  history: { state: null, replaceState: () => {} },
  location: { href: 'https://session/', origin: 'https://session', reload: () => { reloads++; } },
  document: { readyState: 'complete', querySelectorAll: () => [script], addEventListener: (type: string, handler: (event: object) => void) => { listeners.set(type, handler); } },
  setTimeout: (handler: () => void, delay: number) => { if (delay === 1000 || delay === 2000) timer = handler; return 1; },
  fetch: () => Promise.resolve(new Response(null, { status: 521 })),
});
reloadOnLostFile(serverUnavailable);
listeners.get('error')?.({ type: 'error', target: script });
timer?.();
await Promise.resolve();
await Promise.resolve();
check('a lost-file reload waits through a Cloudflare 521', reloads === 0, reloads);
Object.assign(globalThis, { fetch: () => Promise.resolve(new Response(null, { status: 200 })) });
timer?.();
await Promise.resolve();
await Promise.resolve();
check('a lost-file reload proceeds when the server returns', reloads === 1, reloads);
Object.assign(globalThis, { setTimeout: originalTimer });

console.log(`[signaling-reconnect] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
