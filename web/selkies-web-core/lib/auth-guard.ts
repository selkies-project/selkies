/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0 (the "License"); you may not use this file except in
 * compliance with the License. A copy of the License is at
 * https://mozilla.org/MPL/2.0/.
 */

/**
 * Page reload on an authentication wall that moves under a live page.
 *
 * When basic auth is enabled on the server or proxy, or a session expires,
 * the stream either dead-stalls or keeps streaming while every API call
 * returns 401. Either way only a fresh document can re-present the login, so
 * any observed same-origin 401 reloads the page once. The server's own Bearer
 * verdicts are exempt: a reload cannot change them. `installAuthGuard` wraps
 * `window.fetch` for the whole page (cores and dashboards share it) and
 * publishes `window.__selkiesAuthProbe`, which socket close handlers call so
 * a WebSocket dropped by the auth wall triggers the same reload instead of
 * silently retrying.
 *
 * Reloads are chained through a stamp that survives them: a deployment that
 * serves the page without auth but keeps API routes permanently 401 (an
 * expired app cookie, split forward-auth) would otherwise reload forever.
 * Two reloads inside the window still re-present an auth wall when the
 * document itself is challenged, since that path self-terminates, while a
 * permanent API-only 401 stops reloading. The stamp lives in sessionStorage,
 * falling back to `history.state` where storage is blocked (private modes,
 * cookie-blocked embeds) because that rides the session-history entry
 * through `location.reload()`.
 * @module
 */
import { fields, isRecord } from './narrow.ts';

declare global {
  interface Window {
    __selkiesAuthReload?: () => void;
    __selkiesAuthProbe?: () => void;
  }
}

let installed = false;

/** The stamp `reloadOnce` leaves behind for the next document. */
interface ReloadStamp {
  at: number;
  n: number;
}

/** Whether a stored value is a stamp `reloadOnce` left. */
const isStamp = (value: unknown): value is ReloadStamp =>
  isRecord(value) && typeof value.at === 'number' && typeof value.n === 'number';

/**
 * Installs the fetch wrapper and the probe once per page.
 *
 * The server's token verdicts (secure mode: a route wanting a session or
 * master token) name the Bearer scheme in `WWW-Authenticate`; a reload would
 * re-present the very same token, so those are left to the caller (the
 * file-upload error, the mode-switch master-token prompt).
 */
export function installAuthGuard(): void {
  if (installed || typeof window === 'undefined') return;
  installed = true;
  const realFetch: typeof window.fetch = window.fetch.bind(window);
  const STAMP_KEY = '__selkiesAuthReloadChain';
  const WINDOW_MS = 30000;
  const MAX_CHAIN = 2;
  const readStamp = (): ReloadStamp | null => {
    try {
      const s: unknown = JSON.parse(sessionStorage.getItem(STAMP_KEY) || 'null');
      if (isStamp(s)) return s;
    } catch (_) { /* storage blocked */ }
    try {
      const h = fields(window.history.state)[STAMP_KEY];
      if (isStamp(h)) return h;
    } catch (_) { /* history unavailable */ }
    return null;
  };
  const writeStamp = (stamp: ReloadStamp): void => {
    let stored = false;
    try {
      sessionStorage.setItem(STAMP_KEY, JSON.stringify(stamp));
      stored = true;
    } catch (_) { /* storage blocked */ }
    if (stored) return;
    try {
      const h: unknown = window.history.state;
      if (h == null || (typeof h === 'object' && !Array.isArray(h))) {
        window.history.replaceState(
          Object.assign({}, h || {}, { [STAMP_KEY]: stamp }), '');
      }
    } catch (_) { /* history unavailable */ }
  };
  let chain = 0;
  const stamp = readStamp();
  if (stamp && Date.now() - stamp.at < WINDOW_MS) chain = Math.trunc(stamp.n) || 0;
  let reloading = false;
  let capWarned = false;
  const reloadOnce = (): void => {
    if (reloading || chain >= MAX_CHAIN) {
      if (!reloading && !capWarned) {
        capWarned = true;
        console.warn('auth-guard: 401 persists after reloads; leaving the page as-is instead of looping.');
      }
      return;
    }
    reloading = true;
    writeStamp({ at: Date.now(), n: chain + 1 });
    window.location.reload();
  };
  /** Whether a request targets this origin; a third-party API's 401 must not reload the page. */
  const sameOrigin = (input: RequestInfo | URL): boolean => {
    try {
      const url = (typeof input === 'string' || input instanceof URL)
        ? String(input) : (input as Request).url;
      return new URL(url, window.location.href).origin === window.location.origin;
    } catch (_) {
      return true;
    }
  };
  const isTokenVerdict = (res: Response): boolean => {
    try {
      return /^Bearer realm="Selkies/i.test(res.headers.get('WWW-Authenticate') || '');
    } catch (_) {
      return false;
    }
  };
  window.__selkiesAuthReload = reloadOnce;
  window.fetch = async (...args: Parameters<typeof realFetch>): Promise<Response> => {
    const res: Response = await realFetch(...args);
    if (res.status === 401 && sameOrigin(args[0] as RequestInfo | URL) && !isTokenVerdict(res)) reloadOnce();
    return res;
  };
  /**
   * Probe socket close handlers call: the HEAD goes through the wrapped
   * fetch, so it either proves a 401 and reloads, or quietly does nothing.
   */
  window.__selkiesAuthProbe = (): void => {
    try {
      window.fetch(new Request(window.location.href, {
        method: 'HEAD',
        cache: 'no-store',
        credentials: 'same-origin',
      })).catch(() => { });
    } catch (_) { /* fetch unavailable */ }
  };
}
