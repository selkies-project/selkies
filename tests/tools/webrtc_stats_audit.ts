/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** Tests the connection's statistics settling where the browser never gives them, as Firefox does for a connection closed meanwhile. @module */
import { mock } from 'node:test';

import type { WebRTCSignaling } from '../../web/selkies-web-core/lib/signaling.ts';
import { standIn } from './stand_in.ts';

const page = globalThis;
Object.assign(page, { window: page, addEventListener: () => {} });
const { WebRTCClient } = await import('../../web/selkies-web-core/lib/webrtc.ts');
let failed = 0;
function check(label: string, ok: boolean): void {
  console.log(`${ok ? 'PASS' : 'FAIL'}  [webrtc-stats] ${label}`);
  if (!ok) failed++;
}

mock.timers.enable({ apis: ['setTimeout'] });
const client = new WebRTCClient(standIn<WebRTCSignaling>({}), standIn<HTMLVideoElement>({}), 1);
const settled = async (getStats: () => Promise<RTCStatsReport>, ms: number): Promise<string> => {
  let state = 'waiting';
  client.peerConnection = standIn<RTCPeerConnection>({ getStats });
  client.getConnectionStats().then(() => { state = 'given'; }, () => { state = 'refused'; });
  mock.timers.tick(ms);
  for (let i = 0; i < 5; i++) await Promise.resolve();
  return state;
};
const none = standIn<RTCStatsReport>({ forEach: () => {} });
check('statistics the browser gives are passed on', await settled(() => Promise.resolve(none), 0) === 'given');
check('a slow browser is waited for', await settled(() => new Promise(() => {}), 2000) === 'waiting');
check('statistics never given are refused', await settled(() => new Promise(() => {}), 10_000) === 'refused');
process.exit(failed ? 1 : 0);
