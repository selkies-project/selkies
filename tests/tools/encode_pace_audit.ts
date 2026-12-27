/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * When the webcam uplink gives up on a codec. A frame offered to a busy encoder
 * is dropped rather than queued, so an encoder that cannot keep up with the
 * camera never grows a queue -- it drops a growing share of frames while a core
 * runs flat out. That share, not a synthetic probe, is what decides; a frame
 * the encoder took and sat on counts against the same share, since a pipeline
 * deeper than encodeQueueSize shows up only as stale output. An encoder that
 * fails gives the codec up as well, and the encode worker says so once none is
 * left, for the page to send JPEG frames. A new picture size replaces the
 * encoder and closes the one before.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { join } from 'node:path';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { type StandIn, standIn } from './stand_in.ts';
import { WEB, post, readSource, startWorker, workerSource } from './core_source.ts';
import {
    createEncodePace,
    createLagGauge,
    PACE_BEHIND_RATIO,
    PACE_LAG_INTERVALS,
    PACE_MIN_SAMPLES,
} from '../../web/selkies-web-core/lib/webcam-capture.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [encode-pace] ${label}  ${String(detail)}`);
}

/** Offers `n` frames, `behind` of them to a busy encoder. */
function offer(pace: ReturnType<typeof createEncodePace>, n: number, behind: number): void {
    for (let i = 0; i < n; i++) pace.note(i < behind);
}

{
    const pace = createEncodePace();
    offer(pace, PACE_MIN_SAMPLES - 1, PACE_MIN_SAMPLES - 1);
    check('a short burst of drops is not a verdict', !pace.tooSlow(),
        `${PACE_MIN_SAMPLES - 1} frames, all behind`);
}

{
    const pace = createEncodePace();
    offer(pace, PACE_MIN_SAMPLES, PACE_MIN_SAMPLES);
    check('an encoder taking nothing is too slow', pace.tooSlow());
}

{
    // Exactly at the ratio is still keeping up; past it is not.
    const pace = createEncodePace();
    offer(pace, 120, 20);
    check('dropping exactly a sixth is not yet too slow', !pace.tooSlow(), '20 of 120');
    offer(pace, 120, 21);
    check('dropping more than a sixth is', pace.tooSlow(),
        `ratio ${(21 / 120).toFixed(3)} > ${PACE_BEHIND_RATIO.toFixed(3)}`);
}

{
    // 30 fps asked for, 19 delivered: what Firefox does with a real camera.
    const pace = createEncodePace();
    offer(pace, 120, 44);
    check('a codec delivering 19 of 30 is too slow', pace.tooSlow(), 'ratio 0.367');
}

{
    // 30 fps asked for, 25 delivered: still choppy, still a busy core.
    const pace = createEncodePace();
    offer(pace, 120, 20);
    offer(pace, 60, 12);
    check('a codec delivering 25 of 30 is too slow', pace.tooSlow(), 'ratio 0.178');
}

{
    const pace = createEncodePace();
    offer(pace, 240, 8);
    check('an encoder keeping up is never demoted', !pace.tooSlow(), `ratio ${(8 / 240).toFixed(3)}`);
}

{
    // The window restarts on a verdict, so the next codec is judged on its own
    // frames rather than inheriting the backlog of the one it replaced.
    const pace = createEncodePace();
    offer(pace, PACE_MIN_SAMPLES, PACE_MIN_SAMPLES);
    pace.tooSlow();
    check('a verdict starts a fresh window', pace.behindRatio() === 0);
    offer(pace, PACE_MIN_SAMPLES, 0);
    check('and the next codec is judged alone', !pace.tooSlow());
}

{
    const pace = createEncodePace();
    offer(pace, 10, 10);
    pace.reset();
    check('reset clears the window', pace.behindRatio() === 0);
}

{
    const lag = createLagGauge(30);
    check('an idle encoder has no lag', lag.lagMs(1000) === 0);
    lag.sent(0, 1000);
    lag.answered(0);
    check('an answered frame stops counting', lag.lagMs(9000) === 0);
}

{
    const lag = createLagGauge(30);
    lag.sent(0, 1000);
    lag.sent(33333, 1033);
    const at = 1000 + lag.budgetMs + 1;
    check('an unanswered frame past the budget is behind', lag.lagMs(at) > lag.budgetMs,
        `${lag.lagMs(at).toFixed(1)}ms > ${lag.budgetMs.toFixed(1)}ms`);
}

{
    // Answering a later timestamp settles the frames a discarding encoder ate.
    const lag = createLagGauge(30);
    lag.sent(0, 1000);
    lag.sent(33333, 1033);
    lag.sent(66666, 1066);
    lag.answered(33333);
    check('answering settles every earlier frame', lag.lagMs(9000) === 9000 - 1066);
}

