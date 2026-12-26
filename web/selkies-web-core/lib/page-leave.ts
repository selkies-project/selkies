/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The end of a page's session with the page.
 *
 * A browser may keep a page it no longer shows: Safari holds a closed tab for
 * a while, and any engine may hold one that was navigated away from. Its
 * socket, workers, and sound would run on beside the page that follows it, so
 * the session ends on `pagehide`, the one event every engine sends then.
 * `beforeunload` is no such event: iPadOS does not send it reliably, and a
 * download or a `mailto:` link fires it on a page that stays. A tab that is
 * only hidden gets no `pagehide`.
 *
 * Nor does an app on an iPhone's or iPad's Home Screen, whose page is only told
 * that it is hidden, closed or not, and goes on for as long as it plays. WebKit
 * counts a playback worklet as playing whatever it puts out, so a quiet desktop
 * keeps such a page running as well. An app that stays hidden and silent
 * therefore ends its session itself (`leaveWhenSilent`).
 * @module
 */
import { sessionAuthHeaders } from './session-token.ts';
import { homeScreenApp, serverAnswers } from './util.ts';

/** How long a Home Screen app keeps its session hidden and silent. */
const SILENT_MS = 5 * 60 * 1000;
/** How often a hidden one is looked at; WebKit runs a hidden page's timers about as often. */
const LOOK_MS = 1000;
/**
 * The lowest peak that counts as sound, about -66 dBFS. A quiet desktop is sent
 * as nothing and played as zeros; the highest a program's silence reaches is
 * the dither of a 16-bit player, some 10 dB below this once decoded.
 */
const AUDIBLE_PEAK = 2 ** -11;

/** What a core tells of its session while the page is hidden. */
export interface SessionUse {
    /** The peak of the sound played since the last call, after the page's own volume, 1 being full scale. */
    peak: () => Promise<number>;
    /** Whether the session is in use without a sound: the microphone is on, or a file is on its way up. */
    busy: () => boolean;
}

/**
 * Ends the session when the page goes away. A page that comes back (from the
 * back/forward cache) reloads for a new one, which cannot repeat: the `pageshow` of
 * a loaded page is not `persisted`.
 * @param leave Ends the session.
 * @param use What the session is doing.
 */
export function onPageLeave(leave: () => void, use: SessionUse): void {
    window.addEventListener('pagehide', leave);
    window.addEventListener('pageshow', (event: PageTransitionEvent): void => {
        if (event.persisted) window.location.reload();
    });
    if (homeScreenApp()) leaveWhenSilent(leave, use);
}

/**
 * Ends the session of an app that was hidden for SILENT_MS, with no sound and
 * no other use of it in that time, and reloads the page for a new one when it
 * is shown again.
 *
 * The time is the wall clock's, which goes on while the system holds the page
 * frozen, as it does once WebKit no longer counts it as playing. A look first
 * hears what was played since the last one and then judges the time, so a sound
 * that has just begun is not cut off. Where the last look was SILENT_MS ago, the
 * page was frozen and its last sound is as old, so the time alone counts. A page
 * that is shown is judged before the core hears of it, so nothing of the old
 * session is resumed.
 * @param leave Ends the session.
 * @param use What the session is doing.
 */
function leaveWhenSilent(leave: () => void, { peak, busy }: SessionUse): void {
    /** Since when the page is hidden with nothing heard, null while it is shown. */
    let since = document.hidden ? Date.now() : null;
    let left = false;
    let looked = Date.now();
    const ended = (): boolean => {
        if (!left && since !== null && Date.now() - since >= SILENT_MS) {
            left = true;
            leave();
        }
        return left;
    };
    setInterval(async (): Promise<void> => {
        const now = Date.now();
        const frozen = now - looked >= SILENT_MS;
        looked = now;
        if (since === null || left) return;
        if (frozen || !(busy() || await peak() >= AUDIBLE_PEAK)) ended();
        else if (since !== null) since = Math.max(since, now);
    }, LOOK_MS);
    window.addEventListener('visibilitychange', (): void => {
        if (!document.hidden && ended()) void startAnew();
        since = document.hidden ? Date.now() : null;
    }, true);
}

/**
 * Reloads the page as soon as the server answers. An app opened as its device
 * wakes can be ahead of the network, and has no button to reload the error page
 * it would be left with. One that is hidden again waits for its next opening.
 */
async function startAnew(): Promise<void> {
    while (!document.hidden) {
        if (await serverAnswers(window.location.href, sessionAuthHeaders())) {
            if (!document.hidden) window.location.reload();
            return;
        }
        await new Promise((resolve) => { setTimeout(resolve, LOOK_MS); });
    }
}
