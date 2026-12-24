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
 * @module
 */

/**
 * Ends the session when the page goes away. A page that comes back (from the
 * back/forward cache) reloads for a new one, which cannot repeat: the `pageshow` of
 * a loaded page is not `persisted`.
 * @param leave Ends the session.
 */
export function onPageLeave(leave: () => void): void {
    window.addEventListener('pagehide', leave);
    window.addEventListener('pageshow', (event: PageTransitionEvent): void => {
        if (event.persisted) window.location.reload();
    });
}
