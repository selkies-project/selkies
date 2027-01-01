/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Entry point of the web client: names the tab after the web root's manifest,
 * picks the streaming transport, and starts it.
 *
 * The transport is `window.__SELKIES_STREAMING_MODE__` when the page injects
 * one, else the `stream_mode` the last session persisted, else WebSockets. A
 * dashboard switches it by posting a `{type: "mode", mode}` window message; the
 * choice is persisted and the page reloads two seconds later, since the two
 * cores are not built for an in-place hand-off. WebSockets and WebTransport
 * share a core, which goes from one to the other by itself. A host page that sets
 * `window.__SELKIES_DEFER_INITIALIZATION` starts the client itself through
 * `window.selkiesCoreInitialize()`, or leaves its request for `/api/status` in
 * `window.__SELKIES_STATUS__`, on whose answer the client starts in the mode it
 * names; otherwise the client starts on load.
 *
 * Persisted settings live in localStorage under the `getStorageAppName()`
 * namespace (origin plus pathname, never the query: a per-session `?token=`
 * must not mint a namespace per connect and exhaust the origin's quota). This
 * module also owns the one-time migration from the two legacy key schemes: a
 * sanitizer that kept `?`, `=`, and `:` literal, and a full-href derivation
 * whose token-scoped keys are pruned on every load to recover stores the leak
 * already filled.
 * @module
 */

import { storeItem } from "./lib/page-storage.ts";
import { getStorageAppName } from "./lib/util.ts";
import { storedStreamMode, storeStreamMode } from "./lib/mode-switch.ts";
import { titleFromManifest } from "./lib/page-title.ts";
import { loadAfterPicture } from "./lib/core-first.ts";
import { fields, stringOr } from "./lib/narrow.ts";
import webrtc from "./selkies-wr-core.ts";
import websockets from "./selkies-ws-core.ts";

// The page asks for its dashboard itself, unless a policy refuses the scripts written into it.
loadAfterPicture(true);

/** The core a started transport exposes; only the WebRTC core needs `initialize`. */
interface StreamingCore {
    initialize?: () => void;
}

declare global {
    /** The page-injected runtime switches of the entry point. */
    interface Window {
        __SELKIES_STREAMING_MODE__?: string;
        __SELKIES_DEFER_INITIALIZATION?: boolean;
        /** The page's own request for `/api/status`, begun ahead of the core; undefined where it failed. */
        __SELKIES_STATUS__?: Promise<unknown>;
        /** The page's own request for `/api/turn`, null where it failed; absent once the WebRTC core took it. */
        __SELKIES_TURN__?: Promise<Response | null>;
        /** The worker in which the page began a WebTransport session ahead of the core, and where it asked for it; null once the core opened its first socket. */
        __SELKIES_SESSION__?: { worker: Worker; offer: string } | null;
        /** Set once the client started, or failed to. */
        __SELKIES_CORE_STARTED__?: boolean;
        /** The last message of each type posted before the dashboard mounted, which removes it then. */
        __SELKIES_EARLY__?: Map<string, unknown>;
        selkiesCoreInitialize?: () => void;
    }
}

const STREAM_MODE_WEBRTC = "webrtc";
const STREAM_MODE_WEBSOCKETS = "websockets";
const STREAM_MODE_WEBTRANSPORT = "webtransport";

/** Origin plus pathname, the string the legacy key prefix was derived from. */
const urlForKey: string = window.location.origin + window.location.pathname;
const storageAppName: string = getStorageAppName();

/**
 * Migrates settings from the legacy key prefix and prunes token-scoped keys.
 *
 * Query-less legacy keys are copied to the current prefix once, and only when
 * no key under the current prefix exists yet, so settings saved since are
 * never clobbered; a flag key makes the copy run at most once. Token-scoped
 * keys (legacy prefix plus a literal `?`) are removed on every load, which is
 * cheap and frees quota before any write (`removeItem` never hits the quota).
 */
(function migrateStorageKeys(): void {
    try {
        if (typeof localStorage === 'undefined') return;
        // The legacy sanitizer kept a-z and 0x2E-0x5F literal.
        let oldAppName = '';
        for (let i = 0; i < urlForKey.length; i++) {
            const c = urlForKey.charCodeAt(i);
            oldAppName += ((c >= 0x2E && c <= 0x5F) || (c >= 0x61 && c <= 0x7A)) ? urlForKey[i] : '_';
        }
        const tokenPrefix = oldAppName + '?';
        const staleKeys: string[] = [];
        for (let i = 0; i < localStorage.length; i++) {
            const k = localStorage.key(i);
            if (k && k.startsWith(tokenPrefix)) staleKeys.push(k);
        }
        staleKeys.forEach((k) => localStorage.removeItem(k));
        if (staleKeys.length) {
            console.log(`Selkies: removed ${staleKeys.length} stale token-scoped localStorage keys.`);
        }
        if (oldAppName === storageAppName) return;
        const migratedFlagKey = `${storageAppName}_storage_key_migrated`;
        if (localStorage.getItem(migratedFlagKey) !== null) return;

        const oldPrefix = `${oldAppName}_`;
        const newPrefix = `${storageAppName}_`;

        // Snapshot first: the loop below mutates localStorage.
        const allKeys: string[] = [];
        for (let i = 0; i < localStorage.length; i++) {
            const k = localStorage.key(i);
            if (k !== null) allKeys.push(k);
        }
        const hasNew = allKeys.some((k) => k.startsWith(newPrefix));
        const oldKeys = allKeys.filter((k) => k.startsWith(oldPrefix));
        if (!hasNew && oldKeys.length > 0) {
            for (const oldKey of oldKeys) {
                const suffix = oldKey.slice(oldPrefix.length);
                const newKey = newPrefix + suffix;
                if (localStorage.getItem(newKey) === null) {
                    const val = localStorage.getItem(oldKey);
                    if (val !== null) storeItem(newKey, val);
                }
            }
            console.log(`Migrated ${oldKeys.length} setting(s) from old storage prefix "${oldPrefix}" to "${newPrefix}".`);
        }
        storeItem(migratedFlagKey, '1');
    } catch (e) {
        console.warn('Storage key migration skipped due to error:', e);
    }
})();

let mode: StreamingCore | null | void = null;

/** The transport `value` names, if it names one. */
const transportNamed = (value: unknown): string | undefined =>
    [STREAM_MODE_WEBRTC, STREAM_MODE_WEBSOCKETS, STREAM_MODE_WEBTRANSPORT].find((m) => m === value);

/**
 * Resolves the transport to start: the injected runtime mode, else the last
 * session's persisted mode; WebSockets where neither names a transport.
 * @returns `"webrtc"`, `"websockets"`, or `"webtransport"`.
 */
function determineStreamingMode(): string {
    const runtimeMode = (typeof window !== 'undefined' && window.__SELKIES_STREAMING_MODE__) ? window.__SELKIES_STREAMING_MODE__ : undefined;
    const wanted = runtimeMode || storedStreamMode();
    const finalMode = transportNamed(wanted) ?? STREAM_MODE_WEBSOCKETS;
    console.log(`Streaming mode determined to be: ${finalMode}`);
    return finalMode;
}

/**
 * Persists a dashboard's `{type: "mode", mode}` request and reloads the page
 * where another core carries the mode; the one running goes over by itself.
 *
 * Only the real transports are persisted: anything else would make every
 * following load throw until localStorage was repaired by hand. The reload
 * waits two seconds so the server has switched modes before it lands.
 * @param event Same-origin window message.
 */
function handleMessage(event: MessageEvent<{ type?: string; mode?: string }>): void {
    if (event.origin !== window.location.origin) return;
    const message = event.data;
    const mode = message.type === "mode" ? transportNamed(message.mode) : undefined;
    if (mode) {
        console.log(`Switching streaming mode to: ${mode}`);
        storeStreamMode(mode);
        if ((mode === STREAM_MODE_WEBRTC) === (window.__SELKIES_STREAMING_MODE__ === STREAM_MODE_WEBRTC)) return;

        setTimeout(() => {
            window.location.reload();
        }, 2000)
    }
}

/**
 * Persists the mode and starts the matching core.
 * @param newMode `"webrtc"`, `"websockets"`, or `"webtransport"`.
 * @throws On any other mode.
 */
function switchStreamingMode(newMode: string): void {
    storeStreamMode(newMode);
    window.__SELKIES_STREAMING_MODE__ = newMode;
    switch (newMode) {
        case STREAM_MODE_WEBRTC:
            mode = webrtc();
            (mode as StreamingCore).initialize!();
            break;
        case STREAM_MODE_WEBSOCKETS:
        case STREAM_MODE_WEBTRANSPORT:
            mode = websockets(newMode === STREAM_MODE_WEBTRANSPORT);
            break;
        default:
            throw new Error(`Invalid client mode: ${newMode} received, aborting`);
    }
}

if (typeof window !== 'undefined') {
    window.addEventListener("message", handleMessage)
    window.selkiesCoreInitialize = function(): void {
        try {
            titleFromManifest();
            const streamingMode = determineStreamingMode();
            switchStreamingMode(streamingMode);
        } finally {
            window.__SELKIES_CORE_STARTED__ = true;
        }
    };
}

/**
 * Keeps what the client posts to the page for the dashboard, which loads
 * behind it, until that has mounted: the role, the server's settings and the
 * pipelines' state are each posted once a connection.
 */
function keepEarlyMessages(): void {
    const early = window.__SELKIES_EARLY__ = new Map<string, unknown>();
    const keep = (event: MessageEvent<unknown>): void => {
        if (window.__SELKIES_EARLY__ !== early) { window.removeEventListener('message', keep); return; }
        const data = event.origin === window.location.origin ? fields(event.data) : {};
        const type = stringOr(data.type);
        if (!type) return;
        // Each printed document is one of its own, and a pipeline's state comes in parts.
        const key = `${type} ${type === 'printDocument' ? stringOr(data.url) : ''}`;
        const before = type === 'pipelineStatusUpdate' ? fields(early.get(key)) : {};
        early.delete(key);
        early.set(key, { ...before, ...data });
    };
    window.addEventListener('message', keep);
}

/** Starts the client in the mode the server's status names, once it is here. */
async function startOnStatus(status: Promise<unknown>): Promise<void> {
    const named = stringOr(fields(await status).current_mode);
    if (named) window.__SELKIES_STREAMING_MODE__ = named;
    keepEarlyMessages();
    window.selkiesCoreInitialize!();
}

if (typeof window !== 'undefined') {
    if (!window.__SELKIES_DEFER_INITIALIZATION) window.selkiesCoreInitialize!();
    else if (window.__SELKIES_STATUS__) void startOnStatus(window.__SELKIES_STATUS__);
}
