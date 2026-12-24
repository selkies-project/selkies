/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The device the WebSockets core plays on, where the AudioContext chooses it.
 *
 * `applyOutputDevice` runs as the core declares it over a stand-in context:
 * a picked device becomes the context's sink, picking the default one again
 * puts the sink back, and a context already on the default is left alone.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';

import { CORE, declaration, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [output-device] ${label}  ${JSON.stringify(detail)}`);
}

/** The sinks a context was given, the last one its sink now. */
const sinks: string[] = [];

class FakeAudioContext {
  state = 'running';
  sinkId = '';
  setSinkId(id: string): Promise<void> {
    sinks.push(id);
    this.sinkId = id;
    return Promise.resolve();
  }
}

const load: unknown = vm.runInThisContext(`(function (AudioContext, audioContext, console) {
  let preferredOutputDeviceId = null, outputRoute = null;
  const audioGainNode = {};
  const errorName = String;
  async ${declaration(readSource(CORE), 'applyOutputDevice')}
  return (id) => { preferredOutputDeviceId = id; return applyOutputDevice(); };
})`);
if (typeof load !== 'function') throw new Error('applyOutputDevice is not a script');
const quiet = { log: (): void => {}, warn: (): void => {}, error: (): void => {} };
const pick: unknown = Reflect.apply(load, undefined, [FakeAudioContext, new FakeAudioContext(), quiet]);
if (typeof pick !== 'function') throw new Error('applyOutputDevice did not load');

for (const [label, id, expected] of [
  ['no pick leaves the context on the default device', null, []],
  ['a picked device becomes the sink', 'headset', ['headset']],
  ['the default picked again puts the sink back', 'default', ['headset', '']],
  ['the default picked once more changes nothing', 'default', ['headset', '']],
] as const) {
  await Reflect.apply(pick, undefined, [id]);
  check(label, JSON.stringify(sinks) === JSON.stringify(expected), sinks);
}

console.log(`[output-device] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
