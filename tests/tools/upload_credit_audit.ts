/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/**
 * An upload on credit from the page's end (`lib/upload-credit.ts`): it has no
 * more out than the server told it to and all of that, stamps and orders its
 * messages, sends the file's own bytes, and says how it ended, or that no
 * socket opened, which is what leaves the upload to a POST.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { createCreditSender, type CreditReport } from '../../web/selkies-web-core/lib/upload-credit.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [upload-credit] ${label}  ${String(detail)}`);
}

/** The socket the module opens, driven by the check that opened it. */
class FakeSocket {
  static last: FakeSocket;
  /** Whether what is sent stays in the browser until a check takes it out. */
  static holds = false;
  sent: (string | Uint8Array)[] = [];
  closed = false;
  bufferedAmount = 0;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  url: string;

  constructor(url: string) {
    this.url = url;
    FakeSocket.last = this;
  }

  send(data: string | Uint8Array): void {
    this.sent.push(data);
    if (FakeSocket.holds) this.bufferedAmount += data.length;
  }

  close(): void {
    this.closed = true;
  }

  tell(message: Record<string, unknown>): void {
    this.onmessage?.({ data: JSON.stringify(message) });
  }

  /** The binary messages so far, each without its stamp. */
  get parts(): Uint8Array[] {
    return this.sent.filter((m) => m instanceof Uint8Array).map((m) => m.subarray(8));
  }

  get out(): number {
    return this.parts.reduce((n, p) => n + p.length, 0);
  }
}
Object.assign(globalThis, { WebSocket: FakeSocket, self: globalThis });

const settle = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 30); });

/** Starts an upload of `file` and hands back its socket and reports. */
function start(file: Blob): { socket: FakeSocket; reports: CreditReport[]; next: (file: Blob) => void } {
  const reports: CreditReport[] = [];
  const upload = createCreditSender((r) => { reports.push(r); });
  const next = (f: Blob): void => { upload({ url: 'ws://host/api/upload', path: 'dir/a b.bin', file: f }); };
  next(file);
  return { socket: FakeSocket.last, reports, next };
}

const data = new Uint8Array(3 * 1024 * 1024 + 123).map((_, i) => (i * 7) % 251);

{
  const { socket, reports, next } = start(new Blob([data]));
  await settle();
  check('nothing is sent before the server speaks', socket.sent.length === 0);
  socket.tell({ limit: 4200, message: 1400, arrived: 0 });
  const opening: unknown = JSON.parse(String(socket.sent[0]));
  check('the opening names the path and the size', JSON.stringify(opening).startsWith(`{"path":"dir/a b.bin","size":${data.length},"at":`), socket.sent[0]);
  check('the first credit goes with it, in messages of the size told', JSON.stringify(socket.parts.map((p) => p.length)) === '[1400,1400,1400]');
  socket.tell({ limit: 9000, message: 3000, arrived: 0 });
  check('credit that is no whole number of messages goes too', socket.out === 9000, socket.out);
  socket.tell({ limit: data.length, message: 63000, arrived: 9000 });
  await settle();
  check('all of the file goes, and no more', socket.out === data.length, socket.out);
  check('its bytes arrive in order', Buffer.concat(socket.parts).equals(Buffer.from(data)));
  const stamps = socket.sent.filter((m) => m instanceof Uint8Array).map((m) => new DataView(m.buffer).getFloat64(0, true));
  check('each message carries a rising clock', stamps.every((s, i) => s > 0 && (i === 0 || s >= stamps[i - 1])));
  // A report is due no sooner than this after the last, or after the clock started.
  await new Promise((resolve) => { setTimeout(resolve, 100); });
  socket.tell({ limit: data.length, message: 63000, arrived: 12000 });
  check('the bytes the server has are reported', reports.some((r) => r.type === 'progress' && r.arrived === 12000));
  socket.tell({ done: data.length });
  check('the end is reported once', reports.filter((r) => r.type !== 'progress').length === 1 && reports.at(-1)?.type === 'done', JSON.stringify(reports.at(-1)));

  const before = socket.sent.length;
  next(new Blob([data.subarray(0, 5000)]));
  await settle();
  check('a next file opens on the same socket and waits for credit', FakeSocket.last === socket && socket.sent.length === before + 1);
  socket.tell({ limit: data.length + 2000, message: 1400, arrived: data.length });
  check('its credit goes on from the last one\'s', socket.out === data.length + 2000, socket.out);
  socket.tell({ limit: data.length + 90000, message: 1400, arrived: data.length + 2000 });
  check('and it ends at its own size', socket.out === data.length + 5000, socket.out);
  socket.tell({ done: 5000 });
  check('each file has its end', reports.filter((r) => r.type === 'done').length === 2);
  socket.onclose?.();
  check('a socket that closes between files is no failure', reports.at(-1)?.type === 'done');
}

