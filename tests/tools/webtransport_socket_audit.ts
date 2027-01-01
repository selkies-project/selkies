/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Drives the page's end of a WebTransport session
 * (`web/selkies-web-core/lib/webtransport-socket.ts`) in Node: the order it
 * hands messages over in, whatever order the streams bring them, and the
 * joining of a stream's bytes into messages.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { standIn } from './stand_in.ts';
import { FrameJoiner, LaneOrder, openWebTransport, type WebTransportSocket } from '../../web/selkies-web-core/lib/webtransport-socket.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [webtransport-socket] ${label}  ${JSON.stringify(detail)}`);
}

/** The lines opened beside the sessions: where each goes, what it names, and whether it was closed. */
const lines: { url: string; protocols: string; closed: boolean }[] = [];
class LineSocket {
  _line: { url: string; protocols: string; closed: boolean };
  constructor(url: string, protocols: string[]) {
    this._line = { url, protocols: protocols.join(), closed: false };
    lines.push(this._line);
  }
  close(): void { this._line.closed = true; }
}
Object.assign(globalThis, { WebSocket: LineSocket });

const TEXT = 1, PING = 3;
const bytes = (text: string): Uint8Array => new TextEncoder().encode(text);
const buffer = (id: number): ArrayBuffer => new Uint8Array([id]).buffer;

/** An order that writes down what it hands over: a bulk message's byte, a control message's text. */
function recorder(): { order: LaneOrder; got: string[] } {
  const got: string[] = [];
  const order = new LaneOrder(
    (data) => got.push(`b${new Uint8Array(data)[0]}`),
    (_kind, data) => got.push(new TextDecoder().decode(data)),
  );
  return { order, got };
}

{
  const { order, got } = recorder();
  order.bulk(1, 0, buffer(1));
  order.bulk(2, 0, buffer(2));
  check('a frame waits for the one before it', got.length === 0, got);
  order.bulk(0, 0, buffer(0));
  check('and all go in order once it is there', got.join() === 'b0,b1,b2', got);
}
{
  const { order, got } = recorder();
  order.bulk(0, 0, buffer(0));
  order.control(TEXT, 2, bytes('reset'));
  order.bulk(2, 1, buffer(2));
  check('a message waits for the frames sent before it', got.join() === 'b0', got);
  order.bulk(1, 0, buffer(1));
  check('and the frame sent after it goes behind it', got.join() === 'b0,b1,reset,b2', got);
}
{
  const { order, got } = recorder();
  order.bulk(0, 1, buffer(0));
  check('a frame waits for the messages sent before it', got.length === 0, got);
  order.control(TEXT, 0, bytes('MODE'));
  check('and goes once they came', got.join() === 'MODE,b0', got);
}
{
  const { order, got } = recorder();
  order.control(TEXT, 1, bytes('reset'));
  order.control(TEXT, 0, bytes('cursor'));
  check('a message that stands alone waits for nothing', got.join() === 'cursor', got);
  order.bulk(1, 2, buffer(1));
  check('and still counts in its place for the frame behind both', got.join() === 'cursor', got);
  order.bulk(0, 0, buffer(0));
  check('which goes once the message ahead of it did', got.join() === 'cursor,b0,reset,b1', got);
}
{
  const { order, got } = recorder();
  order.control(PING, 1, bytes('ping'));
  order.bulk(1, 0, buffer(1));
  check('a ping waits for the frame it was sent behind', got.length === 0, got);
  order.bulk(0, 0, buffer(0));
  check('and counts as no message', got.join() === 'b0,ping,b1' || got.join() === 'b0,b1,ping', got);
}
{
  const { order, got } = recorder();
  order.bulks = 0xFFFFFFFF;
  order.bulk(0, 0, buffer(9));
  order.control(TEXT, 1, bytes('after'));
  order.bulk(0xFFFFFFFF, 0, buffer(8));
  check('the counts wrap', got.join() === 'b8,b9,after', got);
}
{
  const { order, got } = recorder();
  order.control(TEXT, 5, bytes('KILL reason'));
  order.flush();
  check('what waits is handed over as the session ends', got.join() === 'KILL reason', got);
}

/** One framed message. */
function framed(kind: number, mark: number, payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(9 + payload.byteLength);
  const view = new DataView(out.buffer);
  view.setUint8(0, kind);
  view.setUint32(1, payload.byteLength);
  view.setUint32(5, mark);
  out.set(payload, 9);
  return out;
}

