/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A tab that comes back reports a fresh picture only once a frame received
 * after the resume is on the screen (lib/resumed-frame.ts): not for a frame
 * drawn while paused, for the one a `<video>` kept from before the pause, or
 * for an earlier resume, and never where the browser cannot say. The window,
 * its animation frames, its timers, and the `<video>` are stand-ins the checks
 * step by hand.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { mock } from 'node:test';
import { createResumedFrame } from '../../web/selkies-web-core/lib/resumed-frame.ts';
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [resumed-frame] ${label}  ${JSON.stringify(detail)}`);
}

/** What the module posted to the page. */
const posted: unknown[] = [];
const page = {
    videoStale: undefined as boolean | undefined,
    location: standIn<Location>({ origin: 'http://localhost' }),
    postMessage: (message: unknown): void => { posted.push(message); },
};
let painting: FrameRequestCallback[] = [];
Object.assign(globalThis, {
    window: page,
    requestAnimationFrame: (callback: FrameRequestCallback): number => painting.push(callback),
});
mock.timers.enable({ apis: ['setTimeout'] });

/** Runs `count` animation frames. */
function paint(count: number): void {
    for (let i = 0; i < count; i++) {
        const due = painting;
        painting = [];
        due.forEach((callback) => { callback(0); });
    }
}

/** A `<video>` whose frames are presented by hand, `receiveTime` absent where the browser has none. */
function fakeVideo(): { video: HTMLVideoElement; present: (receiveTime?: number) => void } {
    let waiting: VideoFrameRequestCallback[] = [];
    const element: StandIn<HTMLVideoElement> = {
        requestVideoFrameCallback: (callback: VideoFrameRequestCallback): number => waiting.push(callback),
    };
    return {
        video: standIn<HTMLVideoElement>(element),
        present(receiveTime?: number): void {
            const due = waiting;
            waiting = [];
            const frame = standIn<VideoFrameCallbackMetadata>(receiveTime === undefined ? {} : { receiveTime });
            due.forEach((callback) => { callback(0, frame); });
        },
    };
}

/** The page's state since the last call: the stale flag and how many fresh reports came. */
function state(): { stale: boolean | undefined; reports: number } {
    return { stale: page.videoStale, reports: posted.splice(0).length };
}

/** Checks the page's state. */
function expect(label: string, stale: boolean, reports: number): void {
    const now = state();
    check(label, now.stale === stale && now.reports === reports, now);
}

{
    const marks = createResumedFrame();
    marks.handed();
    paint(2);
    check('a frame with no pause before it reports nothing', posted.length === 0 && page.videoStale === undefined);
    marks.paused();
    expect('a pause leaves the picture stale', true, 0);
    marks.handed();
    paint(2);
    expect('a frame drawn while paused is not a fresh one', true, 0);
    marks.resumed();
    check('a resume awaits a frame', marks.awaited());
    marks.handed();
    check('one frame answers it', !marks.awaited());
    paint(1);
    expect('a canvas frame is not on the screen ahead of its paint', true, 0);
    paint(1);
    expect('a canvas frame is fresh after its paint', false, 1);
    marks.handed();
    paint(2);
    expect('later frames report nothing', false, 0);
}

{
    const marks = createResumedFrame();
    const { video, present } = fakeVideo();
    marks.paused();
    marks.resumed();
    marks.handed(video);
    paint(2);
    expect('a frame written to a <video> waits for its presentation', true, 0);
    present();
    paint(2);
    expect('it is fresh once presented', false, 1);
    mock.timers.tick(1000);
    paint(2);
    expect('its grace timer does not report it again', false, 0);
    marks.paused();
    marks.resumed();
    marks.handed(video);
    mock.timers.tick(1000);
    paint(2);
    expect('a presentation never called back is given its grace', false, 1);
}

{
    const marks = createResumedFrame();
    const { video, present } = fakeVideo();
    marks.paused();
    marks.resumed();
    marks.watch(video);
    present(performance.now() - 1000);
    paint(2);
    expect('a peer connection\'s frame from before the resume is not fresh', true, 0);
    present(performance.now() + 1000);
    paint(2);
    expect('the first one received after it is', false, 1);
}

{
    const marks = createResumedFrame();
    const { video, present } = fakeVideo();
    marks.paused();
    marks.resumed();
    marks.watch(video);
    marks.paused();
    present(performance.now() + 1000);
    paint(2);
    expect('a tab hidden again drops the earlier resume\'s watch', true, 0);
    marks.resumed();
    marks.handed();
    marks.paused();
    paint(2);
    expect('and a report still waiting for its paint', true, 0);
}

{
    const marks = createResumedFrame();
    marks.paused();
    marks.resumed();
    marks.watch(standIn<HTMLVideoElement>({}));
    mock.timers.tick(10_000);
    paint(2);
    expect('a browser without video frame callbacks never claims a fresh frame', true, 0);
}

process.exit(failed ? 1 : 0);
