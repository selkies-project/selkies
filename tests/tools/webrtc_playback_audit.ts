/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** Tests playback requests settling across a gesture or a closed client. @module */
import type { WebRTCSignaling } from '../../web/selkies-web-core/lib/signaling.ts';
import { standIn } from './stand_in.ts';

const page = globalThis;
Object.assign(page, { window: page, addEventListener: () => {}, MediaStream: class {} });
const { WebRTCClient } = await import('../../web/selkies-web-core/lib/webrtc.ts');
let failed = 0;
function check(label: string, ok: boolean): void {
  console.log(`${ok ? 'PASS' : 'FAIL'}  [webrtc-playback] ${label}`);
  if (!ok) failed++;
}

let rejectFirst: (reason: Error) => void = () => {};
const pending = new Promise<void>((_resolve, reject) => { rejectFirst = reject; });
let calls = 0;
const video = standIn<HTMLVideoElement>({
  srcObject: new MediaStream(),
  play: () => ++calls === 1 ? pending : Promise.resolve(),
});
const signal = standIn<WebRTCSignaling>({ leave: () => {} });
const client = new WebRTCClient(signal, video, 1);
let prompts = 0;
client.onplaystreamrequired = () => { prompts++; };
client.playStream();
client.playStream();
await Promise.resolve();
rejectFirst(new Error('interrupted'));
await new Promise((resolve) => { setTimeout(resolve, 0); });
check('an older rejection does not ask for a gesture after playback starts', prompts === 0);

prompts = 0;
const failure = Promise.reject(new Error('autoplay refused'));
const denied = new WebRTCClient(signal, standIn<HTMLVideoElement>({ srcObject: new MediaStream(), play: () => failure }), 1);
denied.onplaystreamrequired = () => { prompts++; };
denied.playStream();
await new Promise((resolve) => { setTimeout(resolve, 0); });
check('the current rejection asks for a gesture', prompts === 1);
const beforeClose = prompts;

let rejectClosed: (reason: Error) => void = () => {};
const closing = new Promise<void>((_resolve, reject) => { rejectClosed = reject; });
const closed = new WebRTCClient(signal, standIn<HTMLVideoElement>({ srcObject: new MediaStream(), play: () => closing }), 1);
closed.onplaystreamrequired = () => { prompts++; };
closed.playStream();
closed.close();
rejectClosed(new Error('closed'));
await new Promise((resolve) => { setTimeout(resolve, 0); });
check('a closed client does not ask for a gesture', prompts === beforeClose);

let rejectReset: (reason: Error) => void = () => {};
const resetting = new Promise<void>((_resolve, reject) => { rejectReset = reject; });
const reset = new WebRTCClient(signal, standIn<HTMLVideoElement>({ srcObject: new MediaStream(), play: () => resetting }), 1);
reset.onplaystreamrequired = () => { prompts++; };
reset.peerConnection = standIn<RTCPeerConnection>({ signalingState: 'stable', close: () => {} });
reset.connect = () => {};
reset.playStream();
reset.reset();
rejectReset(new Error('replaced'));
await new Promise((resolve) => { setTimeout(resolve, 0); });
check('a replaced connection does not ask for a gesture', prompts === beforeClose);
process.exit(failed ? 1 : 0);
