/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Drives lib/path-silence.ts with the packets a page would count: a steady
 * path that stops is silent after three seconds, and a path that never was
 * steady, or a page that slept, is not.
 * Run: node tests/tools/path_silence_audit.ts
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { createPathSilence, packetsHeard, PATH_LOOK_MS } from '../../web/selkies-web-core/lib/path-silence.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [path-silence] ${label}  ${JSON.stringify(detail)}`);
}

/** When a path that gives a packet every `every` ms until `until` first counts as silent, or null in a minute. */
function silentAt(every: number, until: number, asleep: [number, number] = [0, 0]): number | null {
    const path = createPathSilence();
    for (let now = 0; now < 60000; now += PATH_LOOK_MS) {
        if (now > asleep[0] && now < asleep[1]) continue;
        if (path.look(Math.floor(Math.min(now, until) / every), now)) return now;
    }
    return null;
}

const died = silentAt(1500, 21000);
check('a steady path that stops is silent within 3.5 s', died !== null && died >= 24000 && died <= 24500, died);
check('one that goes on never is', silentAt(1500, Infinity) === null);
check('one that gives something every 5 s never is', silentAt(5000, 21000) === null);
check('one that stops before it was steady for long is not', silentAt(1500, 6000) === null);
check('a page that slept through the packets hears no silence', silentAt(1500, Infinity, [20000, 40000]) === null);
const unknown = createPathSilence();
let said = false;
for (let now = 0; now < 30000; now += PATH_LOOK_MS) said ||= unknown.look(NaN, now);
check('a browser that counts nothing hears no silence', !said);

const report = (...entries: object[]): RTCStatsReport => new Map(entries.map((e, i) => [String(i), e]));
const streams = [{ type: 'inbound-rtp', packetsReceived: 5 }, { type: 'remote-outbound-rtp', reportsSent: 2 }];
check('the transport counts where it is known', packetsHeard(report({ type: 'transport', packetsReceived: 9 }, ...streams)) === 9);
check('every transport contributes to the count', packetsHeard(report({ type: 'transport', packetsReceived: 9 }, { type: 'transport', packetsReceived: 2 })) === 11);
const multi = createPathSilence();
let falseSilence = false;
for (let now = 0; now < 20000; now += PATH_LOOK_MS) {
    const stats = report({ type: 'transport', packetsReceived: Math.floor(now / 1500) }, { type: 'transport', packetsReceived: Math.floor(Math.min(now, 12000) / 1500) });
    falseSilence ||= multi.look(packetsHeard(stats), now);
}
check('an inactive transport does not hide an active one', !falseSilence);
check('the streams and their reports count elsewhere', packetsHeard(report({ type: 'transport' }, ...streams)) === 7);
check('nothing known is no count', Number.isNaN(packetsHeard(report({ type: 'transport' }))));
process.exit(failed ? 1 : 0);