{
  const { socket, reports } = start(new Blob([data]));
  socket.onclose?.();
  check('a socket that never opened is refused, not failed', reports.length === 1 && reports[0].type === 'refused', JSON.stringify(reports));
}

{
  const { socket, reports } = start(new Blob([data]));
  socket.tell({ limit: 1400, message: 1400, arrived: 0 });
  await settle();
  socket.onclose?.();
  check('a socket lost midway is a failure', reports.at(-1)?.type === 'error', JSON.stringify(reports.at(-1)));
}

{
  const { socket, reports } = start(new Blob([data]));
  socket.tell({ limit: 1400, message: 1400, arrived: 0 });
  socket.tell({ error: 'invalid upload path', status: 400 });
  const last = reports.at(-1);
  check('a refusal carries the server\'s message', last?.type === 'error' && last.message === 'invalid upload path' && socket.closed, JSON.stringify(last));
}

{
  const { socket, reports } = start(new Blob([data.subarray(0, 1000)]));
  socket.tell({ limit: 1400, message: 1400, arrived: 0 });
  await settle();
  socket.tell({ delivering: 1000, waits: true });
  socket.tell({ delivering: 1000, waits: false });
  const waits = reports.flatMap((r) => (r.type === 'delivering' ? [r.waits] : []));
  check('a file the server hands on is said to wait or to go, and has not ended', waits.join() === 'true,false' && !reports.some((r) => r.type === 'done'), JSON.stringify(reports));
  socket.tell({ done: 1000 });
  check('until it is there', reports.at(-1)?.type === 'done');
}

{
  const { socket } = start(new Blob([data]));
  await settle();
  // 100 bytes a millisecond: two messages at once, then one each 14 ms.
  socket.tell({ limit: 14000, message: 1400, pace: 100_000, arrived: 0 });
  const atOnce = socket.out;
  await new Promise((resolve) => { setTimeout(resolve, 60); });
  const later = socket.out;
  await new Promise((resolve) => { setTimeout(resolve, 120); });
  check('credit is spent at the pace told', atOnce <= 2800 && later > atOnce && later <= 2800 + 100 * 100, `${atOnce}, ${later}`);
  check('and all of it in the end', socket.out === 14000, socket.out);
}

{
  // 1000 bytes a millisecond, and a client that comes to nothing for 60 of them, more than is made up for.
  const { socket } = start(new Blob([data]));
  await settle();
  socket.tell({ limit: 2_000_000, message: 1400, pace: 1_000_000, arrived: 0 });
  await new Promise((resolve) => { setTimeout(resolve, 20); });
  const before = socket.out;
  for (const until = performance.now() + 60; performance.now() < until;);
  await new Promise((resolve) => { setTimeout(resolve, 0); });
  const madeUp = socket.out - before;
  check('what a late timer held back is made up for, and no more than 25 ms of it', madeUp > 15_000 && madeUp <= 30_000, madeUp);
}

{
  // A server that lifts the limit, and a network that takes a mebibyte at a time.
  FakeSocket.holds = true;
  const big = new Uint8Array(24 * 1024 * 1024).map((_, i) => (i * 11) % 249);
  const file = new Blob([big]);
  let read = 0;
  const slice = file.slice.bind(file);
  file.slice = (from?: number, to?: number): Blob => { read = Math.max(read, to ?? 0); return slice(from, to); };
  const { socket, reports } = start(file);
  socket.tell({ limit: 14000, message: 1400, arrived: 0 });
  await settle();
  socket.tell({ limit: Number.MAX_SAFE_INTEGER, message: 63360, pace: 0, arrived: 14000 });
  await settle();
  const most = 4 * 1024 * 1024 + 63368;
  check('a lifted limit fills the browser\'s buffer to its bound', socket.bufferedAmount > 4 * 1024 * 1024 - 63368 && socket.bufferedAmount <= most, socket.bufferedAmount);
  check('and the file is read no further than that and the blocks ahead', read <= 10 * 1024 * 1024, read);
  let held = 0;
  for (let i = 0; i < 400 && socket.out < big.length; i++) {
    socket.bufferedAmount = Math.max(0, socket.bufferedAmount - 1024 * 1024);
    await new Promise((resolve) => { setTimeout(resolve, 10); });
    held = Math.max(held, socket.bufferedAmount);
  }
  check('it goes on by itself as the buffer empties, within the bound', socket.out === big.length && held <= most, `${socket.out}, ${held}`);
  check('its bytes are the file\'s', Buffer.concat(socket.parts).equals(Buffer.from(big)));
  socket.tell({ done: big.length });
  check('and it ends', reports.at(-1)?.type === 'done');
}

process.exit(failed ? 1 : 0);
