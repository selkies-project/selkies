/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The reload of a page that lost one of its files while it loaded.
 *
 * A browser asks once for each module script and stylesheet a page names. A
 * network change (a laptop waking up, a Wi-Fi reconnecting) drops the requests
 * under way, and the page then stays blank, without a stream, or without its
 * dashboard until something loads it again. Any of its scripts may be the one
 * lost, so none of them can be what notices: every page the builds make carries
 * `reloadOnLostFile` in its head, ahead of the files it watches, where
 * `pageReload` puts it.
 * @module
 */
import type { Plugin } from 'vite';
import { serverUnavailable } from './server-unavailable.ts';

/**
 * Loads the page again when a module script or a stylesheet of its own failed.
 *
 * It acts once every one of them has come or failed, those `coreFirst` holds
 * back (`core-first.ts`) among them, when the browser's cache
 * holds the others, so the next load asks for little more than the lost one.
 * The window's `load` may be long after that: the core streams before the
 * dashboard has come, and Chromium holds `load` back for a `<video>` without a
 * frame, which on a still screen is until something moves on it.
 *
 * The page is reloaded only once the server answers for it (gateway and
 * Cloudflare origin errors say that it does not, and five seconds of silence are no
 * answer either), since the browser's error page would have nothing left to
 * retry. The first wait is a second, which mostly keeps the new page's
 * connection more than `RECONNECT_DEBOUNCE_MS` behind that of a page that
 * streamed without the lost file; closer to it, the server refuses the first
 * attempt and the client makes another. After three reloads in a row the file
 * is taken for missing, and a notice names the first that failed: the scripts
 * importing it fail after it. The notice is in English only, because the
 * translations are in one of the files that may be lost. `history.state` counts
 * the reloads, which outlives them also where storage is refused; a page that
 * loads whole starts the count over.
 *
 * The pages carry this function's source and the status predicate it takes.
 * @param unavailable Whether a response says the origin is unavailable.
 */
export function reloadOnLostFile(unavailable: (status: number) => boolean): void {
    const MAX_RELOADS = 3;
    const FILES = 'script[type=module][src], script[type=after-core], link[rel=stylesheet]';
    const state: unknown = history.state;
    const reloads = typeof state === 'object' && state !== null && 'selkiesReloads' in state ? Number(state.selkiesReloads) : 0;
    const count = (n: number): void => { history.replaceState(Object.assign({}, history.state, { selkiesReloads: n }), ''); };
    const settled = new Set<Element>();
    let lost = '';
    let acted = false;

    const reloadOnceServed = async (wait: number): Promise<void> => {
        for (let served = false; !served; wait = Math.min(2 * wait, 10_000)) {
            await new Promise((done) => { setTimeout(done, wait); });
            const silence = new AbortController();
            setTimeout(() => { silence.abort(); }, 5000);
            try {
                const res = await fetch(location.href, { method: 'HEAD', cache: 'no-store', redirect: 'manual', signal: silence.signal });
                served = !unavailable(res.status);
            } catch { /* nothing answers yet */ }
        }
        count(reloads + 1);
        location.reload();
    };

    const look = (): void => {
        if (acted || document.readyState === 'loading' || ![...document.querySelectorAll(FILES)].every((file) => settled.has(file))) return;
        acted = true;
        if (!lost) {
            if (reloads) count(0);
        } else if (reloads < MAX_RELOADS) {
            void reloadOnceServed(1000 * 2 ** reloads);
        } else {
            const notice = document.createElement('p');
            notice.setAttribute('role', 'alert');
            notice.style.cssText = 'position:fixed;inset:0 0 auto;z-index:9999;margin:0;padding:1em;background:#fff;color:#000;font:1rem sans-serif;text-align:center';
            notice.textContent = `${lost} did not load. Reload the page to try again.`;
            document.body.append(notice);
        }
    };

    const settle = ({ type, target }: Event): void => {
        // Pictures and frames load here too, for as long as the page lives
        if (acted || !(target instanceof HTMLScriptElement || target instanceof HTMLLinkElement) || !target.matches(FILES)) return;
        settled.add(target);
        const url = target instanceof HTMLScriptElement ? target.src : target.href;
        if (type === 'error' && url.startsWith(`${location.origin}/`)) lost ||= url;
        look();
    };
    // An element's `load` reaches the document and not the window
    for (const type of ['load', 'error']) document.addEventListener(type, settle, true);
    document.addEventListener('DOMContentLoaded', look);
}

/**
 * The Vite plugin both builds name: it writes `reloadOnLostFile` into the head
 * of each page, where the tags of a `pre` hook stand ahead of the files Vite
 * adds. The development server goes without it, since a compile error has to
 * stay on the screen there.
 * @returns The plugin.
 */
export function pageReload(): Plugin {
    return {
        name: 'selkies-page-reload',
        apply: 'build',
        transformIndexHtml: {
            order: 'pre',
            handler: () => [{ tag: 'script', children: `(${reloadOnLostFile.toString()})(${serverUnavailable.toString()})`, injectTo: 'head' }],
        },
    };
}
