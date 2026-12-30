/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The page URL as the client reads and hands it on.
 *
 * Its fragment holds a keyword that picks the display or the sharing role
 * (`#display2-right`, `#shared`, `#player2`) and may hold the session token as
 * a `token=` item beside it (`#display2-right&token=<t>`), in either order.
 * Everything that reads the fragment reads the keyword alone
 * (`urlFragmentKeyword`), so no hash parser sees the token and none logs it; a
 * window this page opens for the session carries a fragment token on in its own
 * fragment (`fragmentWithSessionToken`), on this page's origin
 * (`sessionPageURL`), and a sharing link starts from the page
 * without any token (`shareablePageURL`).
 * @module
 */

/** The fragment's keyword (`#display2-right`) and token, either possibly `''`. */
export interface UrlFragment {
  keyword: string;
  token: string;
}

/**
 * Splits the page URL's fragment into its keyword and its token.
 *
 * Items are `&`-separated; the token is the `token=` item, percent-decoded as a
 * query value is, and the keyword is the first other item.
 * @returns The keyword with its `#`, or `''` without one, and the token, or `''`.
 */
export function readUrlFragment(): UrlFragment {
  let keyword = '';
  let token = '';
  if (typeof window === 'undefined' || !window.location) return { keyword, token };
  const fragment = String(window.location.hash || '').replace(/^#/, '');
  for (const item of fragment.split('&')) {
    if (item.startsWith('token=')) {
      if (!token) {
        try {
          token = new URLSearchParams(item).get('token') || '';
        } catch (_) { /* an undecodable item carries no token */ }
      }
    } else if (!keyword && item) {
      keyword = `#${item}`;
    }
  }
  return { keyword, token };
}

/**
 * The display or sharing keyword of the page URL's fragment, without the token
 * that may ride beside it.
 * @returns The keyword with its `#`, or `''` when there is none.
 */
export function urlFragmentKeyword(): string {
  return readUrlFragment().keyword;
}

/**
 * The display id a page's `display` query parameter names (`2` or `display2`),
 * where it has a valid one.
 * @returns The display id, or null without one.
 */
export function queryDisplayId(): string | null {
  if (typeof window === 'undefined' || !window.location) return null;
  let raw: string | null;
  try {
    raw = new URLSearchParams(window.location.search).get('display');
  } catch (_) {
    return null;
  }
  if (!raw) return null;
  const value = raw.trim().toLowerCase();
  if (value === 'primary' || value === '1') return 'primary';
  if (/^(?:[1-9]\d+|[2-9])$/.test(value)) return `display${value}`;
  if (/^display(?:[1-9]\d+|[2-9])$/.test(value)) return value;
  return null;
}

/** Whether the page's query asks for view-only sharing (`view=1`). */
export function queryViewOnly(): boolean {
  if (typeof window === 'undefined' || !window.location) return false;
  try {
    const value = new URLSearchParams(window.location.search).get('view');
    return value === '1' || value === 'true';
  } catch (_) {
    return false;
  }
}

/**
 * The fragment for another page of this session, such as the second display's
 * window: the keyword, then the page's token when it came in the fragment. A
 * query token stays in the query, which the caller keeps.
 * @param keyword The keyword without its `#` (`display2-right`).
 * @returns `#keyword`, with `&token=` added for a fragment token.
 */
export function fragmentWithSessionToken(keyword: string): string {
  const { token } = readUrlFragment();
  return token ? `#${keyword}&token=${encodeURIComponent(token)}` : `#${keyword}`;
}

/**
 * The absolute URL of another page of this session (the second display's
 * window): this page's origin, path, and query, then the fragment of
 * `fragmentWithSessionToken`. The origin is written out because a path alone
 * resolves against the page, and one starting with `//` would name another
 * host, which the fragment's token must never reach.
 * @param keyword The keyword without its `#` (`display2-right`).
 * @returns The URL to open.
 */
export function sessionPageURL(keyword: string): string {
  const here = new URL(window.location.href);
  for (const key of ['display', 'view']) here.searchParams.delete(key);
  return `${here.origin}${here.pathname}${here.search}${fragmentWithSessionToken(keyword)}`;
}

/**
 * The page URL a sharing link starts from: this page without its fragment and
 * without `token`, `display`, or `view` query parameters, so a link handed to
 * someone else carries neither the sharer's credential nor a page selection.
 */
export function shareablePageURL(): string {
  if (typeof window === 'undefined' || !window.location) return '';
  try {
    const url = new URL(window.location.href);
    url.searchParams.delete('token');
    for (const key of ['display', 'view']) url.searchParams.delete(key);
    url.hash = '';
    return url.href;
  } catch (_) {
    return `${window.location.origin}${window.location.pathname}`;
  }
}

/**
 * The URL of another page of this session without a display keyword in its
 * fragment, retaining this page's session token where it rode the fragment.
 * The caller selects the display through the new tab's storage before it
 * navigates, so the address bar stays clean.
 */
export function cleanSessionPageURL(): string {
  const here = new URL(window.location.href);
  for (const key of ['display', 'view']) here.searchParams.delete(key);
  const { token } = readUrlFragment();
  here.hash = token ? `token=${encodeURIComponent(token)}` : '';
  return here.href;
}

/**
 * `shareablePageURL` as a page-relative link: the path and the query without
 * `token`, `display`, or `view`, every segment and value encoded again, for
 * the `href` of a link the page renders.
 */
export function shareablePagePath(): string {
  if (typeof window === 'undefined' || !window.location) return '';
  const decoded = (part: string): string => {
    try { return decodeURIComponent(part); } catch (_) { return part; }
  };
  const url = new URL(window.location.href);
  for (const key of ['token', 'display', 'view']) url.searchParams.delete(key);
  const segments: string[] = [];
  for (const segment of url.pathname.split('/')) segments.push(encodeURIComponent(decoded(segment)));
  const pairs: string[] = [];
  for (const [key, value] of url.searchParams) pairs.push(`${encodeURIComponent(key)}=${encodeURIComponent(value)}`);
  const path = segments.join('/');
  return pairs.length ? `${path}?${pairs.join('&')}` : path;
}
