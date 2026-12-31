/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Drives the page's rebuilding of video sent in datagrams
 * (`web/selkies-web-core/lib/webtransport-repair.ts`) in Node: shards made
 * here by the code's definition, lost, reordered, and asked for again, and a
 * parity shard the server's own test (`wt::repair`) holds to the same bytes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { rebuildShards, ShardJoiner, type ShardsMissing } from '../../web/selkies-web-core/lib/webtransport-repair.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [webtransport-repair] ${label}  ${JSON.stringify(detail)}`);
}

/** A product in GF(2^8) modulo 0x11D, bit by bit: nothing shared with the code under test. */
function mul(a: number, b: number): number {
  let out = 0;
  for (; b; b >>= 1) {
    if (b & 1) out ^= a;
    a = (a << 1) ^ (a & 0x80 ? 0x11D : 0);
  }
  return out;
}

const INVERSE = Array.from({ length: 256 }, (_, a) => { for (let b = 1; b < 256; b++) if (mul(a, b) === 1) return b; return 0; });

/** The datagrams of message `number`: `size` bytes a shard, `extra` parity shards, one block. */
function shardsOf(number: number, message: Uint8Array, size: number, extra: number, controls = 0): Uint8Array[] {
  const have = Math.ceil(message.byteLength / size);
  return Array.from({ length: have + extra }, (_, place) => {
    const body = new Uint8Array(place < have ? Math.min(size, message.byteLength - place * size) : size);
    if (place < have) body.set(message.subarray(place * size, place * size + size));
    else for (let i = 0; i < message.byteLength; i++) body[i % size] ^= mul(message[i], INVERSE[(160 + place - have) ^ Math.floor(i / size)]);
    const out = new Uint8Array(19 + body.byteLength);
    const view = new DataView(out.buffer);
    out[0] = 0x0A;
    view.setUint32(1, number);
    view.setUint32(5, controls);
    view.setUint32(9, message.byteLength);
    out.set([0, place, have, extra], 13);
    view.setUint16(17, 40);
    out.set(body, 19);
    return out;
  });
}

let state = 12345;
/** A number under `n`, the same every run. */
const random = (n: number): number => { state = (state * 1103515245 + 12345) & 0x7FFFFFFF; return Math.floor((state / 0x80000000) * n); };
const message = (len: number): Uint8Array => Uint8Array.from({ length: len }, (_, i) => (i * 31) % 251);
const same = (a: ArrayBuffer | undefined, b: Uint8Array): boolean => !!a && Buffer.compare(Buffer.from(a), Buffer.from(b)) === 0;

/** A joiner and what it handed over, by number. */
function joiner(): { join: ShardJoiner; got: Map<number, ArrayBuffer> } {
  const got = new Map<number, ArrayBuffer>();
  return { join: new ShardJoiner((number, _controls, data) => got.set(number, data)), got };
}

{
  // The same bytes as `wt::repair::tests::the_parity_is_the_pages`.
  const parity = shardsOf(0, message(10), 4, 2).slice(3).map((s) => Buffer.from(s.subarray(19)).toString('hex'));
  check('the parity of ten bytes in shards of four', parity.join() === 'ab9fe425,ba070ecf', parity);
}
{
  const wrong: string[] = [];
  for (const [len, extra] of [[1, 1], [999, 2], [2_000, 5], [14_000, 3], [14_321, 8], [14_000, 17], [60_000, 12]]) {
    for (let round = 0; round < 40; round++) {
      const { join, got } = joiner();
      const left = shardsOf(0, message(len), 1000, extra);
      for (let i = 0; i < extra; i++) left.splice(random(left.length), 1);
      for (let i = left.length - 1; i > 0; i--) { const j = random(i + 1); [left[i], left[j]] = [left[j], left[i]]; }
      for (const shard of left) join.push(shard, 0);
      if (!same(got.get(0), message(len))) wrong.push(`${len}/${extra}`);
    }
  }
  check('any as many shards as the data rebuild it, in any order', wrong.length === 0, wrong);
}
{
  const { join, got } = joiner();
  const all = shardsOf(0, message(5000), 1000, 1);
  all.filter((_, place) => place !== 1 && place !== 3).forEach((s) => { join.push(s, 0); });
  check('one short of that is not handed over', got.size === 0);
  shardsOf(1, message(500), 1000, 0).forEach((s) => { join.push(s, 1); });
  const asked = join.missing(10);
  check('and what the parity does not cover is asked for, with one to spare', JSON.stringify(asked) === JSON.stringify([{ number: 0, places: [[0, 1], [0, 3]] }]), asked);
  check('once a round trip', join.missing(30).length === 0);
  join.push(all[1], 50);
  check('the shard sent again completes it', same(got.get(0), message(5000)), [...got.keys()]);
  check('and nothing is asked for any more', join.missing(500).length === 0);
}
{
  const { join } = joiner();
  shardsOf(0, message(5000), 1000, 2).filter((_, place) => ![1, 3, 6].includes(place)).forEach((s) => { join.push(s, 0); });
  shardsOf(1, message(500), 1000, 0).forEach((s) => { join.push(s, 1); });
  shardsOf(2, message(9000), 1000, 0).filter((_, place) => place > 3).forEach((s) => { join.push(s, 2); });
  shardsOf(3, message(500), 1000, 0).forEach((s) => { join.push(s, 3); });
  const counts = [10, 100, 300, 500].map((now) => join.missing(now).find((m) => m.number === 2)?.places.length);
  check('one to spare, then twice as many, then all that is missing', counts.join() === '4,4,4,4', counts);
}
{
  const { join } = joiner();
  shardsOf(0, message(5000), 1000, 2).filter((_, place) => ![1, 3, 6].includes(place)).forEach((s) => { join.push(s, 0); });
  shardsOf(1, message(500), 1000, 0).forEach((s) => { join.push(s, 1); });
  const [first, second, third] = [10, 100, 300].map((now) => join.missing(now)[0]?.places);
  check('a lost parity shard is as good, and the second time twice as many', JSON.stringify([first, second]) === '[[[0,1],[0,3]],[[0,1],[0,3],[0,6]]]', [first, second]);
  check('and the third time all that is missing', JSON.stringify(third) === '[[0,1],[0,3],[0,6]]', third);
}
{
  const { join, got } = joiner();
  shardsOf(0, message(100), 1000, 0).forEach((s) => { join.push(s, 0); });
  shardsOf(2, message(100), 1000, 0).forEach((s) => { join.push(s, 1); });
  const asked: ShardsMissing[] = join.missing(10);
  check('a message lost whole is asked for whole', JSON.stringify(asked) === '[{"number":1,"places":[]}]', asked);
  join.done(1, 11);
  check('until it came on a stream', join.missing(500).length === 0, [...got.keys()]);
}
{
  const { join } = joiner();
  const all = shardsOf(0, message(5000), 1000, 0);
  all.slice(0, 3).forEach((s) => { join.push(s, 0); });
  check('the end of the newest message is waited for', join.missing(10).length === 0);
  const asked = join.missing(80);
  check('and asked for once it is late', asked.length === 1 && asked[0].places.length === 0, asked);
}
{
  const { join, got } = joiner();
  check('a message of which nothing came is not known of', join.missing(1000).length === 0);
  join.sent(1, 1000);
  const asked = join.missing(1010);
  check('until the server says the lane is quiet', JSON.stringify(asked) === '[{"number":0,"places":[]}]', asked);
  shardsOf(0, message(100), 1000, 0).forEach((s) => { join.push(s, 1100); });
  join.sent(1, 1200);
  check('and it is asked for no more once it came', got.size === 1 && join.missing(2000).length === 0);
}
{
  const { join, got } = joiner();
  const [shard] = shardsOf(0, message(100), 1000, 0);
  const bad = [shard.slice(0, 19), shard.slice(0, 5), Uint8Array.from([0x0A])];
  const huge = shard.slice(); new DataView(huge.buffer).setUint32(9, 0xFFFFFFFF);
  const far = shard.slice(); new DataView(far.buffer).setUint32(1, 100_000);
  for (const s of [...bad, huge, far]) join.push(s, 0);
  check('nonsense is dropped', got.size === 0 && join.missing(1000).length === 0);
  join.push(shard, 0);
  join.push(shard, 0);
  check('and a shard that came twice counts once', got.size === 1);
}
{
  const data = Array.from({ length: 160 }, () => Uint8Array.from({ length: 1100 }, () => random(256)));
  const flat = new Uint8Array(160 * 1100);
  data.forEach((shard, i) => { flat.set(shard, i * 1100); });
  const parity = shardsOf(0, flat, 1100, 16).slice(160).map((s, number) => ({ number, bytes: s.subarray(19) }));
  const lossy: (Uint8Array | null)[] = data.map((shard, i) => (i % 10 === 0 ? null : shard));
  const began = performance.now();
  const whole = rebuildShards(lossy, parity, 1100);
  const took = performance.now() - began;
  check('a tenth of a key frame is rebuilt', whole && lossy.every((s, i) => !!s && Buffer.compare(s, data[i]) === 0), `${took.toFixed(1)} ms`);
}

console.log(`${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
