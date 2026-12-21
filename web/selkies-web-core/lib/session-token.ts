/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Secure-mode session token, shared by both transports and the dashboard.
 *
 * The token arrives in the page URL, in one of two places:
 *  - the fragment, as a `token=` item beside the keyword that picks the
 *    display or the sharing role (`#token=<t>`, `#display2-right&token=<t>`).
 *    A browser never sends a fragment, so neither the page load nor a proxy
 *    in front of it records the token, and a token that arrives here is kept
 *    out of every URL the client requests afterwards as well;
 *  - the query (`?token=<t>`), which is in the page's request line already,
 *    so the requests that follow it carry it the same way.
 * A page with both uses the fragment's. In secure mode the WebSocket
 * handshakes and every other `/api/` route want the token, so every caller
 * presents it through one of these:
 *  - scripts put `Authorization: Bearer <token>` on their fetch/XHR calls
 *    (`sessionAuthHeaders`); the server accepts it beside Basic auth too,
 *    since a script's header replaces the browser's cached Basic credentials;
 *  - the data socket offers a fragment token as a WebSocket subprotocol
 *    (`sessionTokenProtocols`) and a query token as `?token=` on its URL, and
 *    the WebRTC signaling socket sends either in its hello message;
 *  - URLs the browser navigates to rather than fetches, such as the
 *    file-manager listing the dashboards open in an iframe, carry a query
 *    token as `?token=` (`withSessionToken`), and the listing keeps it on its
 *    own links, which is what serves a page embedded cross-site, where the
 *    cookie cannot follow; a fragment token leaves them to the cookie;
 *  - a same-site cookie scoped to the API prefix (`installSessionCookie`)
 *    covers anything the browser requests on its own, such as a download link
 *    or a listing opened by hand. It is a session cookie, so closing the
 *    browser clears it, and the next page load with a token overwrites it.
 * The fragment's keyword and the links other pages take are `page-url.ts`'s.
 * A server outside secure mode ignores every carrier.
 * @module
 */
import { readUrlFragment } from './page-url.ts';
import { getRoutePrefix } from './util.ts';

/** Name of the API-scoped session cookie. */
export const SESSION_TOKEN_COOKIE = 'selkies_token';

/**
 * Subprotocol a handshake presenting its token offers first, and the one the
 * server selects: the token rides a second subprotocol, never echoed back.
 */
export const SESSION_TOKEN_PROTOCOL = 'selkies';

/** Prefix of the subprotocol that carries the token, base64url without padding. */
export const SESSION_TOKEN_PROTOCOL_PREFIX = 'selkies.token.';

/**
 * Whether the page's session token came in the fragment, which keeps it out of
 * every URL the client requests.
 * @returns Whether it came in the fragment.
 */
export function sessionTokenInFragment(): boolean {
    return readUrlFragment().token !== '';
}

/**
 * Reads the session token from the page URL: the fragment's `token=` item, or
 * else the `?token=` query parameter.
 * @returns The token, or `''` when the page has none (legacy mode, or a context without a location).
 */
export function getSessionToken(): string {
    const fromFragment = readUrlFragment().token;
    if (fromFragment) return fromFragment;
    if (typeof window === 'undefined' || !window.location) return '';
    try {
        return new URLSearchParams(window.location.search).get('token') || '';
    } catch (_) {
        return '';
    }
}

/**
 * Request headers with the Bearer token added when the page holds one.
 * @param headers Headers to extend; copied untouched without a token, and an Authorization already set is left alone.
 * @returns A plain header object.
 */
export function sessionAuthHeaders(headers?: Record<string, string>): Record<string, string> {
    const base: Record<string, string> = Object.assign({}, headers || {});
    const token = getSessionToken();
    if (token && !('Authorization' in base)) {
        base.Authorization = `Bearer ${token}`;
    }
    return base;
}

/**
 * A same-origin URL with a query token appended as `token=`, for URLs the
 * browser navigates to (an iframe src, a link) rather than fetches. A token
 * that came in the fragment is left to the cookie, so no request line ever
 * carries it.
 * @param url Page-relative URL, without a token of its own.
 * @returns The URL as given without a query token, else with the token encoded into its query.
 */
export function withSessionToken(url: string): string {
    if (sessionTokenInFragment()) return url;
    const token = getSessionToken();
    if (!token) return url;
    const cut = url.indexOf('#');
    const [path, fragment] = cut < 0 ? [url, ''] : [url.slice(0, cut), url.slice(cut)];
    return `${path}${path.includes('?') ? '&' : '?'}token=${encodeURIComponent(token)}${fragment}`;
}

/**
 * base64url of a string's UTF-8 bytes, without padding, which keeps any token
 * inside the characters a subprotocol name allows.
 * @param text The text to encode.
 * @returns The base64url encoding.
 */
function base64url(text: string): string {
    let binary = '';
    for (const byte of new TextEncoder().encode(text)) binary += String.fromCharCode(byte);
    return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/==?$/, '');
}

/**
 * The subprotocols the data socket offers so that its handshake carries a
 * fragment token without a URL: `selkies`, which the server selects, then the
 * token behind `selkies.token.`, which the server reads and never echoes. A
 * query token rides the socket URL instead, so a page opened with one depends
 * on nothing new from a proxy in front.
 * @returns The two subprotocols, or none without a fragment token.
 */
export function sessionTokenProtocols(): string[] {
    const { token } = readUrlFragment();
    if (!token) return [];
    return [SESSION_TOKEN_PROTOCOL, SESSION_TOKEN_PROTOCOL_PREFIX + base64url(token)];
}

/**
 * Mirrors the page's token into the API-scoped session cookie.
 *
 * Called once by each core at load. A page without a token leaves any
 * existing cookie alone, since another tab may still be using it; a cookie
 * write the browser blocks leaves the other carriers, which is why this is
 * best-effort.
 */
export function installSessionCookie(): void {
    const token = getSessionToken();
    if (!token || typeof document === 'undefined') return;
    // Secure wherever the page is served over HTTPS; a plain-HTTP page cannot set it.
    const secure = window.location.protocol === 'https:' ? '; Secure' : '';
    try {
        document.cookie = `${SESSION_TOKEN_COOKIE}=${encodeURIComponent(token)}; path=${getRoutePrefix()}/api/; SameSite=Strict${secure}`;
    } catch (_) { /* cookies unavailable */ }
}
