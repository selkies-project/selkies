/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/**
 * What the page makes of the upload route's answers (`lib/upload-answer.ts`):
 * a refusal shows the server's reason and no JSON, and an upload on its way to
 * a virtual machine's guest is no success before the guest has it, however
 * long that takes and whatever a proxy or the network does meanwhile.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { refusalOf, seeThrough, type UploadAnswer } from '../../web/selkies-web-core/lib/upload-answer.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [upload-answer] ${label}  ${String(detail)}`);
}

const json = (status: number, body: Record<string, unknown>): UploadAnswer => ({ status, body: JSON.stringify(body) });
const there = json(200, { status: 'success', bytes: 4 });
const goesOn = json(202, { status: 'delivering', delivery: 'd1', bytes: 4, waits: false });
const queued = json(202, { status: 'delivering', delivery: 'd1', bytes: 4, waits: true });
const locked = "the virtual machine's session is locked";
const nobody: UploadAnswer = { status: 0, body: '' };
const proxy: UploadAnswer = { status: 504, body: '<html>Gateway Time-out</html>' };

/** Sees an upload through whose questions are answered with `answers`, and says how that went. */
async function through(first: UploadAnswer, ...answers: UploadAnswer[]): Promise<{ end: string; asked: string[]; told: string }> {
  const asked: string[] = [];
  const told: string[] = [];
  const ask = (delivery: string): Promise<UploadAnswer> => {
    asked.push(delivery);
    return Promise.resolve(answers.shift() ?? nobody);
  };
  try {
    await seeThrough(first, ask, (waits) => { told.push(waits ? 'waits' : 'goes'); }, 0);
    return { end: 'there', asked, told: told.join() };
  } catch (error) {
    return { end: error instanceof Error ? error.message : String(error), asked, told: told.join() };
  }
}

check('a refusal is the server\'s reason alone', refusalOf(json(502, { message: locked, status: 'error' })) === locked);
check('one that gives none is its status', refusalOf({ status: 413, body: '<html>Too Large</html>' }) === 'the server answered 413');
check('and so is an answer that is no object', refusalOf({ status: 500, body: 'null' }) === 'the server answered 500');
check('a reason is shown up to a length', refusalOf(json(500, { message: 'x'.repeat(9000) })).length === 300);

{
  const { end, asked, told } = await through(there);
  check('a file in place has ended', end === 'there' && asked.length === 0 && told === '');
}
{
  const { end, asked, told } = await through(queued, queued, goesOn, there);
  check('one on its way is asked for until it is there', end === 'there' && asked.join() === 'd1,d1,d1' && told === 'waits,waits,goes', `${end}, ${asked.join()}, ${told}`);
}
{
  const { end } = await through(goesOn, goesOn, json(502, { message: locked, status: 'error' }));
  check('or refused, for the reason given', end === locked, end);
}
{
  const { end } = await through(goesOn, nobody, proxy, nobody, goesOn, proxy, proxy, proxy, proxy, there);
  check('a network that drops and a proxy that gives up do not end it', end === 'there', end);
}
{
  const { end, asked } = await through(goesOn);
  check('a server that is gone does, and is no success', end !== 'there' && asked.length === 6, `${end}, ${asked.length}`);
}
{
  const { end } = await through(json(202, { status: 'delivering' }));
  check('an accepted delivery without an id is not reported as complete', end === 'the server accepted the delivery without an id', end);
}
{
  const { end, asked } = await through(goesOn, json(202, { status: 'delivering' }), there);
  check('an incomplete answer is retried on the known delivery', end === 'there' && asked.join() === 'd1,d1', `${end}, ${asked.join()}`);
}
{
  const incomplete = json(202, { status: 'delivering' });
  const { end, asked } = await through(goesOn, incomplete, incomplete, incomplete, incomplete, incomplete, incomplete);
  check('repeated incomplete answers do not report success', end !== 'there' && asked.length === 6, `${end}, ${asked.length}`);
}
{
  const { end, asked } = await through(proxy);
  check('nor is an upload a proxy did not pass on', end === 'the server answered 504' && asked.length === 0, end);
}

process.exit(failed ? 1 : 0);
