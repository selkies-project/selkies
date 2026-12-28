/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Which streams the dashboard takes for 4:4:4 (`streamsFullColor`), and so
 * offers no exact still pixels beside: full color asked of a codec and an
 * encoder that carry it, by the server's own rule
 * (`Settings::encoder_fullcolor`).
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { streamsFullColor, type EncoderBackends } from '../../web/selkies-web-core/lib/conditional-settings.ts';

let failed = 0;

/** Holds an encoder's answer on a host to `want`, with full color on unless given. */
function check(label: string, want: boolean, encoder: string, backends?: EncoderBackends, useCpu = false, fullColor = true): void {
    const got = streamsFullColor(encoder, backends, useCpu, fullColor);
    if (got !== want) failed++;
    console.log(`${got === want ? 'PASS' : 'FAIL'}  [stream-chroma] ${label}  ${got}`);
}

/** A host whose engine `hardware` and software encoder carry 4:4:4 or not, for every codec. */
function host(hardware: string | null, engine: boolean | null, software: boolean): EncoderBackends {
    const entry = { hardware, software: 'software', fullcolor: { hardware: engine, software } };
    return Object.fromEntries(['h264', 'h265', 'vp8', 'vp9', 'av1'].map((codec) => [codec, entry]));
}

for (const encoder of ['h264enc', 'h265enc', 'vp9enc']) {
    check(`${encoder} streams the 4:4:4 its engine has`, true, encoder, host('vaapi', true, true));
    check(`${encoder} streams 4:2:0 with full color off`, false, encoder, host('vaapi', true, true), false, false);
    check(`${encoder} is read as asked without a backend table`, true, encoder);
}
for (const encoder of ['av1enc', 'vp8enc', 'jpeg']) {
    check(`${encoder} has no 4:4:4`, false, encoder, host('vaapi', true, true));
    check(`${encoder} has none without a backend table`, false, encoder);
}
for (const engine of ['vaapi', 'mediafoundation']) {
    check(`${engine} hands a 4:4:4 it lacks to the software encoder`, true, 'h264enc', host(engine, false, true));
    check(`${engine} streams 4:2:0 where neither has it`, false, 'h264enc', host(engine, false, false));
}
check('NVENC streams 4:2:0 where it lacks 4:4:4', false, 'h265enc', host('nvenc', false, true));
check('forced software answers for itself', true, 'h265enc', host('nvenc', false, true), true);
check('forced software without 4:4:4 streams 4:2:0', false, 'h265enc', host('nvenc', true, false), true);
check('a host without an engine runs in software', false, 'h265enc', host(null, null, false));

process.exit(failed ? 1 : 0);
