/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A WebRTC page whose ICE servers are still on their way.
 *
 * `WebRTCClient` (lib/webrtc.ts) runs over a stand-in peer connection and is
 * given the promise of its configuration, so it is pinned that the signaling
 * client connects at once; that an offer and a candidate that come first wait
 * for the servers, in their order; that a configuration that never comes
 * leaves the offer answered without them; that one which arrives for a closed
 * connection leaves it alone; and that a relay-only page is so throughout.
 *
 * A page open for longer than its TURN credentials live is driven over a clock
 * of the audit's: a later connection asks for the servers again once the
 * answer has aged, and not before; the request holds the offer back for a
 * moment at most, and where it fails or takes longer the connection has the
 * servers of before.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import type { PeerConfig } from '../../web/selkies-web-core/lib/webrtc.ts';
import type { WebRTCSignaling } from '../../web/selkies-web-core/lib/signaling.ts';
import { join } from 'node:path';
import { bind, literal, readSource, WEB } from './core_source.ts';
import { standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, did: string[], expected: string[]): void {
  const ok = did.join() === expected.join();
  if (!ok) failed++;
  said(`${ok ? 'PASS' : 'FAIL'}  [webrtc-late-config] ${label}  ${JSON.stringify(did)}`);
}

/** What the page did, in order. */
let did: string[] = [];
const servers = (config: RTCConfiguration): string => `${config.iceServers?.length ?? 0} ${config.iceTransportPolicy ?? 'all'}`;

/** A peer connection that notes what is asked of it. */
class FakePeer {
  signalingState = 'stable';
  localDescription = { type: 'answer', sdp: '' };
  constructor(config: RTCConfiguration) { did.push(`made ${servers(config)}`); }
  setConfiguration(config: RTCConfiguration): void { did.push(`configured ${servers(config)}`); }
  addIceCandidate(): Promise<void> { did.push('candidate'); return Promise.resolve(); }
  setRemoteDescription(): Promise<void> { did.push('offer'); return Promise.resolve(); }
  createAnswer(): Promise<object> { return Promise.resolve({ type: 'answer', sdp: '' }); }
  setLocalDescription(): Promise<void> { return Promise.resolve(); }
  getTransceivers(): object[] { return []; }
  getReceivers(): object[] { return []; }
  close(): void { this.signalingState = 'closed'; }
}

const store = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const page = globalThis;
Object.assign(page, { window: page, addEventListener: () => {}, localStorage: store, sessionStorage: store, RTCPeerConnection: FakePeer });
const said = console.log;
console.log = console.warn = () => {};
const { WebRTCClient } = await import('../../web/selkies-web-core/lib/webrtc.ts');

const settle = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 5); });
const CONFIG: PeerConfig = { iceServers: [{ urls: 'stun:a.test' }, { urls: 'turn:a.test' }] };

/** A client connected with the promise of a configuration, and what settles that promise. */
function connecting(forceTurn = false) {
  did = [];
  const signaling = standIn<WebRTCSignaling>({ connect: () => { did.push('signaling'); }, leave: () => {}, sendSDP: () => { did.push('answer'); } });
  const client = new WebRTCClient(signaling, standIn<HTMLVideoElement>({}), 1);
  const config = Promise.withResolvers<PeerConfig>();
  client.forceTurn = forceTurn;
  client.rtcPeerConfig = config.promise;
  client.connect();
  const signal = (): void => {
    client._onSDP(standIn<RTCSessionDescription>({ type: 'offer', sdp: '' }));
    client._onSignalingICE(standIn<RTCIceCandidate>({ candidate: 'relay' }));
  };
  return { client, config, signal };
}

{
  const { config, signal } = connecting();
  signal();
  await settle();
  check('signaling connects before the servers are known, and the offer waits for them', did, ['made 0 all', 'signaling']);
  config.resolve(CONFIG);
  await settle();
  check('the offer and its candidate follow the servers', did, ['made 0 all', 'signaling', 'configured 2 all', 'offer', 'candidate', 'answer']);
}
{
  const { client, config } = connecting();
  config.resolve(CONFIG);
  await settle();
  did = [];
  client.reset();
  check('a later connection is made with the servers', did, ['made 2 all', 'signaling']);
}
{
  const { config, signal } = connecting();
  signal();
  config.reject(new Error('refused'));
  await settle();
  check('an offer is answered without servers that never come', did, ['made 0 all', 'signaling', 'offer', 'candidate', 'answer']);
}
{
  const { client, config } = connecting();
  client.close();
  config.resolve(CONFIG);
  await settle();
  check('a closed connection is left alone', did, ['made 0 all', 'signaling']);
}

