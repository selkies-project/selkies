/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The order a page asks for its scripts in: the streaming core, then, once the
 * stream shows, the rest.
 *
 * The dashboard's scripts weigh twice what the core does. Asked for together
 * they share the link, and on a slow one the stream starts only once nearly
 * all of them have come. Asked for with the core in, they share it with the
 * first picture, which is the largest the stream sends. `fetchpriority` does
 * not order them: a browser has several requests under way at once whatever it
 * says, and the server answers them all. So a built page names the dashboard's
 * scripts, and the preloads of what they import, under a type no browser
 * fetches, and `loadAfterPicture` turns them into what they were.
 * @module
 */
import type { Plugin } from 'vite';

/**
 * Asks for the scripts held back once the core says the stream shows
 * (`selkiesStreamShown` on the window).
 *
 * A core that failed says nothing, and the dashboard is asked for at once. So
 * it is five seconds after a core that came: a host may have no picture to
 * send, and the dashboard is where the user finds out why.
 *
 * Where the core took more than three seconds to come, they are asked for one
 * after another: each connection takes a share of a slow link, and the stream,
 * which has one, would get a sixth of it. An engine that knows no
 * `modulepreload` says nothing of such a link, so there the links are left out,
 * and the scripts bring in the files they name.
 *
 * `reloadOnLostFile` (`page-reload.ts`) counts the scripts held back among the
 * files yet to come, so it watches the new ones as it does the others.
 *
 * The pages carry this function's source, so it uses nothing outside itself. The
 * core calls it as well: a proxy's Content-Security-Policy may refuse the scripts
 * written into the page, and the core is a file of its own. Whoever asks second
 * finds the page marked as asked for.
 * @param coreCame Whether the core calls it, so has come.
 */
export function loadAfterPicture(coreCame = false): void {
    const ask = (): void => {
        const page = document.documentElement.dataset;
        if (page.dashboard) return;
        page.dashboard = 'asked';
        const links = [...document.querySelectorAll<HTMLLinkElement>('link[rel=after-core]')].filter((link) => link.relList.supports('modulepreload'));
        const held = [...links, ...document.querySelectorAll<HTMLScriptElement>('script[type=after-core]')];
        const next = (): void => {
            const file = held.shift();
            if (file instanceof HTMLLinkElement) {
                file.onload = file.onerror = next;
                file.rel = 'modulepreload';
            } else if (file) {
                const script = document.createElement('script');
                script.type = 'module';
                script.crossOrigin = file.crossOrigin;
                script.src = file.src;
                script.onload = script.onerror = next;
                file.replaceWith(script);
            }
        };
        const slow = performance.getEntriesByType('resource').some((file) => file.name.endsWith('/selkies-core.js') && file.duration > 3000);
        for (let n = slow ? 1 : held.length; n > 0; n--) next();
    };
    const settled = ({ type, target }: Event): void => {
        if (!(target instanceof HTMLScriptElement) || !target.matches('[src$="selkies-core.js"]')) return;
        if (type === 'error') ask();
        else setTimeout(ask, 5000);
    };
    for (const type of ['load', 'error']) document.addEventListener(type, settled, true);
    if (coreCame) setTimeout(ask, 5000);
    window.addEventListener('selkiesStreamShown', ask, { once: true });
}

/**
 * The Vite plugin the dashboard's build names, after `pageReload`: it holds
 * back the bundled scripts of each page that carries the core.
 * @returns The plugin.
 */
export function coreFirst(): Plugin {
    return {
        name: 'selkies-core-first',
        apply: 'build',
        transformIndexHtml: {
            order: 'post',
            handler: (html) => {
                if (!html.includes('src="selkies-core.js"')) return html;
                const held = html
                    .replaceAll('<script type="module" crossorigin src="./assets/', '<script type="after-core" crossorigin src="./assets/')
                    .replaceAll('<link rel="modulepreload" crossorigin href="./assets/', '<link rel="after-core" crossorigin href="./assets/');
                if (held === html) throw new Error('the page names no bundled script to hold back');
                return held.replace('<head>', () => `<head><script>(${loadAfterPicture.toString()})()</script>`);
            },
        },
    };
}