{
    const lag30 = createLagGauge(30);
    const lag15 = createLagGauge(15);
    check('the budget is capture intervals, not wall time',
        lag15.budgetMs === 2 * lag30.budgetMs && lag30.budgetMs === PACE_LAG_INTERVALS * 1000 / 30,
        `${lag30.budgetMs}ms at 30fps, ${lag15.budgetMs}ms at 15fps`);
    check('an unknown rate falls back to a sane budget', createLagGauge(0).budgetMs === PACE_LAG_INTERVALS * 1000 / 30);
}

{
    const lag = createLagGauge(30);
    lag.sent(0, 1000);
    lag.reset();
    check('reset forgets outstanding frames', lag.lagMs(9000) === 0);
}

/** The encoders the encode worker made, the probe's among them. */
const encoders: FakeEncoder[] = [];

/** An encoder that answers each frame at once, until a check has it fail. */
class FakeEncoder {
    static isConfigSupported = (config: VideoEncoderConfig): Promise<VideoEncoderSupport> => Promise.resolve({ supported: true, config });
    state: CodecState = 'unconfigured';
    encodeQueueSize = 0;
    /** Whether `encode` throws. */
    throws = false;
    init: VideoEncoderInit;
    constructor(init: VideoEncoderInit) { this.init = init; encoders.push(this); }
    configure(): void { this.state = 'configured'; }
    encode(frame: { timestamp: number }): void {
        if (this.throws) throw new Error('the encoder is gone');
        this.init.output(standIn<EncodedVideoChunk>({ type: 'key', timestamp: frame.timestamp, byteLength: 1, copyTo: () => {} }));
    }
    flush(): Promise<void> { return Promise.resolve(); }
    close(): void { this.state = 'closed'; }
    /** Fails as an engine reports it: closed, then told. */
    fail(): void { this.state = 'closed'; this.init.error(new DOMException('the encoder is gone')); }
}

/** A running encode worker over some codecs: what it posted, and a camera frame handed to it. */
async function encodeWorker(codecs: string[]): Promise<{ posts: Array<{ type?: string }>; frame: (width?: number) => Promise<void> }> {
    encoders.length = 0;
    Object.assign(globalThis, { VideoEncoder: FakeEncoder satisfies StandIn<typeof VideoEncoder> });
    const posts: Array<{ type?: string }> = [];
    const scope = { postMessage: (m: unknown): void => { posts.push(fields(m)); }, onmessage: null };
    startWorker(workerSource(readSource(join(WEB, 'lib', 'webcam-capture.ts')), 'ENCODE_WORKER_SRC'), 'encode-worker.js', scope);
    let timestamp = 0;
    const frame = async (width = 1280): Promise<void> => {
        timestamp += 33333;
        void post(scope, { type: 'frame', rotation: 0, flip: false, frame: { displayWidth: width, displayHeight: 720, timestamp, close: () => {} } });
        await new Promise((resolve) => { setTimeout(resolve, 5); });
    };
    void post(scope, { type: 'probe', fps: 30, candidates: codecs.map((name, id) => ({ id, name, codecs: [name], extra: {} })) });
    for (let i = 0; i < 10; i++) await frame();
    return { posts, frame };
}

for (const how of ['reports an error', 'throws'] as const) {
    const { posts, frame } = await encodeWorker(['h264']);
    const count = (type: string): number => posts.filter((m) => m.type === type).length;
    check('the encode worker sends the camera', count('chunk') > 0, `${count('chunk')} chunks`);
    const encoder = encoders.at(-1)!;
    if (how === 'throws') encoder.throws = true;
    else encoder.fail();
    for (let i = 0; i < 3; i++) await frame();
    check(`the only codec's encoder ${how}: the worker says that none is left, once`, count('exhausted') === 1, `${count('exhausted')} times`);
}

{
    const { posts, frame } = await encodeWorker(['h264', 'vp8']);
    encoders.at(-1)!.fail();
    for (let i = 0; i < 3; i++) await frame();
    const ready = posts.flatMap((m) => (m.type === 'ready' && 'codec' in m ? [m.codec] : []));
    check('with another codec left, the worker goes on with that', ready.at(-1) === 'vp8' && !posts.some((m) => m.type === 'exhausted'), ready);
}

{
    const { frame } = await encodeWorker(['h264']);
    for (const width of [640, 1280, 640]) await frame(width);
    const open = encoders.filter((e) => e.state !== 'closed').length;
    check('a camera that changes its size leaves one encoder open', open === 1, `${open} of ${encoders.length}`);
}

console.log(`\n[encode-pace] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