/** The audit's clock. */
let clock = Date.now();
Date.now = (): number => clock;
const HOUR = 60 * 60 * 1000;

/** A page connected with an answer of this lifetime, whose next ones the audit gives in the order they are asked for. */
async function connected(lifetimeDuration?: string) {
  const { client, config, signal } = connecting();
  const asked: (PromiseWithResolvers<PeerConfig> & { signal: AbortSignal })[] = [];
  client.renewPeerConfig = (signal) => {
    did.push('asked');
    const answer = { ...Promise.withResolvers<PeerConfig>(), signal };
    asked.push(answer);
    return answer.promise;
  };
  config.resolve({ ...CONFIG, lifetimeDuration });
  await settle();
  /** Connects again this much later, as after a cut. */
  const again = (later: number): void => { clock += later; did = []; client.reset(); };
  return { again, asked, signal };
}
const NEW: PeerConfig = { iceServers: [{ urls: 'stun:b.test' }, { urls: 'turn:b.test' }, { urls: 'turns:b.test' }], lifetimeDuration: '86400s' };
const MADE = ['made 2 all', 'signaling'];
const ASKED = ['asked', 'made 0 all', 'signaling'];
const ANSWERED = ['offer', 'candidate', 'answer'];

{
  const { again, asked, signal } = await connected('86400s');
  again(5 * HOUR);
  check('credentials good for a day are used again five hours later', did, MADE);
  again(2 * HOUR);
  signal();
  await settle();
  check('two hours on they are asked for again, beside the signaling, and the offer waits', did, ASKED);
  asked[0].resolve(NEW);
  await settle();
  check('the connection has the new ones', did, [...ASKED, 'configured 3 all', ...ANSWERED]);
  again(5 * HOUR);
  check('and so has the next, which does not ask', did, ['made 3 all', 'signaling']);
}
{
  const { again } = await connected();
  again(HOUR - 1);
  check('an answer that names no lifetime is used for an hour', did, MADE);
  again(1);
  check('and asked for again after it', did, ASKED);
}
{
  const { again, asked, signal } = await connected('3600s');
  again(HOUR);
  asked[0].reject(new Error('refused'));
  signal();
  await settle();
  check('a request that fails leaves the connection the old ones', did, [...ASKED, 'configured 2 all', ...ANSWERED]);
  again(0);
  check('and the next asks again', did, ASKED);
  again(0);
  check('having ended the requests before it', asked.map((a) => String(a.signal.aborted)), ['true', 'true', 'false']);
}
{
  const { again, asked, signal } = await connected('3600s');
  again(HOUR);
  signal();
  const offered = performance.now();
  while (!did.includes('answer') && performance.now() - offered < 3000) await settle();
  check('an offer is answered with the old ones where none come for a second', did, [...ASKED, 'configured 2 all', ...ANSWERED]);
  asked[0].resolve(NEW);
  await settle();
  again(0);
  check('and those that come later are the next connection\'s', did, ['made 3 all', 'signaling']);
}
{
  const taken = Object.getOwnPropertyDescriptor(FakePeer.prototype, 'setConfiguration');
  if (!taken) throw new Error('the stand-in takes no configuration');
  const { again, asked } = await connected('3600s');
  Reflect.deleteProperty(FakePeer.prototype, 'setConfiguration');
  again(HOUR);
  check('an engine that takes none once a connection is made connects at once', did, ['asked', ...MADE]);
  asked[0].resolve(NEW);
  await settle();
  again(0);
  check('and has the new ones on the next', did, ['made 3 all', 'signaling']);
  Object.defineProperty(FakePeer.prototype, 'setConfiguration', taken);
}
{
  const { config } = connecting(true);
  config.resolve(CONFIG);
  await settle();
  check('a relay-only page is so from the start', did, ['made 0 relay', 'signaling', 'configured 2 relay']);
}

// The core's own request, with the page's token in the URL: asked as the first one was answered.
{
  const source = readSource(join(WEB, 'selkies-wr-core.ts'));
  for (const withToken of [true, false]) {
    const headers: unknown[] = [];
    const ask = bind(literal(source, 'askTurn'), {
      asksWithToken: withToken, getRoutePrefix: () => '', sessionAuthHeaders: () => ({ Authorization: 'Bearer t' }),
      fetch: (_url: string, options: RequestInit) => { headers.push(options.headers); },
    });
    ask(new AbortController().signal);
    check(`the servers are asked for ${withToken ? 'with' : 'without'} the token where the first request was taken so`, headers.map((h) => JSON.stringify(h)), [withToken ? '{"Authorization":"Bearer t"}' : '{}']);
  }
}

said(`[webrtc-late-config] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
