/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A copy on its way to the session as the page goes over to another
 * connection. The WebSockets core's own `sendClipboardData` runs over
 * stand-in sockets, so it is pinned that the rest of a transfer never goes out
 * on a socket that did not take its start, which the server would drop
 * without a word; that a copy cut so is told as lost, and not taken for the
 * session's, so that the next paste sends it again; and that one whose
 * connection stays arrives whole.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { registerHooks } from 'node:module';
import vm from 'node:vm';
import { createClipboardSync, digestedPayload } from '../../web/selkies-web-core/lib/clipboard-sync.ts';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { CORE, declaration, literal, readSource } from './core_source.ts';

// The bridge's module imports its worker the way Vite bundles it, which Node cannot load.
registerHooks({
  resolve: (specifier, context, next) => specifier.endsWith('?worker&inline')
    ? { url: 'data:text/javascript,export default class {}', shortCircuit: true }
    : next(specifier, context),
});
const { sendClipboardChunked } = await import('../../web/selkies-web-core/lib/clipboard-worker-bridge.ts');

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, got: unknown, want: unknown): void {
  const ok = JSON.stringify(got) === JSON.stringify(want);
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [clip-connection] ${label}  ${JSON.stringify(ok ? got : { got, want })}`);
}

/** A socket of the page: what it was given, by the kind of each message, and whether its path still takes anything. */
class Socket {
  readyState = 1;
  bufferedAmount = 0;
  silent = false;
  readonly kinds: string[] = [];
  /** Settles once this many messages were given to it. */
  private readonly waits: [number, () => void][] = [];
  send(message: string): void {
    if (this.readyState !== 1) return;
    this.kinds.push(message.split(',')[0]);
    if (this.silent) this.bufferedAmount += message.length;
    for (const [count, done] of this.waits) if (this.kinds.length >= count) done();
  }
  given(count: number): Promise<void> {
    return new Promise((resolve) => { this.waits.push([count, resolve]); });
  }
}

const core = readSource(CORE);
const load: unknown = vm.runInThisContext(`(function (first, clipboardSync, clipboardWorker, sendClipboardChunked, digestedPayload) {
  const window = { clipboard_enabled: true }, WebSocket = { OPEN: 1 }, clipboard_in_enabled = true;
  const CLIPBOARD_CHUNK_SIZE = 16383;
  const CLIPBOARD_BACKLOG_BYTES = ${literal(core, 'CLIPBOARD_BACKLOG_BYTES')};
  const CLIPBOARD_BACKLOG_POLL_MS = ${literal(core, 'CLIPBOARD_BACKLOG_POLL_MS')};
  let websocket = first, clipboardSends = 0, clipboardTransferCounter = 0;
  const send = async ${declaration(core, 'sendClipboardData')};
  return { send, goOver: (next) => { websocket = next; } };
})`);
if (typeof load !== 'function') throw new Error('the core sends no clipboard');
const start = load;

/** The digest worker, or the encoder that waits for `held` before its chunk of this number comes back. */
function worker(held?: { chunk: number; until: Promise<void>; reached: () => void }) {
  let chunks = 0;
  return {
    encodeBinary: async (bytes: ArrayBuffer, hash: number): Promise<{ result: string; hash: number }> => {
      if (held && ++chunks === held.chunk) { held.reached(); await held.until; }
      return { result: Buffer.from(bytes).toString('base64'), hash };
    },
    hashBytes: (bytes: ArrayBuffer): Promise<{ byteLength: number; hash: number }> => Promise.resolve({ byteLength: bytes.byteLength, hash: 1 }),
  };
}

/** A page on `socket`: its send, its change of connection, and whether it takes a text for the session's. */
function page(socket: Socket, encoder = worker()) {
  const sync = createClipboardSync({ sendRequest: () => {}, digestBytes: null });
  const made: unknown = Reflect.apply(start, undefined, [socket, sync, encoder, sendClipboardChunked, digestedPayload]);
  const { send, goOver } = fields(made);
  if (typeof send !== 'function' || typeof goOver !== 'function') throw new Error('the core sends no clipboard');
  return {
    /** Sends a text; settles with the code it was skipped for, `null` where it was sent. */
    send: async (text: string): Promise<string | null> => {
      let skipped: string | null = null;
      await Reflect.apply(send, undefined, [text, 'text/plain', (_reason: string, code: string): void => { skipped = code; }]);
      return skipped;
    },
    goOver: (next: Socket): void => { Reflect.apply(goOver, undefined, [next]); },
    synced: (text: string): boolean => !sync.shouldSend(text, 'text/plain'),
  };
}

const LARGE = 'x'.repeat(400_000);

{
  const socket = new Socket();
  const { send, synced } = page(socket);
  check('a copy whose connection stays is sent', await send(LARGE), null);
  check('whole, from its start to its end', [socket.kinds[0], socket.kinds.length, socket.kinds.at(-1)], ['cws', 27, 'cwe']);
  check("and is the session's from then on", synced(LARGE), true);
}
{
  const silent = new Socket(), beside = new Socket();
  silent.silent = true;
  const { send, goOver, synced } = page(silent);
  const stuck = silent.given(4);
  const sending = send(LARGE);
  await stuck;
  goOver(beside);
  check('a copy waiting on a path fallen silent is told as lost as the page goes over', await sending, 'clipboardSkipSendFailed');
  check('with nothing of it on the socket gone over to', beside.kinds, []);
  check("and is not taken for the session's", synced(LARGE), false);
  check('so that it is sent again', [await send(LARGE), beside.kinds[0], beside.kinds.at(-1)], [null, 'cws', 'cwe']);
}
/** Sends a text and changes the connection while its chunk of this number is being encoded. */
async function changedAt(chunk: number, text: string, next: Socket): Promise<{ skipped: string | null; synced: boolean }> {
  const release = Promise.withResolvers<void>(), reached = Promise.withResolvers<void>();
  const { send, goOver, synced } = page(new Socket(), worker({ chunk, until: release.promise, reached: reached.resolve }));
  const sending = send(text);
  await reached.promise;
  goOver(next);
  release.resolve();
  return { skipped: await sending, synced: synced(text) };
}
for (const [what, chunk] of [['a part of it', 3], ['its last part', 25]] as const) {
  const next = new Socket();
  check(`a large copy is told as lost where the connection changes as ${what} is encoded`, await changedAt(chunk, LARGE, next), { skipped: 'clipboardSkipSendFailed', synced: false });
  check('and nothing of it goes out on the new one', next.kinds, []);
}
{
  const next = new Socket();
  check('a short copy, which is one message, goes out on the new connection', [await changedAt(1, 'short', next), next.kinds], [{ skipped: null, synced: true }, ['cw']]);
}
{
  const socket = new Socket();
  socket.silent = true;
  const { send, synced } = page(socket);
  const stuck = socket.given(4);
  const sending = send(LARGE);
  await stuck;
  socket.readyState = 3;
  check('a copy whose socket closes is told as lost', [await sending, synced(LARGE)], ['clipboardSkipSendFailed', false]);
}

console.log(`[clip-connection] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
