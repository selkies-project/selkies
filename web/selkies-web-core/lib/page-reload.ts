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
 * lost, so none of them can be what notices: the builds (`vite.config.ts`) write
 * `reloadOnLostFile` into the head of every page, ahead of the files it watches.
 * @module
 */

/**
 * Loads the page again when a module script or a stylesheet of its own failed.
 *
 * It acts on `load`, when the page's other files have come and the browser's
 * cache holds them, so the next load asks for little more than the lost one.
 * The page is reloaded only once the server answers for it (502, 503 and 504
 * are a gateway saying that it does not), since the browser's error page would
 * have nothing left to retry. The first wait is a second: a page that lost only
 * a stylesheet streams by then, and the server refuses one that connects again
 * within half a second (`RECONNECT_DEBOUNCE_MS`). After three reloads in a row
 * the file is taken for missing, and a notice names the first that failed: the
 * scripts importing it fail after it. `history.state` counts the reloads, which
 * outlives them also where storage is refused; a page that loads whole starts
 * the count over.
 *
 * The pages carry this function's source, so it uses nothing outside itself.
 */
export function reloadOnLostFile(): void {
    const MAX_RELOADS = 3;
    const state: unknown = history.state;
    const reloads = typeof state === 'object' && state !== null && 'selkiesReloads' in state ? Number(state.selkiesReloads) : 0;
    const count = (n: number): void => { history.replaceState(Object.assign({}, history.state, { selkiesReloads: n }), ''); };
    let lost = '';

    const reloadOnceServed = async (wait: number): Promise<void> => {
        for (let served = false; !served; wait = Math.min(2 * wait, 10_000)) {
            await new Promise((done) => { setTimeout(done, wait); });
            try {
                const signal = typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(5000) : undefined;
                const res = await fetch(location.href, { method: 'HEAD', cache: 'no-store', redirect: 'manual', signal });
                served = ![502, 503, 504].includes(res.status);
            } catch { /* nothing answers yet */ }
        }
        count(reloads + 1);
        location.reload();
    };

    addEventListener('error', ({ target }) => {
        let url = '';
        if (target instanceof HTMLScriptElement && target.type === 'module') url = target.src;
        else if (target instanceof HTMLLinkElement && target.rel === 'stylesheet') url = target.href;
        if (url.startsWith(`${location.origin}/`)) lost ||= url;
    }, true);

    addEventListener('load', () => {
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
    });
}
