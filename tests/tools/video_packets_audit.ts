/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Whether a connection that healed still takes the video is read off the
 * packets of the video itself. The counts are Chrome's: after a cut of the
 * server's packets alone, one that never decodes again goes on counting error
 * correction by the thousand, while a slow link counts its key frame's packets.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { videoPacketsReceived } from '../../web/selkies-web-core/lib/util.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [video-packets] ${label}  ${JSON.stringify(detail)}`);
}

/** What the page reads off a connection whose stats hold `reports`. */
function read(...reports: Array<Record<string, unknown>>): number {
    return videoPacketsReceived(new Map(reports.map((report, i): [string, unknown] => [`${i}`, report])));
}

const video = { type: 'inbound-rtp', kind: 'video' };
const dead = [
    read({ ...video, packetsReceived: 58_833, fecPacketsReceived: 5_833, retransmittedPacketsReceived: 0 }),
    read({ ...video, packetsReceived: 61_701, fecPacketsReceived: 8_701, retransmittedPacketsReceived: 0 }),
];
check('error correction alone is no video arriving', dead[1] === dead[0], dead);
const resent = [
    read({ ...video, packetsReceived: 900, retransmittedPacketsReceived: 40 }),
    read({ ...video, packetsReceived: 960, retransmittedPacketsReceived: 100 }),
];
check('nor are retransmissions', resent[1] === resent[0], resent);
const slow = [
    read({ ...video, packetsReceived: 1_023, fecPacketsReceived: 60, retransmittedPacketsReceived: 16 }),
    read({ ...video, packetsReceived: 1_065, fecPacketsReceived: 60, retransmittedPacketsReceived: 22 }),
];
check('a key frame on a slow link is', slow[1] > slow[0], slow);
check('a browser that tells neither apart counts what it has', read({ ...video, packetsReceived: 12 }) === 12);
check('sound and what is sent are left out', read(
    { type: 'inbound-rtp', kind: 'audio', packetsReceived: 500 },
    { type: 'outbound-rtp', kind: 'video', packetsReceived: 500 },
    { ...video, packetsReceived: 7 },
) === 7);

process.exit(failed ? 1 : 0);
