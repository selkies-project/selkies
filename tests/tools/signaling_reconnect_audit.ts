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
  /** The first word of each line the client sent. */
  sent: string[] = [];
  send(line: string): void { this.sent.push(line.split(' ')[0]); }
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

const signaling = new WebRTCSignaling(new URL('ws://session/signaling'), 'controller', 1, false, undefined, 'primary', 'right');
signaling.resumable = () => true;
signaling.ondisconnect = () => {};
signaling.connect();
newest().fail();
await wait(700);
check('a handshake that failed is tried again once', sockets.length === 2, sockets.length);

await newest().accept();
check('a session is asked for along with the hello', newest().sent.join() === 'HELLO,SESSION', newest().sent);
for (const data of ['HELLO', 'SESSION_OK 7']) newest().onmessage?.({ data });
const before = sockets.length;
console.log = () => {};
newest().fail();
console.log = said;
await newest().accept('RESUMED 7');
check('a client that resumes sends its hello alone', newest().sent.join() === 'HELLO', newest().sent);
await wait(700);
check('a session the network cut is resumed over one socket', sockets.length === before + 1 && newest().readyState === 1, sockets.length - before);

console.log(`[signaling-reconnect] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
