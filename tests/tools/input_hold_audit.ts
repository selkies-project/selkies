/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The input a WebSockets reconnect in place holds for the next socket, driven
 * as plain logic: `holdInput` and `flushHeldInput` of the WebSockets core over
 * a clock and a socket of the audit's own.
 *
 * Input is held for two seconds from the drop. Pinned past them: the release
 * of a key, a button, a finger, or a gamepad's control whose press is among what was held
 * is held too, since the press goes out and would stay down without it (the
 * server lets a silent pad go only once it had a heartbeat of it); nothing else
 * is. It goes out behind the page's opening words and the server's MODE, in
 * whichever order the two come, so a socket turned away as it opened takes none.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';

import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { CORE, declaration, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, got: readonly string[], want: readonly string[]): void {
  const ok = JSON.stringify(got) === JSON.stringify(want);
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [input-hold] ${label}  ${JSON.stringify(ok ? got : { got, want })}`);
}

const core = readSource(CORE);
const load: unknown = vm.runInThisContext(`(function (performance, sent) {
  const INPUT_HOLD_MS = 2000;
  const websocket = { send: (message) => { sent.push(message); } };
  let heldInput = [], inputHeldSince = performance.now(), greeted = false, modeSinceOpen = false;
  ${declaration(core, 'endsHeldPress')}
  ${declaration(core, 'holdInput')}
  ${declaration(core, 'flushHeldInput')}
  const greet = () => { greeted = true; flushHeldInput(); };
  const mode = () => { modeSinceOpen = true; flushHeldInput(); };
  const refused = () => { greeted = modeSinceOpen = false; inputHeldSince = performance.now(); };
  return { hold: holdInput, greet, mode, refused };
})`);
if (typeof load !== 'function') throw new Error('the core holds no input');
const holding = load;

/**
 * What goes out on a socket that opens at `back` ms, of the messages given
 * with the time of each, the last socket having dropped at zero.
 */
function goesOut(back: number, ...typed: readonly (readonly [number, string])[]): string[] {
  const sent: string[] = [];
  const clock = { at: 1000, now(): number { return this.at; } };
  const input: unknown = Reflect.apply(holding, undefined, [clock, sent]);
  const { hold, greet, mode } = fields(input);
  if (typeof hold !== 'function' || typeof greet !== 'function' || typeof mode !== 'function') throw new Error('the core holds no input');
  for (const [at, message] of typed) { clock.at = 1000 + at; Reflect.apply(hold, undefined, [message]); }
  clock.at = 1000 + back;
  Reflect.apply(greet, undefined, []);
  Reflect.apply(mode, undefined, []);
  return sent;
}

/** What has gone out after each step of the page's opening words, the server's MODE and its refusal, with a key pressed before them and one after a refusal. */
function turnedAway(...steps: readonly ('greet' | 'mode' | 'refused')[]): string[] {
  const sent: string[] = [];
  const input: unknown = Reflect.apply(holding, undefined, [{ now: (): number => 1000 }, sent]);
  const { hold, ...rest } = fields(input);
  if (typeof hold !== 'function') throw new Error('the core holds no input');
  const step = (name: string): void => { const f = rest[name]; if (typeof f !== 'function') throw new Error(name); Reflect.apply(f, undefined, []); };
  Reflect.apply(hold, undefined, ['kd,97']);
  return steps.map((name) => { step(name); if (name === 'refused') Reflect.apply(hold, undefined, ['kd,98']); return sent.join(' '); });
}

check('typed in the gap, everything goes out in order',
  goesOut(500, [100, 'kd,97'], [150, 'ku,97'], [200, 'kd,98'], [250, 'ku,98']), ['kd,97', 'ku,97', 'kd,98', 'ku,98']);
check('a key and a button pressed within two seconds are let go after them',
  goesOut(2500, [1900, 'kd,97'], [1900, 'm,10,10,1,0'], [2100, 'ku,97'], [2200, 'm,40,10,1,0'], [2300, 'm,40,10,0,0']),
  ['kd,97', 'm,10,10,1,0', 'ku,97', 'm,40,10,0,0']);
check("a gamepad's button and stick too, each its own",
  goesOut(2500, [1900, 'js,b,0,7,0.8'], [1950, 'js,a,0,1,-0.9'], [1960, 'js,b,1,7,0'], [2100, 'js,b,0,6,0'], [2150, 'js,b,1,7,0'], [2200, 'js,b,0,7,0.4'], [2250, 'js,b,0,7,0'], [2300, 'js,a,0,1,0'], [2350, 'js,b,0,7,0']),
  ['js,b,0,7,0.8', 'js,a,0,1,-0.9', 'js,b,1,7,0', 'js,b,0,7,0', 'js,a,0,1,0']);
check('and the fingers a touchscreen takes as contacts, one after the other',
  goesOut(2500, [1900, 'tc,0,1,10,10,5'], [1950, 'tc,0,1,10,10,2,90,90,6'], [2100, 'tc,0,1,12,10,2,90,90,7'], [2200, 'tc,0,2,90,90,8'], [2300, 'tc,0,9'], [2400, 'tc,0,3,50,50,10']),
  ['tc,0,1,10,10,5', 'tc,0,1,10,10,2,90,90,6', 'tc,0,2,90,90,8', 'tc,0,9']);
check('and once each',
  goesOut(2900, [1900, 'kd,97'], [2100, 'ku,97'], [2300, 'kd,97'], [2500, 'ku,97']), ['kd,97', 'ku,97']);
check('a key pressed and let go after them is not held, nor motion with no button',
  goesOut(2500, [1900, 'm,10,10,0,0'], [2100, 'kd,98'], [2200, 'ku,98'], [2300, 'm,50,50,0,0'], [2400, 'm,50,50,1,0']), ['m,10,10,0,0']);
check('a press too old to go out leaves only its release, which lets go of nothing',
  goesOut(4500, [1900, 'kd,97'], [2100, 'ku,97']), ['ku,97']);

check('a socket turned away before its MODE takes nothing, and the next takes all',
  turnedAway('greet', 'refused', 'greet', 'mode'), ['', '', '', 'kd,97 kd,98']);
check('and a MODE that comes before the page\'s opening words waits for them',
  turnedAway('mode', 'greet'), ['', 'kd,97']);

console.log(`[input-hold] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
