/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The audio buffer sizes (lib/audio-buffer.ts): which ones the slider offers,
 * which one it shows, and the packet duration and reserve each stands for. The
 * core and the dashboard both read them there.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { audioBuffer, audioPacketFor, audioReserveFor } from '../../web/selkies-web-core/lib/audio-buffer.ts';
import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, got: unknown, want: unknown): void {
    const ok = JSON.stringify(got) === JSON.stringify(want);
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [audio-buffer] ${label}  ${JSON.stringify(got)}${ok ? '' : ` for ${JSON.stringify(want)}`}`);
}

const BUFFERS = ['2.5', '5', '10', '20', '40', '80', '160'];
const PACKETS = ['2.5', '5', '10', '20', '40', '60'];

/** A `server_settings` payload: each list's first value is the server's, as an operator writes it. */
function server(buffers: string[] = ['10', ...BUFFERS], packets: string[] = ['10', ...PACKETS]): Record<string, ServerSettingEntry> {
    const entry = (list: string[]): ServerSettingEntry => ({ value: list[0], allowed: [...new Set(list)] });
    return { audio_target_buffer_ms: entry(buffers), audio_frame_duration_ms: entry(packets) };
}

const ALL = [2.5, 5, 10, 20, 40, 80, 160];

check('by default every size is offered, at 10 ms', audioBuffer(server(), null, 10), { stops: ALL, ms: 10 });
check("the slider starts at the operator's size", audioBuffer(server(['40', '10', '20']), null, 10), { stops: [10, 20, 40], ms: 40 });
check('a single size leaves nothing to choose', audioBuffer(server(['40']), null, 10), { stops: [40], ms: 40 });
check("the page's pick outranks the operator's size", audioBuffer(server(['40', ...BUFFERS]), 80, 10).ms, 80);
check('a pick the operator no longer allows does not', audioBuffer(server(['40', '20']), 160, 10).ms, 40);
check("a packet another page picked shows on a page without a reserve", [null, 5, 10].map((pick) => audioBuffer(server(), pick, 2.5).ms), [2.5, 2.5, 2.5]);
check('and leaves a reserve as it is', [audioBuffer(server(), 40, 2.5).ms, audioBuffer(server(['40', ...BUFFERS]), null, 2.5).ms], [40, 40]);
check('one packet duration leaves the reserves to choose', audioBuffer(server(['5', ...BUFFERS], ['5']), null, 5), { stops: [5, 20, 40, 80, 160], ms: 5 });
check('longer packets are not taken for a reserve', audioBuffer(server(undefined, ['20']), null, 20), { stops: [10, 20, 40, 80, 160], ms: 10 });
check('before the settings arrive there is nothing to choose', audioBuffer(null, null, null), { stops: [10], ms: 10 });

check('up to 10 ms a size is a packet, over it packets stay at 10 ms', ALL.map((ms) => audioPacketFor(server(), ms)), ['2.5', '5', '10', '10', '10', '10', '10']);
check('a size runs with the longest packet allowed under it', ALL.map((ms) => audioPacketFor(server(undefined, ['5', '2.5']), ms)), ['2.5', '5', '5', '5', '5', '5', '5']);
check('or the shortest where all are longer', ALL.map((ms) => audioPacketFor(server(undefined, ['40', '20']), ms)), ALL.map(() => '20'));
check('a server that names no packets is asked for none', audioPacketFor({}, 10), null);
check('only a size over 10 ms holds a reserve', ALL.map(audioReserveFor), [0, 0, 0, 20, 40, 80, 160]);

console.log(`\n[audio-buffer] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