{
  const messages = [framed(TEXT, 7, bytes('one')), framed(PING, 0, new Uint8Array(0)), framed(TEXT, 9, bytes('a longer one'))];
  const wire = new Uint8Array(messages.reduce((n, m) => n + m.byteLength, 0));
  let at = 0;
  for (const m of messages) { wire.set(m, at); at += m.byteLength; }
  const wrong: number[] = [];
  for (let cut = 1; cut <= wire.byteLength; cut++) {
    const joiner = new FrameJoiner();
    const got: string[] = [];
    for (let i = 0; i < wire.byteLength; i += cut) {
      joiner.push(wire.slice(i, i + cut), (kind, mark, data) => got.push(`${kind}/${mark}/${new TextDecoder().decode(data)}`));
    }
    if (got.join('|') !== '1/7/one|3/0/|1/9/a longer one') wrong.push(cut);
  }
  check('messages come whole however the stream is cut', wrong.length === 0, wrong);
  let refused = false;
  try { new FrameJoiner().push(framed(TEXT, 0, bytes('x')).fill(0xFF, 1, 5), () => {}); } catch (e) { refused = true; }
  check('a length no message has is refused', refused);
}

{
  // A server that speaks at once, as in secure mode: its first messages are in the streams before
  // the session's owner has set a handler.
  const said = ['AUTH_SUCCESS,{}', 'MODE websockets'];
  class Session {
    ready = Promise.resolve();
    closed = new Promise<void>(() => {});
    datagrams = { readable: new ReadableStream(), writable: new WritableStream(), maxDatagramSize: 1200, incomingHighWaterMark: 1 };
    incomingUnidirectionalStreams = new ReadableStream();
    createBidirectionalStream(): Promise<object> {
      const readable = new ReadableStream({ start(c) { for (const text of said) c.enqueue(framed(TEXT, 0, bytes(text))); } });
      return Promise.resolve({ readable, writable: new WritableStream() });
    }
    close(): void {}
  }
  Object.assign(globalThis, {
    WebTransport: Session,
    fetch: () => Promise.resolve(new Response(JSON.stringify({ port: null, hashes: [], ticket: 't' }))),
  });
  const { session, outcome } = await openWebTransport('https://desk.example/api/webtransport', {}, 1000);
  await new Promise((r) => { setTimeout(r, 20); });
  const got: unknown[] = [];
  if (session) {
    session.onmessage = (ev) => got.push(ev.data);
    session.listen();
  }
  await new Promise((r) => { setTimeout(r, 20); });
  check('what the server says first waits for a handler', got.join() === said.join() && outcome === 'opened', got);
  if (session) session.send('kd,65');
  check('and an open session takes messages', session?.readyState === 1);
}

