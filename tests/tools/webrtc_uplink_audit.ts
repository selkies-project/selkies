/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The input channel, microphone, and camera over a WebRTC reconnect in place.
 *
 * `WebRTCClient` (lib/webrtc.ts) runs over a stand-in peer connection whose
 * offers reserve both uplinks, so it is pinned that the devices that were on
 * go out over the next connection without being asked for again, the camera in
 * the codec picked for it; that a track that ended meanwhile, and a device
 * turned off before the next offer, do not; that one turned on in between
 * goes out with that offer; that turning the devices off stops them within the
 * call, as a dialog may hold the page right after it; and that a camera turned
 * on again at once stays the one sent; and that a device a new offer has no
 * m-line for is named, the other one going out.
 * A replacement input channel restores the session once and retries only
 * the two still offers if either send throws on the first server message.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { isDeepStrictEqual } from 'node:util';
import { join } from 'node:path';
import vm from 'node:vm';
import { WEB, declaration, readSource } from './core_source.ts';
import type { WebRTCSignaling } from '../../web/selkies-web-core/lib/signaling.ts';
import { standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [webrtc-uplink] ${label}  ${JSON.stringify(detail)}`);
}

/** A device's track. */
class FakeTrack {
  readonly kind: string;
  readyState: MediaStreamTrackState = 'live';
  constructor(kind: string) { this.kind = kind; }
  stop(): void { this.readyState = 'ended'; }
  addEventListener(): void {}
}

interface Encoding { active: boolean; codec?: { mimeType: string } }

/** An uplink's sender: the track it sends and its one encoding. A closed connection's takes no track. */
class FakeSender {
  track: FakeTrack | null = null;
  encodings: Encoding[] = [{ active: true }];
  closed = false;
  getParameters(): object {
    return { encodings: this.encodings, codecs: ['video/H264', 'video/VP9'].map((mimeType) => ({ mimeType, clockRate: 90000 })) };
  }
  setParameters(params: { encodings: Encoding[] }): Promise<void> { this.encodings = params.encodings; return Promise.resolve(); }
  replaceTrack(track: FakeTrack | null): Promise<void> {
    if (this.closed) return Promise.reject(new DOMException('closed', 'InvalidStateError'));
    this.track = track;
    return Promise.resolve();
  }
}

/** The peer connections made, each with an uplink for the microphone and one for the camera. */
const peers: FakePeer[] = [];
class FakePeer {
  signalingState = 'stable';
  connectionState = 'new';
  localDescription = { type: 'answer', sdp: '' };
  mic = new FakeSender();
  cam = new FakeSender();
  constructor() { peers.push(this); }
  getTransceivers(): object[] {
    return [{ mid: 'mic', direction: 'recvonly', sender: this.mic }, { mid: 'cam', direction: 'recvonly', sender: this.cam }];
  }
  getReceivers(): object[] { return []; }
  setRemoteDescription(): Promise<void> { return Promise.resolve(); }
  createAnswer(): Promise<object> { return Promise.resolve({ type: 'answer', sdp: '' }); }
  setLocalDescription(): Promise<void> { return Promise.resolve(); }
  close(): void { this.mic.closed = this.cam.closed = true; }
}

let prompts = 0;
const store = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
const page = globalThis;
Object.assign(page, { window: page, addEventListener: () => {}, localStorage: store, sessionStorage: store, RTCPeerConnection: FakePeer });
Object.defineProperty(page, 'navigator', { configurable: true, value: { userAgent: '', mediaDevices: {
  getUserMedia: (want: { audio: unknown }) => {
    prompts++;
    const tracks = [new FakeTrack(want.audio ? 'audio' : 'video')];
    return Promise.resolve({ getTracks: () => tracks, getAudioTracks: () => tracks, getVideoTracks: () => tracks });
  },
} } });
console.warn = () => {};
const said = console.log;
const { WebRTCClient } = await import('../../web/selkies-web-core/lib/webrtc.ts');

const OFFER = 'v=0\r\nm=audio 9 X 1\r\na=mid:mic\r\na=recvonly\r\nm=video 9 X 1\r\na=mid:cam\r\na=recvonly\r\n';
type Client = InstanceType<typeof WebRTCClient>;

/** A connected client whose first offer is answered. */
async function connected(): Promise<Client> {
  const client = new WebRTCClient(standIn<WebRTCSignaling>({ connect: () => {}, leave: () => {}, sendSDP: () => {} }), standIn<HTMLVideoElement>({}), 1);
  client.connect();
  await offer(client);
  return client;
}

/** The server's offer on the client's current connection, answered; what the answer logs is left out. */
async function offer(client: Client, sdp = OFFER): Promise<FakePeer> {
  console.log = () => {};
  client._onSDP(standIn<RTCSessionDescription>({ type: 'offer', sdp }));
  await new Promise((resolve) => { setTimeout(resolve, 5); });
  console.log = said;
  const peer = peers.at(-1);
  if (!peer) throw new Error('no peer connection');
  return peer;
}

/** What a connection's uplinks send. */
const sends = (peer: FakePeer): unknown => ({ mic: peer.mic.track?.readyState ?? null, cam: peer.cam.track?.readyState ?? null, codec: peer.cam.encodings[0]?.codec?.mimeType ?? null, prompts });

/** An input channel that records every attempt, even a send the browser refuses. */
function input(client: Client, refused: string[]) {
  const sent: string[] = [];
  class FakeInput extends EventTarget {
    label = 'input';
    readyState: RTCDataChannelState = 'open';
    close(): void { this.readyState = 'closed'; }
    send(data: unknown): void {
      if (typeof data !== 'string') throw new Error('expected text');
      sent.push(data);
      if (refused.includes(data)) throw new DOMException('refused', 'OperationError');
    }
  }
  const channel = standIn<RTCDataChannel>(new FakeInput());
  client._onPeerdDataChannel(standIn<RTCDataChannelEvent>({ channel }));
  channel.dispatchEvent(new Event('open'));
  const message = (data: string | ArrayBuffer = '_sent,1'): void => {
    const event = new MessageEvent('message', { data });
    channel.dispatchEvent(event);
    channel.onmessage?.(event);
  };
  return { channel, sent, message };
}

{
  const client = await connected();
  const parts = '_stillparts,1', still = '_still,1';
  const pair = [parts, still];
  const opening = [...pair, '_gz,1', ...pair, 'SETTINGS'];
  const events = ['kd,65', 'm,75,60,1,0', 'js,b,0,1,1'];
  let tiles = 0;
  client.onstill = () => { tiles++; };
  client.ondatachannelopen = () => { client.sendDataChannelMessage('SETTINGS'); };
  for (const refused of [[], [parts], [still], pair]) {
    const { sent, message } = input(client, refused);
    message();
    for (const event of events) client.sendDataChannelMessage(event);
    const expected = [...opening, ...events];
    if (refused.length) expected.push(...pair);
    message();
    const retried = isDeepStrictEqual(sent, expected);
    message();
    check('either refusal retries the pair just once on the next message, without replaying input',
      retried && isDeepStrictEqual(sent, expected), { refused, sent });
  }
  const old = input(client, [parts]);
  old.message();
  const current = input(client, []);
  let late = 0;
  client.onerror = client.ondatachannelclose = () => { late++; };
  old.message('_gz,1');
  old.channel.onerror?.(standIn<RTCErrorEvent>({}));
  old.channel.onclose?.(new Event('close'));
  current.message();
  current.message(Uint8Array.of(0x08, 0).buffer);
  check('a replaced channel cannot retry, enable gzip, or report a close or error',
    !late && !client._gzTx && isDeepStrictEqual(old.sent, opening), old.sent);
  check('still updates on the new channel need no acknowledgment of the parts offer',
    tiles === 1 && isDeepStrictEqual(current.sent, opening), current.sent);
  client.reset();
  const next = input(client, []);
  next.message();
  check('a reconnect negotiates both offers and restores settings again', isDeepStrictEqual(next.sent, opening), next.sent);
}

{
  const client = await connected();
  await client.setMicrophone(true);
  await client.setWebcam(true, null, { codec: 'h264' });
  await client.setWebcamCodec('vp9');
  prompts = 0;
  client.reset();
  const peer = await offer(client);
  check('the microphone and the camera go out over the next connection, the camera in its codec',
    JSON.stringify(sends(peer)) === JSON.stringify({ mic: 'live', cam: 'live', codec: 'video/VP9', prompts: 0 }), sends(peer));
  await client.setMicrophone(false);
  await client.setWebcam(false);
  client.reset();
  const later = await offer(client);
  check('turned off, neither does', later.mic.track === null && later.cam.track === null, sends(later));
}
{
  const client = await connected();
  await client.setMicrophone(true);
  await client.setWebcam(true);
  client._micStream?.getTracks()[0]?.stop();
  client.webcamTrack?.stop();
  client.reset();
  const peer = await offer(client);
  check('a track that ended meanwhile is left out', peer.mic.track === null && peer.cam.track === null, sends(peer));
}
{
  const client = await connected();
  client.reset();
  const on = await Promise.all([client.setMicrophone(true), client.setWebcam(true)]).catch(String);
  const peer = await offer(client);
  check('a device turned on before the next offer goes out with it',
    String(on) === 'true,true' && peer.mic.track?.readyState === 'live' && peer.cam.track?.readyState === 'live', { on, sends: sends(peer) });
}
{
  const client = await connected();
  await client.setMicrophone(true);
  await client.setWebcam(true);
  const [mic, cam] = [client._micStream?.getTracks()[0], client.webcamTrack];
  const off = [client.setMicrophone(false), client.setWebcam(false)];
  const held = { mic: mic?.readyState, cam: cam?.readyState, streams: Boolean(client._micStream ?? client._webcamStream) };
  check('turned off, both devices are let go before anything is waited for', held.mic === 'ended' && held.cam === 'ended' && !held.streams, held);
  const on = await Promise.all([client.setMicrophone(true), client.setWebcam(true)]);
  await Promise.all(off);
  const peer = peers.at(-1);
  check('turned on again at once, both go out', peer?.mic.track?.readyState === 'live' && peer.cam.track?.readyState === 'live'
    && peer.cam.encodings[0]?.active === true, { on, sends: peer && sends(peer), active: peer?.cam.encodings[0]?.active });
}
{
  const client = await connected();
  const withheld: string[] = [];
  client.onuplinkwithheld = (device) => { withheld.push(device); };
  await client.setMicrophone(true);
  await client.setWebcam(true);
  client.reset();
  await offer(client);
  check('an offer of both withholds none', withheld.length === 0, withheld);
  client.reset();
  const peer = await offer(client, OFFER.slice(0, OFFER.indexOf('m=video')));
  check('a camera the next offer leaves out is named', withheld.join() === 'webcam' && peer.mic.track?.readyState === 'live', { withheld, sends: sends(peer) });
}
{
  const client = await connected();
  const [mic] = peers.slice(-1).map((peer) => peer.mic);
  if (mic) mic.closed = true;
  const refused = await client.setMicrophone(true).then(() => false, () => true);
  check('a microphone its sender refuses is let go', refused && !client._micStream, { refused, held: Boolean(client._micStream) });
}

{
  const client = await connected();
  const original = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  const answers: ((stream: MediaStream) => void)[] = [];
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { userAgent: '', mediaDevices: {
    getUserMedia: () => new Promise<MediaStream>((resolve) => { answers.push(resolve); }),
  } } });
  const first = client.setMicrophone(true);
  await client.setMicrophone(false);
  const second = client.setMicrophone(true);
  const oldTrack = new FakeTrack('audio');
  const newTrack = new FakeTrack('audio');
  const stream = (track: FakeTrack): MediaStream => standIn<MediaStream>({ getTracks: () => [standIn<MediaStreamTrack>(track)], getAudioTracks: () => [standIn<MediaStreamTrack>(track)] });
  answers[0](stream(oldTrack));
  const firstResult = await first;
  if (answers[1]) answers[1](stream(newTrack));
  const secondResult = await second;
  check('a withdrawn microphone prompt cannot cancel the next request', answers.length === 2 && firstResult === null && secondResult === true && oldTrack.readyState === 'ended' && client._micStream?.getAudioTracks()[0] === standIn<MediaStreamTrack>(newTrack));
  await client.setMicrophone(false);
  if (original) Object.defineProperty(globalThis, 'navigator', original);
}

{
  const client = await connected();
  const original = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  let reject: () => void = () => {};
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { userAgent: '', mediaDevices: {
    getUserMedia: () => new Promise<MediaStream>((_resolve, fail) => { reject = () => fail(new Error('denied')); }),
  } } });
  const pending = client.setMicrophone(true);
  await client.setMicrophone(false);
  reject();
  check('a denied microphone prompt after cancellation is ignored', await pending === null);
  if (original) Object.defineProperty(globalThis, 'navigator', original);
}

{
  const source = readSource(join(WEB, 'selkies-wr-core.ts'));
  const resolutions: ((value: boolean | null) => void)[] = [];
  const webrtc = { setMicrophone: (): Promise<boolean | null> => new Promise((resolve) => { resolutions.push(resolve); }) };
  const nothing = (): void => {};
  const build: unknown = vm.runInThisContext(`(webrtc, postSidebarButtonUpdate, isCaptureRefusal, console) => {
    let microphoneAttempt = 0, microphoneStarting = false, isMicrophoneActive = false, micDemandRefused = false, preferredInputDeviceId = null;
    ${declaration(source, 'setMicrophone')}
    return { setMicrophone, active: () => isMicrophoneActive };
  }`);
  if (typeof build !== 'function') throw new Error('dashboard microphone handler did not build');
  const handler: unknown = Reflect.apply(build, undefined, [webrtc, nothing, () => false, { error: nothing }]);
  /** Narrows the handler built from the dashboard source. */
  function isHandler(value: unknown): value is { setMicrophone(on: boolean): void; active(): boolean } {
    return !!value && typeof value === 'object' && 'setMicrophone' in value && typeof value.setMicrophone === 'function' && 'active' in value && typeof value.active === 'function';
  }
  if (!isHandler(handler)) throw new Error('invalid microphone handler');
  handler.setMicrophone(true);
  handler.setMicrophone(false);
  handler.setMicrophone(true);
  resolutions[2](true);
  await new Promise((resolve) => { setImmediate(resolve); });
  resolutions[0](null);
  resolutions[1](true);
  await new Promise((resolve) => { setImmediate(resolve); });
  check('an older microphone toggle cannot overwrite the latest dashboard state', handler.active());
}

{
  const source = readSource(join(WEB, 'selkies-wr-core.ts'));
  const start = source.indexOf("if (message.context === 'input' && message.deviceId)");
  if (start < 0) throw new Error('input-device handler missing');
  let depth = 0, end = start;
  for (let i = source.indexOf('{', start); i < source.length; i++) {
    if (source[i] === '{') depth++;
    if (source[i] === '}' && --depth === 0) { end = i + 1; break; }
  }
  const calls: boolean[] = [];
  let finish: () => void = () => {};
  const webrtc = { setMicrophone: (on: boolean): Promise<boolean> => {
    calls.push(on);
    if (calls.length === 1) return new Promise((resolve) => { finish = () => resolve(true); });
    return Promise.resolve(true);
  } };
  const nothing = (): void => {};
  const build: unknown = vm.runInThisContext(`(webrtc, postSidebarButtonUpdate, console) => {
    let isMicrophoneActive = true, microphoneStarting = false, preferredInputDeviceId = '', micDemandRefused = false, microphoneAttempt = 0;
    const isCaptureRefusal = () => false;
    ${declaration(source, 'setMicrophone')}
    function select(message) { ${source.slice(start, end)} }
    return { select, setMicrophone };
  }`);
  if (typeof build !== 'function') throw new Error('input-device handler did not build');
  const handler: unknown = Reflect.apply(build, undefined, [webrtc, nothing, { error: nothing }]);
  /** Narrows the handlers built from the dashboard source. */
  function isHandler(value: unknown): value is { select(message: object): void; setMicrophone(on: boolean): void } {
    return !!value && typeof value === 'object' && 'select' in value && typeof value.select === 'function' && 'setMicrophone' in value && typeof value.setMicrophone === 'function';
  }
  if (!isHandler(handler)) throw new Error('invalid input-device handler');
  handler.select({ context: 'input', deviceId: 'new' });
  handler.setMicrophone(false);
  handler.select({ context: 'input', deviceId: 'another' });
  finish();
  await new Promise((resolve) => { setImmediate(resolve); });
  check('turning off during an input-device switch does not reopen the microphone', calls.join(',') === 'false,false', calls);
}

{
  const source = readSource(join(WEB, 'selkies-wr-core.ts'));
  let reject: () => void = () => {};
  let calls = 0;
  const webrtc = { setMicrophone: (): Promise<boolean> => {
    calls++;
    return new Promise((_resolve, fail) => { reject = () => fail(new Error('denied')); });
  } };
  const nothing = (): void => {};
  const build: unknown = vm.runInThisContext(`(webrtc, postSidebarButtonUpdate, console) => {
    let microphoneAttempt = 0, microphoneStarting = false;
    let isMicrophoneActive = false, micDemandRefused = false, preferredInputDeviceId = null;
    const isCaptureRefusal = () => true;
    ${declaration(source, 'setMicrophone')}
    return { setMicrophone, state: () => [isMicrophoneActive, micDemandRefused] };
  }`);
  if (typeof build !== 'function') throw new Error('microphone handler did not build');
  const handler: unknown = Reflect.apply(build, undefined, [webrtc, nothing, { error: nothing }]);
  /** Narrows the handlers built from the dashboard source. */
  function isHandler(value: unknown): value is { setMicrophone(on: boolean, asked: boolean): void; state(): boolean[] } {
    return !!value && typeof value === 'object' && 'setMicrophone' in value && typeof value.setMicrophone === 'function' && 'state' in value && typeof value.state === 'function';
  }
  if (!isHandler(handler)) throw new Error('invalid microphone handler');
  handler.setMicrophone(true, true);
  handler.setMicrophone(true, true);
  reject();
  await new Promise((resolve) => { setImmediate(resolve); });
  check('a duplicate enable preserves a pending refusal', calls === 1 && isDeepStrictEqual(handler.state(), [false, true]), handler.state());
}

{
  const source = readSource(join(WEB, 'selkies-ws-core.ts'));
  const start = source.indexOf("if (context === 'input') {", source.indexOf("case 'audioDeviceSelected':"));
  if (start < 0) throw new Error('WebSockets input-device handler missing');
  let depth = 0, end = start;
  for (let i = source.indexOf('{', start); i < source.length; i++) {
    if (source[i] === '{') depth++;
    if (source[i] === '}' && --depth === 0) { end = i + 1; break; }
  }
  const timers = new Map<number, () => void>();
  let starts = 0;
  const schedule = (callback: () => void): number => { timers.set(1, callback); return 1; };
  const cancel = (id: number): void => { timers.delete(id); };
  const build: unknown = vm.runInThisContext(`(setTimeout, clearTimeout, startMicrophoneCapture) => {
    let isMicrophoneActive = true, micPending = null, micStream = null, micAudioContext = null;
    let micWorkletNode = null, micEncodeWorker = null, micSourceNode = null, microphoneSwitchTimer = null;
    let preferredInputDeviceId = null;
    const setAudioSessionType = () => {}, postSidebarButtonUpdate = () => {};
    ${declaration(source, 'stopMicrophoneCapture')}
    function select(context, deviceId) { ${source.slice(start, end)} }
    return { select, stopMicrophoneCapture };
  }`);
  if (typeof build !== 'function') throw new Error('WebSockets microphone handlers did not build');
  const handler: unknown = Reflect.apply(build, undefined, [schedule, cancel, (): void => { starts++; }]);
  /** Narrows the handlers built from the dashboard source. */
  function isHandler(value: unknown): value is { select(context: string, device: string): void; stopMicrophoneCapture(): void } {
    return !!value && typeof value === 'object' && 'select' in value && typeof value.select === 'function' && 'stopMicrophoneCapture' in value && typeof value.stopMicrophoneCapture === 'function';
  }
  if (!isHandler(handler)) throw new Error('invalid WebSockets microphone handler');
  handler.select('input', 'new');
  handler.stopMicrophoneCapture();
  for (const timer of timers.values()) timer();
  check('WebSockets turning off during an input switch cancels its restart', starts === 0, starts);
}

console.log(`[webrtc-uplink] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
