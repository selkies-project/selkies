/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The frame rate a decoder that cannot keep up asks the server for. A decoder
 * behind for ENGAGE_S seconds in a row asks for CAP_SHARE of the frames it
 * turned out, and less again while it stays behind; one keeping up asks for
 * SEARCH_STEP times that after LIFT_S seconds, takes a rise back when it falls
 * behind within REGRET_S of it, and then waits twice as long before the next,
 * which goes by LIFT_STEP.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import vm from 'node:vm';
import {
  CAP_CEILING, CAP_FLOOR, CAP_SHARE, DecodePace, ENGAGE_S, LIFT_S, LIFT_STEP, REGRET_S, SEARCH_STEP,
} from '../../web/selkies-web-core/lib/decode-pace.ts';
import { isRecord } from '../../web/selkies-web-core/lib/narrow.ts';
import {
  DECODE_PACE_TTL_MS, decodePaceStreamKey, forgetDecodePace, recalledDecodePace,
  rememberDecodePace, updateDecodePacePath, type DecodePaceStream,
} from '../../web/selkies-web-core/lib/util.ts';
import { CORE, readSource, workerSource } from './core_source.ts';
import type { StandIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [decode-pace] ${label}  ${String(detail)}`);
}

/**
 * Runs `seconds` seconds of `fps` frames a second through `pace`, each decided at
 * `backlog` frames, `drops` of them let go; the paces its seconds returned.
 */
function run(pace: DecodePace, seconds: number, { fps = 60, backlog = 0, drops = 0 } = {}): Array<number | null> {
  const changes: Array<number | null> = [];
  for (let s = 0; s < seconds; s++) {
    for (let f = 0; f < fps; f++) {
      pace.decided(backlog, f < drops);
      pace.decoded();
    }
    const change = pace.second();
    if (change !== undefined) changes.push(change);
  }
  return changes;
}

{
  const pace = new DecodePace();
  const changes = run(pace, 120, { backlog: 1 });
  check('a decoder keeping up asks for nothing', changes.length === 0 && pace.cap === null, JSON.stringify(changes));
}

{
  const pace = new DecodePace();
  const early = run(pace, ENGAGE_S - 1, { fps: 45, backlog: 6 });
  const engaged = run(pace, 1, { fps: 45, backlog: 6 });
  const want = Math.floor(CAP_SHARE * 45);
  check(`one behind for ${ENGAGE_S} s asks for ${CAP_SHARE} of the frames it turned out`,
    early.length === 0 && engaged.length === 1 && engaged[0] === want, `${JSON.stringify(early)} ${String(engaged)} want ${want}`);
}

{
  const pace = new DecodePace();
  const changes = run(pace, ENGAGE_S, { fps: 50, backlog: 0, drops: 1 });
  check('frames the gate let go count as behind', changes.length === 1 && changes[0] === Math.floor(CAP_SHARE * 50),
    JSON.stringify(changes));
}

{
  const pace = new DecodePace();
  run(pace, 1, { backlog: 8 });
  run(pace, 1, { backlog: 0 });
  const changes = run(pace, 1, { backlog: 8 }).concat(run(pace, 1, { backlog: 0 }));
  check("a backlog that clears between seconds, such as a key frame's, asks for nothing",
    changes.length === 0 && pace.cap === null, JSON.stringify(changes));
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 45, backlog: 6 });
  const first = pace.cap!;
  const again = run(pace, ENGAGE_S, { fps: 30, backlog: 6 });
  check('one still behind at its pace asks for less again', again.length === 1 && again[0] === Math.floor(CAP_SHARE * 30)
    && again[0] < first, `${first} -> ${JSON.stringify(again)}`);
  const same = run(pace, ENGAGE_S, { fps: 40, backlog: 6 });
  check('and never for more while behind', same.length === 0 && pace.cap === again[0], JSON.stringify(same));
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 5, backlog: 9 });
  check(`the pace never falls under ${CAP_FLOOR} fps`, pace.cap === CAP_FLOOR, pace.cap);
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 45, backlog: 6 });
  const capped = pace.cap!;
  const waiting = run(pace, LIFT_S - 1, { fps: capped, backlog: 0 });
  const rise = run(pace, 1, { fps: capped, backlog: 0 });
  check(`${LIFT_S} s keeping up raises the pace ${SEARCH_STEP} times`,
    waiting.length === 0 && rise[0] === SEARCH_STEP * capped, `${capped} -> ${JSON.stringify(rise)}`);
  const regret = run(pace, ENGAGE_S, { fps: 45, backlog: 6 });
  check(`falling behind within ${REGRET_S} s of a rise takes it back`, regret.length === 1 && regret[0] === capped,
    JSON.stringify(regret));
  const patient = run(pace, 2 * LIFT_S - 1, { fps: capped, backlog: 0 });
  const next = run(pace, 1, { fps: capped, backlog: 0 });
  const raised = Math.ceil(capped * LIFT_STEP);
  check(`and the next rise waits twice as long and goes by ${LIFT_STEP}`,
    patient.length === 0 && next.length === 1 && next[0] === raised,
    `${JSON.stringify(patient)} ${JSON.stringify(next)} want ${raised}`);
  run(pace, REGRET_S + 1, { fps: raised, backlog: 0 });
  const late = run(pace, ENGAGE_S, { fps: 40, backlog: 6 });
  check(`falling behind later than ${REGRET_S} s after a rise asks for a pace of its own`,
    late.length === 1 && late[0] === Math.floor(CAP_SHARE * 40), JSON.stringify(late));
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 12, backlog: 9 });
  const low = pace.cap;
  const paces: Array<number | null> = [];
  for (let s = 0; s < 60; s++) paces.push(...run(pace, 1, { fps: Math.min(60, pace.cap!), backlog: 0 }));
  check('a pace from a machine that was busy for a moment lets a stream of 60 fps through again within a minute',
    low === CAP_FLOOR + 1 && pace.cap! >= 60, `${low} -> ${JSON.stringify(paces)}`);
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 12, backlog: 9 });
  run(pace, 2 * LIFT_S, { fps: 20, backlog: 0 });
  const before = pace.cap!;
  const settled = run(pace, ENGAGE_S, { fps: 40, backlog: 6 });
  check('a rise that went too far leaves the pace at what the decoder turned out there',
    before === 44 && settled.length === 1 && settled[0] === Math.floor(CAP_SHARE * 40), `${before} -> ${JSON.stringify(settled)}`);
  run(pace, 2 * LIFT_S, { fps: 37, backlog: 0 });
  check(`and the rises after it go by ${LIFT_STEP}`, pace.cap === Math.ceil(settled[0]! * LIFT_STEP), pace.cap);
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 25, backlog: 6 });
  const before = pace.cap!;
  run(pace, LIFT_S, { fps: before, backlog: 0 });
  run(pace, 2 * REGRET_S, { fps: 0 });
  const regret = run(pace, ENGAGE_S, { fps: 25, backlog: 6 });
  run(pace, 2 * LIFT_S, { fps: before, backlog: 0 });
  check('a rise is taken back as well where a still screen came between',
    regret.length === 1 && regret[0] === before && pace.cap === Math.ceil(before * LIFT_STEP),
    `${before} -> ${JSON.stringify(regret)}, then ${String(pace.cap)}`);
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 200, backlog: 6 });
  let cleared = false;
  for (let i = 0; i < 20 && !cleared; i++) {
    cleared = run(pace, 4 * LIFT_S, { fps: 60, backlog: 0 }).includes(null);
  }
  check(`a pace rising to ${CAP_CEILING} fps asks for nothing`, cleared && pace.cap === null, pace.cap);
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 45, backlog: 6 });
  const capped = pace.cap;
  const still = run(pace, 3 * LIFT_S, { fps: 0 });
  check('seconds without frames, a still screen, count neither way', still.length === 0 && pace.cap === capped,
    JSON.stringify(still));
  run(pace, ENGAGE_S - 1, { fps: 30, backlog: 6 });
  run(pace, 1, { fps: 0 });
  const resumed = run(pace, 1, { fps: 30, backlog: 6 });
  check('nor break a run of seconds behind', resumed.length === 1 && resumed[0] === Math.floor(CAP_SHARE * 30),
    JSON.stringify(resumed));
}

{
  const pace = new DecodePace();
  run(pace, ENGAGE_S, { fps: 45, backlog: 6 });
  pace.reset();
  const changes = run(pace, ENGAGE_S - 1, { fps: 45, backlog: 6 });
  check('a reset asks for nothing and starts the count again', pace.cap === null && changes.length === 0,
    JSON.stringify(changes));
}

{
  const pace = new DecodePace();
  pace.seed(40);
  const opening = run(pace, LIFT_S - 1, { fps: 40, backlog: 0 });
  const rise = run(pace, 1, { fps: 40, backlog: 0 });
  check('a seeded pace holds through the opening without drops, then lifts after LIFT_S',
    opening.length === 0 && rise.length === 1 && rise[0] === SEARCH_STEP * 40,
    `opening=${JSON.stringify(opening)} rise=${JSON.stringify(rise)}`);
  const regret = run(pace, ENGAGE_S, { fps: 43, backlog: 6 });
  check('falling behind within REGRET_S of a seeded lift regrets back to the seeded pace',
    regret.length === 1 && regret[0] === 40, JSON.stringify(regret));
  const waiting = run(pace, 2 * LIFT_S - 1, { fps: 40, backlog: 0 });
  const retry = run(pace, 1, { fps: 40, backlog: 0 });
  const raised = Math.ceil(40 * LIFT_STEP);
  check('and the next lift after regret waits twice as long',
    waiting.length === 0 && retry.length === 1 && retry[0] === raised,
    `${JSON.stringify(waiting)} ${JSON.stringify(retry)}`);
}

{
  const pace = new DecodePace();
  pace.seed(40);
  let cleared = false;
  for (let i = 0; i < 30 && !cleared; i++) {
    cleared = run(pace, LIFT_S, { fps: 60, backlog: 0 }).includes(null);
  }
  check('a seeded pace on a device that keeps up climbs all the way back to unpaced',
    cleared && pace.cap === null, pace.cap);
}

{
  const pace = new DecodePace();
  pace.seed(4);
  check(`seeding clamps below ${CAP_FLOOR} fps to ${CAP_FLOOR}`, pace.cap === CAP_FLOOR, pace.cap);
  pace.seed(CAP_CEILING);
  check(`seeding at or above ${CAP_CEILING} fps leaves the pace unpaced`, pace.cap === null, pace.cap);
  pace.seed(0);
  check('seeding zero leaves the pace unpaced', pace.cap === null, pace.cap);
  pace.seed(Number.NaN);
  check('seeding NaN leaves the pace unpaced', pace.cap === null, pace.cap);
}

{
  const data = new Map<string, string>();
  const baseNow = 1_700_000_000_000;
  const uaV1 = 'Mozilla/5.0 Firefox/136.0';
  const uaV2 = 'Mozilla/5.0 Firefox/137.0';
  let clock = baseNow;
  const fakeLocation = { origin: 'https://host-a.example', pathname: '/' };
  const fakeNav: { userAgent: string } = { userAgent: uaV1 };
  const fakeWindow = {
    location: fakeLocation,
    localStorage: {
      getItem: (k: string): string | null => data.get(k) ?? null,
      setItem: (k: string, v: string): void => { data.set(k, v); },
      removeItem: (k: string): void => { data.delete(k); },
    },
  } satisfies StandIn<Window>;
  const realWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const realNavigator = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  const realNow = Date.now;
  Object.defineProperty(globalThis, 'window', { value: fakeWindow, configurable: true, writable: true });
  Object.defineProperty(globalThis, 'navigator', {
    value: fakeNav satisfies StandIn<Navigator>, configurable: true, writable: true,
  });
  Date.now = (): number => clock;

  try {
    const uhdH264: DecodePaceStream = { encoder: 'h264enc', width: 3840, height: 2160, fullcolor: false, tenBit: false };
    const uhdH264Norm: DecodePaceStream = { encoder: 'h264', width: 3840, height: 2160, fullcolor: false, tenBit: false };
    const fhdH264: DecodePaceStream = { encoder: 'h264enc', width: 1920, height: 1080, fullcolor: false, tenBit: false };
    const uhdAv1: DecodePaceStream = { encoder: 'av1enc', width: 3840, height: 2160, fullcolor: false, tenBit: false };
    const uhd444: DecodePaceStream = { encoder: 'h264enc', width: 3840, height: 2160, fullcolor: true, tenBit: false };
    const uhd10b: DecodePaceStream = { encoder: 'h264enc', width: 3840, height: 2160, fullcolor: false, tenBit: true };
    const jpegStream: DecodePaceStream = { encoder: 'jpeg', width: 3840, height: 2160, fullcolor: false, tenBit: false };

    check('non-video JPEG, unknown encoders, and zero-size streams have no pace key',
      decodePaceStreamKey(jpegStream) === null
      && decodePaceStreamKey({ ...uhdH264, encoder: '' }) === null
      && decodePaceStreamKey({ ...uhdH264, encoder: 'unknown' }) === null
      && decodePaceStreamKey({ ...uhdH264, width: 0 }) === null,
      decodePaceStreamKey(jpegStream));
    check('every video encoder and normalized codec name maps to its own pace key',
      decodePaceStreamKey({ ...uhdAv1, encoder: 'av1' }) === 'av1_3840x2160_420_8b'
      && decodePaceStreamKey({ ...uhdH264, encoder: 'vp9' }) === 'vp9_3840x2160_420_8b'
      && decodePaceStreamKey({ ...uhdH264, encoder: 'vp8' }) === 'vp8_3840x2160_420_8b'
      && decodePaceStreamKey({ ...uhdH264, encoder: 'h265' }) === 'h265_3840x2160_420_8b',
      decodePaceStreamKey({ ...uhdH264, encoder: 'vp9' }));

    rememberDecodePace(uhdH264, 38, 'software');
    const hit = recalledDecodePace(uhdH264Norm, 'unknown');
    check('remembered pace recalls for the same origin, normalized codec, resolution, 4:4:4, and 10-bit',
      hit !== null && hit.fps === 38 && hit.path === 'software', JSON.stringify(hit));

    check('another resolution does not inherit the pace',
      recalledDecodePace(fhdH264, 'unknown') === null,
      JSON.stringify(recalledDecodePace(fhdH264, 'unknown')));
    check('another codec does not inherit the pace',
      recalledDecodePace(uhdAv1, 'unknown') === null,
      JSON.stringify(recalledDecodePace(uhdAv1, 'unknown')));
    check('4:4:4 does not inherit a 4:2:0 pace',
      recalledDecodePace(uhd444, 'unknown') === null,
      JSON.stringify(recalledDecodePace(uhd444, 'unknown')));
    check('10-bit does not inherit an 8-bit pace',
      recalledDecodePace(uhd10b, 'unknown') === null,
      JSON.stringify(recalledDecodePace(uhd10b, 'unknown')));
    fakeLocation.origin = 'https://host-b.example';
    check('another origin does not inherit the pace',
      recalledDecodePace(uhdH264, 'unknown') === null,
      JSON.stringify(recalledDecodePace(uhdH264, 'unknown')));
    fakeLocation.origin = 'https://host-a.example';

    clock = baseNow + DECODE_PACE_TTL_MS - 1;
    const justBeforeExpiry = recalledDecodePace(uhdH264, 'software');
    check('a remembered pace holds until its expiry time',
      justBeforeExpiry !== null && justBeforeExpiry.fps === 38, JSON.stringify(justBeforeExpiry));
    clock = baseNow + DECODE_PACE_TTL_MS;
    const atExpiry = recalledDecodePace(uhdH264, 'software');
    check('an expired pace returns null and is pruned from storage',
      atExpiry === null && data.size === 0, `${JSON.stringify(atExpiry)} keys=${data.size}`);

    clock = baseNow;
    rememberDecodePace(uhdH264, 38, 'software');
    rememberDecodePace(uhdAv1, 24, 'software');
    const hwSwitch = recalledDecodePace(uhdH264, 'hardware');
    const av1Still = recalledDecodePace(uhdAv1, 'software');
    check('a hardware/software path change forgets only that stream while keeping others',
      hwSwitch === null && av1Still !== null && av1Still.fps === 24,
      `hwSwitch=${JSON.stringify(hwSwitch)} av1=${JSON.stringify(av1Still)}`);

    rememberDecodePace(uhdH264, 38, 'software');
    fakeNav.userAgent = uaV2;
    const upgraded = recalledDecodePace(uhdH264, 'unknown');
    check('a browser version change forgets remembered paces',
      upgraded === null && data.size === 0, `${JSON.stringify(upgraded)} keys=${data.size}`);
    fakeNav.userAgent = uaV1;

    rememberDecodePace(uhdH264, 36, 'unknown');
    clock = baseNow + 60_000;
    updateDecodePacePath(uhdH264, 'software');
    const filled = recalledDecodePace(uhdH264, 'software');
    clock = baseNow + DECODE_PACE_TTL_MS;
    const stillExpiresOnOriginal = recalledDecodePace(uhdH264, 'software');
    check('resolving an unknown path fills it without extending the original expiry',
      filled !== null && filled.path === 'software' && stillExpiresOnOriginal === null,
      `filled=${JSON.stringify(filled)} atOriginalExpiry=${JSON.stringify(stillExpiresOnOriginal)}`);

    clock = baseNow;
    rememberDecodePace(uhdH264, 38, 'software');
    rememberDecodePace(uhdAv1, 24, 'software');
    forgetDecodePace(uhdH264);
    check('forgetting one stream leaves other codecs intact',
      recalledDecodePace(uhdH264, 'software') === null
      && recalledDecodePace(uhdAv1, 'software')?.fps === 24,
      JSON.stringify(recalledDecodePace(uhdAv1, 'software')));
    forgetDecodePace(uhdAv1);
    check('forgetting the last stream removes the storage key', data.size === 0, `keys=${data.size}`);

    for (let i = 0; i < 25; i++) {
      clock = baseNow + i * 1000;
      rememberDecodePace(
        { encoder: 'h264enc', width: 1280 + i * 16, height: 720, fullcolor: false, tenBit: false },
        35,
        'software',
      );
    }
    const raw: unknown = JSON.parse(data.get('https___host-a.example__decode_pace') || '{}');
    const count = isRecord(raw) ? Object.keys(raw).length : -1;
    clock = baseNow + 25_000;
    const newest = recalledDecodePace(
      { encoder: 'h264enc', width: 1280 + 24 * 16, height: 720, fullcolor: false, tenBit: false },
      'software',
    );
    const oldest = recalledDecodePace(
      { encoder: 'h264enc', width: 1280, height: 720, fullcolor: false, tenBit: false },
      'software',
    );
    check('stored streams are bounded by recency across resizes',
      count > 0 && count <= 16 && newest?.fps === 35 && oldest === null,
      `count=${count} newest=${JSON.stringify(newest)} oldest=${JSON.stringify(oldest)}`);
  } finally {
    Date.now = realNow;
    if (realWindow) Object.defineProperty(globalThis, 'window', realWindow);
    else Reflect.deleteProperty(globalThis, 'window');
    if (realNavigator) Object.defineProperty(globalThis, 'navigator', realNavigator);
    else Reflect.deleteProperty(globalThis, 'navigator');
  }
}

{
  interface PostedMessage {
    type?: string;
    fps?: number | null;
    w?: number;
    h?: number;
  }
  interface DecodedFrame {
    format: string;
    timestamp: number;
    displayWidth: number;
    displayHeight: number;
    close: () => void;
  }
  interface WirePort {
    onmessage: ((event: { data: ArrayBuffer }) => void) | null;
    postMessage: (msg: unknown) => void;
  }
  const paces: Array<number | null> = [];
  const dims: string[] = [];
  const ticks: Array<() => void> = [];
  const scope: Record<string, unknown> = {
    ArrayBuffer,
    Uint8Array,
    VideoDecoder: class {
      static isConfigSupported(): Promise<{ supported: boolean }> {
        return Promise.resolve({ supported: false });
      }
      state = 'unconfigured';
      decodeQueueSize = 0;
      private _output: (frame: DecodedFrame) => void;
      private _w = 0;
      private _h = 0;
      constructor(init: { output: (frame: DecodedFrame) => void }) {
        this._output = init.output;
      }
      configure(cfg: { codedWidth: number; codedHeight: number }): void {
        this.state = 'configured';
        this._w = cfg.codedWidth;
        this._h = cfg.codedHeight;
      }
      decode(chunk: { timestamp: number }): void {
        this._output({
          format: 'I420',
          timestamp: chunk.timestamp,
          displayWidth: this._w,
          displayHeight: this._h,
          close: (): void => {},
        });
      }
      reset(): void { this.state = 'unconfigured'; }
      close(): void { this.state = 'closed'; }
    },
    EncodedVideoChunk: class {
      type: string;
      timestamp: number;
      data: BufferSource;
      constructor(init: { type: string; timestamp: number; data: BufferSource }) {
        this.type = init.type;
        this.timestamp = init.timestamp;
        this.data = init.data;
      }
    },
    OffscreenCanvas: class {
      width = 0;
      height = 0;
      getContext(): { drawImage: () => void } { return { drawImage: (): void => {} }; }
    },
    performance,
    setInterval: (fn: () => void): number => { ticks.push(fn); return ticks.length; },
    clearInterval: (): void => {},
    setTimeout,
    clearTimeout,
    console,
    navigator: { userAgent: '', platform: '' },
  };
  const selfObj: {
    postMessage: (msg: PostedMessage) => void;
    onmessage: ((event: { data: Record<string, unknown> }) => void) | null;
  } = {
    postMessage: (msg: PostedMessage): void => {
      if (msg && msg.type === 'decodePace' && (typeof msg.fps === 'number' || msg.fps === null)) {
        paces.push(msg.fps);
      } else if (msg && msg.type === 'wireDims' && typeof msg.w === 'number' && typeof msg.h === 'number') {
        dims.push(`${msg.w}x${msg.h}`);
      }
    },
    onmessage: null,
  };
  Object.assign(selfObj, scope);
  scope.self = selfObj;
  vm.createContext(scope);
  new vm.Script(workerSource(readSource(CORE), 'VIDEO_WORKER_SRC'), { filename: 'video-worker.js' }).runInContext(scope);

  const wireFrame = (key: boolean, frameId: number, w: number, h: number): ArrayBuffer => {
    const payload = key
      ? [0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x65]
      : [0, 0, 0, 1, 0x41];
    const buf = new ArrayBuffer(12 + payload.length);
    const view = new Uint8Array(buf);
    view[0] = 0x04;
    view[1] = key ? 0x11 : 0x10;
    view[2] = (frameId >> 8) & 0xff;
    view[3] = frameId & 0xff;
    view[6] = (w >> 8) & 0xff;
    view[7] = w & 0xff;
    view[8] = (h >> 8) & 0xff;
    view[9] = h & 0xff;
    const ref = key ? frameId : frameId - 1;
    view[10] = (ref >> 8) & 0xff;
    view[11] = ref & 0xff;
    view.set(payload, 12);
    return buf;
  };

  const port: WirePort = { onmessage: null, postMessage: (): void => {} };
  selfObj.onmessage?.({
    data: { type: 'wireIn', port, codecHint: 'avc1.42e01f', software: false, chromium: false, avcc: false, fullRange: false, gen: 1 },
  });
  selfObj.onmessage?.({ data: { type: 'decodePaceSeed', fps: 21 } });
  // Warm takeover frame at the previous session's size, followed by the requested size.
  let frameId = 1;
  port.onmessage?.({ data: wireFrame(true, frameId++, 960, 540) });
  port.onmessage?.({ data: wireFrame(true, frameId++, 1280, 720) });
  for (let s = 0; s < LIFT_S; s++) {
    for (let f = 0; f < 21; f++) {
      port.onmessage?.({ data: wireFrame(false, frameId++, 1280, 720) });
    }
    for (const tick of ticks) tick();
  }
  const expectedLift = 21 * SEARCH_STEP;
  check('video worker keeps a seeded pace across a takeover size change and lifts after LIFT_S',
    dims.join(',') === '960x540,1280x720' && paces.length === 1 && paces[0] === expectedLift,
    `dims=${JSON.stringify(dims)} paces=${JSON.stringify(paces)} want=[${expectedLift}]`);

  paces.length = 0;
  selfObj.onmessage?.({ data: { type: 'decodePaceReset' } });
  for (let s = 0; s < LIFT_S; s++) {
    for (let f = 0; f < 21; f++) {
      port.onmessage?.({ data: wireFrame(false, frameId++, 1280, 720) });
    }
    for (const tick of ticks) tick();
  }
  check('video worker drops its pace when the page explicitly resets it',
    paces.length === 0, `paces=${JSON.stringify(paces)}`);
}

process.exitCode = failed ? 1 : 0;
