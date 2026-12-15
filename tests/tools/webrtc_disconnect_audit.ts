/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The `input` data channel across a peer connection that goes `disconnected`
 * and heals.
 *
 * The server opens its channels once per SCTP association and never reopens one
 * the client closed, and a peer connection that returns to `connected` within
 * the core's grace (`selkies-wr-core.ts`) makes no new one, so a client that
 * closed `input` on `disconnected` kept a moving picture with no keyboard or
 * clipboard for the rest of the session. The channel's lifetime is the
 * association's, as the `pointer` channel's already is.
 * @module
 */
import type { WebRTCSignaling } from '../../web/selkies-web-core/lib/signaling.ts';
import { WebRTCClient } from '../../web/selkies-web-core/lib/webrtc.ts';
import { standIn } from './stand_in.ts';

let failed = 0;
let passed = 0;

function check(name: string, ok: boolean, detail: unknown): void {
    if (ok) passed++;
    else failed++;
    process.stdout.write(`${ok ? 'PASS' : 'FAIL'}  [webrtc-disconnect] ${name}  ${JSON.stringify(detail)}\n`);
}

let loads = 0;
const client = new WebRTCClient(standIn<WebRTCSignaling>({}),
    standIn<HTMLVideoElement>({ load: (): void => { loads++; } }), 1);
const channel = { readyState: 'open' as RTCDataChannelState, closes: 0 };
client._send_channel = standIn<RTCDataChannel>({
    get readyState(): RTCDataChannelState { return channel.readyState; },
    close: (): void => { channel.closes++; channel.readyState = 'closed'; },
});

client._handleConnectionStateChange('connected');
client._handleConnectionStateChange('disconnected');
check('a disconnect leaves the input channel open',
    channel.closes === 0 && channel.readyState === 'open' && client.dataChannelOpen(),
    { ...channel, dataChannelOpen: client.dataChannelOpen() });
check('a disconnect still unloads the element', loads === 1, { loads });
client._handleConnectionStateChange('connected');
check('the input channel is open once the same peer connection heals',
    channel.readyState === 'open' && client.dataChannelOpen(),
    { ...channel, dataChannelOpen: client.dataChannelOpen() });

process.stdout.write(`[webrtc-disconnect] ${passed}/${passed + failed} passed\n`);
process.exitCode = failed ? 1 : 0;