{
  // A path that dies without a word, by a clock of the audit's own.
  const RESOLVED = (): Promise<void> => new Promise((r) => { setTimeout(r, 5); });
  const written: Uint8Array[] = [];
  const datagrams: number[] = [];
  const ends: unknown[] = [];
  let arrive: ((datagram: Uint8Array) => void) | null = null;
  class Session {
    ready = Promise.resolve();
    closed = new Promise<void>(() => {});
    datagrams = { readable: new ReadableStream({ start: (c): void => { arrive = (d): void => c.enqueue(d); } }), writable: new WritableStream({ write: (d: Uint8Array): void => { datagrams.push(d[0]); } }), maxDatagramSize: 1200, incomingHighWaterMark: 1 };
    incomingUnidirectionalStreams = new ReadableStream();
    createBidirectionalStream(): Promise<object> {
      return Promise.resolve({ readable: new ReadableStream(), writable: new WritableStream({ write: (chunk: Uint8Array): void => { written.push(chunk); } }) });
    }
    close(info?: object): void { ends.push(info); }
  }
  const offered = (): Promise<Response> => Promise.resolve(new Response(JSON.stringify({ port: null, hashes: [], ticket: 't' })));
  Object.assign(globalThis, {
    WebTransport: Session,
    fetch: offered,
  });
  const quiet = async (session: WebTransportSocket, ms: number): Promise<void> => {
    // A quarter of a second a look, as its timer has it, in whole ms: a fraction may round a second to just under it.
    const from = Math.ceil(performance.now());
    session._heard = session._looked = from;
    for (let t = 250; t <= ms; t += 250) { session._look(from + t); await RESOLVED(); }
  };
  const start = async (): Promise<{ session: WebTransportSocket; closes: number[]; silences: boolean[] }> => {
    const { session } = await openWebTransport('https://desk.example/api/webtransport?role=viewer', {}, 1000);
    if (!session) throw new Error('no session');
    if (session._watching !== null) clearInterval(session._watching);
    const closes: number[] = [];
    session.onclose = (ev): void => { closes.push(ev.code); };
    const silences: boolean[] = [];
    session.onsilence = (silent): void => { silences.push(silent); };
    session.listen();
    await RESOLVED();
    return { session, closes, silences };
  };
  const lined = await start();
  const line = lines[lines.length - 1];
  check('a session has a line that names its ticket', line.url === 'wss://desk.example/api/webtransport/line' && line.protocols === 'selkies,selkies.line.t', line);
  const kept = !line.closed;
  lined.session._fail();
  check('kept for as long as it stands', kept && line.closed, line);
  const pings = (): number => datagrams.filter((first) => first === 0x0B).length;

  const still = await start();
  await quiet(still.session, 750);
  check('a pause of a frame or two asks nothing', pings() === 0);
  await quiet(still.session, 1750);
  check('a session that goes quiet is pinged, more than once', pings() === 4, pings());
  check('and is not called silent for two seconds', still.silences.length === 0);
  arrive!(Uint8Array.of(0x0B));
  await RESOLVED();
  await quiet(still.session, 1750);
  check('the answer to a ping reaches no handler and starts the wait anew', still.silences.length === 0);
  await quiet(still.session, 9000);
  check('a silent session says so once, and outlives an outage', still.silences.join() === 'true' && still.closes.length === 0, [still.silences, still.closes]);
  arrive!(Uint8Array.of(0x0B));
  await RESOLVED();
  await quiet(still.session, 250);
  check('and says that it speaks again', still.silences.join() === 'true,false', still.silences);
  still.session._look(performance.now() + 60_000);
  check('a machine that slept gives the server its time anew', still.silences.length === 2, still.silences);

  const lost = await start();
  const far = new Uint8Array(20);
  far[0] = 0x0A;
  new DataView(far.buffer).setUint32(1, 600);
  far[15] = 1;
  arrive!(far);
  await RESOLVED();
  check('more messages lost in a row than are put together end the session', lost.closes.join() === '1006', lost.closes);

  // A message of one shard, whole, as a still screen's last; then one whose first shard of two is lost.
  const shard = (number: number, place: number, have: number): Uint8Array => {
    const datagram = new Uint8Array(20);
    datagram[0] = 0x0A;
    const view = new DataView(datagram.buffer);
    view.setUint32(1, number);
    view.setUint32(9, have);
    datagram.set([0, place, have, 0], 13);
    return datagram;
  };
  const drawn = await start();
  let looks = 0;
  const ask = drawn.session._ask.bind(drawn.session);
  drawn.session._ask = (): void => { looks++; ask(); };
  arrive!(shard(0, 0, 1));
  await new Promise((r) => { setTimeout(r, 1300); });
  looks = 0;
  await new Promise((r) => { setTimeout(r, 300); });
  check('nothing is looked for once all has come', looks === 0 && drawn.session._order.bulks === 1, [looks, drawn.session._order.bulks]);
  written.length = 0;
  arrive!(shard(1, 1, 2));
  await new Promise((r) => { setTimeout(r, 60); });
  check('until a shard is lost again', written.some((chunk) => chunk[0] === 6), written.map((chunk) => chunk[0]));
  drawn.session._end(true);

  // The bulk messages handed over go with everything the page says.
  const { session } = await start();
  written.length = 0;
  session._order.bulk(0, 0, new ArrayBuffer(1));
  session.send('kd,65');
  await RESOLVED();
  check('a message says how many bulk ones were handed over', written.length === 1 && new DataView(written[0].buffer).getUint32(5) === 1, written);

  const outcome = async (offer: () => Promise<Response>, session: unknown): Promise<string> => {
    Object.assign(globalThis, { WebTransport: session, fetch: offer });
    return (await openWebTransport('https://desk.example/api/webtransport', {}, 50)).outcome;
  };
  class Mute extends Session { ready = new Promise<void>(() => {}); }
  check('why there is no session is told apart', [
    await outcome(() => Promise.reject(new TypeError('no route')), Session),
    await outcome(() => Promise.resolve(new Response(null, { status: 204 })), Session),
    await outcome(offered, Mute),
    await outcome(offered, undefined),
  ].join() === 'unreached,none,blocked,blocked');

  // A trial: the server hears of a page once its control stream opens, which waits for the path to have shown that it holds.
  const tried = async (answered: number): Promise<[string, number, number]> => {
    let streams = 0;
    let left = answered;
    let answer: (() => void) | null = null;
    class Tried extends Session {
      createBidirectionalStream(): Promise<object> { streams++; return super.createBidirectionalStream(); }
      datagrams = { ...new Session().datagrams, readable: new ReadableStream({ start: (c): void => { answer = (): void => c.enqueue(Uint8Array.of(0x0B)); } }), writable: new WritableStream({ write: (): void => { if (left-- > 0) answer!(); } }) };
    }
    Object.assign(globalThis, { WebTransport: Tried, fetch: offered });
    const { session, outcome } = await openWebTransport('https://desk.example/api/webtransport', {}, 1000, true);
    const before = streams;
    if (session) await session.begin();
    return [outcome, before, streams];
  };
  const holding = await tried(8);
  const linedNow = lines.length;
  const failing = await tried(3);
  check('and one given up has no line', lines.length === linedNow, lines.length - linedNow);
  check('a trial opens nothing of its own until it is begun', holding.join() === 'opened,0,1', holding);
  check('and is given up where few of its pings are answered', failing.join() === 'blocked,0,0', failing);

  // A session the entry page began: taken as it stands, asked for anew where it had stood and ended, and given up where it never did.
  class Ended extends Session { closed = Promise.resolve(); }
  class Refused extends Session { ready = Promise.reject(new Error('refused')); closed = Promise.reject(new Error('refused')); }
  const begun = async (kind: typeof Session): Promise<string> => {
    let asks = 0;
    Object.assign(globalThis, { WebTransport: kind });
    const early = { at: performance.now(), ticket: 'early', session: Promise.resolve(new WebTransport('https://desk.example/t')) };
    Object.assign(globalThis, { WebTransport: Session, fetch: () => { asks++; return offered(); } });
    return `${(await openWebTransport('https://desk.example/api/webtransport', {}, 1000, false, early)).outcome},${asks}`;
  };
  const early = [await begun(Session), await begun(Ended), await begun(Refused)];
  check('a session begun early is asked for again only where it had stood', early.join(' ') === 'opened,0 opened,1 blocked,0', early);

  // An early offer arriving after the fallback has begun must not leave a session behind.
  let deliver: (session: WebTransport | null) => void = () => {};
  let lateClosed = false;
  const delayed = { at: performance.now(), session: new Promise<WebTransport | null>((resolve) => { deliver = resolve; }) };
  Object.assign(globalThis, { WebTransport: Session, fetch: offered });
  const fallback = await openWebTransport('https://desk.example/api/webtransport', {}, 1000, false, delayed);
  deliver(standIn<WebTransport>({ close: () => { lateClosed = true; } }));
  await RESOLVED();
  check('an early session arriving after fallback is closed', fallback.outcome === 'opened' && lateClosed, lateClosed);
  fallback.session?._end(true);

  const timeout = Object.getOwnPropertyDescriptor(AbortSignal, 'timeout');
  Reflect.deleteProperty(AbortSignal, 'timeout');
  const without = await outcome(offered, Session);
  if (timeout) Object.defineProperty(AbortSignal, 'timeout', timeout);
  check('one begun early has its line by its own ticket', lines.some((l) => l.protocols.endsWith('.early')));
  check('a browser without AbortSignal.timeout gets its session', without === 'opened', without);
}

{
  // After 2^31 bulk messages a mark of 0 still waits for nothing.
  const got: string[] = [];
  const order = new LaneOrder(() => {}, (kind, data) => got.push(new TextDecoder().decode(data)));
  order.bulks = 0x80000001;
  order.control(TEXT, 0, bytes('cursor'));
  order.control(TEXT, 0x80000001, bytes('next'));
  check('a mark of 0 waits for nothing, however many came', got.join() === 'cursor,next', got);
}

console.log(`${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
