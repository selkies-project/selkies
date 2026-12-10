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
 * cores are not built for an in-place hand-off. A host page that sets
 * `window.__SELKIES_DEFER_INITIALIZATION` starts the client itself through
 * `window.selkiesCoreInitialize()`; otherwise the client starts on load.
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

import { getStorageAppName } from "./lib/util.ts";
import { titleFromManifest } from "./lib/page-title.ts";
import webrtc from "./selkies-wr-core.ts";
import websockets from "./selkies-ws-core.ts";

/** The core a started transport exposes; only the WebRTC core needs `initialize`. */
interface StreamingCore {
    initialize?: () => void;
}

declare global {
    /** The page-injected runtime switches of the entry point. */
    interface Window {
        __SELKIES_STREAMING_MODE__?: string;
        __SELKIES_DEFER_INITIALIZATION?: boolean;
        selkiesCoreInitialize?: () => void;
    }
}

const STREAM_MODE_WEBRTC = "webrtc";
const STREAM_MODE_WEBSOCKETS = "websockets";

/** Origin plus pathname, the string the legacy key prefix was derived from. */
const urlForKey: string = window.location.origin + window.location.pathname;
const storageAppName: string = getStorageAppName();
const getPrefixedKey = (key: string): string => {return `${storageAppName}_${key}`}
/** Writes a key, degrading a full or unavailable store to a warning. */
const safeSetItem = (key: string, value: string): void => {
    try {
        localStorage.setItem(key, value);
    } catch (e) {
        console.warn(`Selkies: could not persist '${key}' to localStorage:`, e);
    }
};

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
                    if (val !== null) safeSetItem(newKey, val);
                }
            }
            console.log(`Migrated ${oldKeys.length} setting(s) from old storage prefix "${oldPrefix}" to "${newPrefix}".`);
        }
        safeSetItem(migratedFlagKey, '1');
    } catch (e) {
        console.warn('Storage key migration skipped due to error:', e);
    }
})();

let mode: StreamingCore | null | void = null;

/** The transport `value` names, if it names one. */
const transportNamed = (value: unknown): string | undefined =>
    [STREAM_MODE_WEBRTC, STREAM_MODE_WEBSOCKETS].find((m) => m === value);

/**
 * Resolves the transport to start: the injected runtime mode, else the last
 * session's persisted mode; WebSockets where neither names a transport.
 * @returns `"webrtc"` or `"websockets"`.
 */
function determineStreamingMode(): string {
    const runtimeMode = (typeof window !== 'undefined' && window.__SELKIES_STREAMING_MODE__) ? window.__SELKIES_STREAMING_MODE__ : undefined;
    const wanted = runtimeMode || localStorage.getItem(getPrefixedKey('stream_mode'));
    const finalMode = transportNamed(wanted) ?? STREAM_MODE_WEBSOCKETS;
    console.log(`Streaming mode determined to be: ${finalMode}`);
    return finalMode;
}

/**
 * Persists a dashboard's `{type: "mode", mode}` request and reloads the page.
 *
 * Only the two real transports are persisted: anything else would make every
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
        safeSetItem(getPrefixedKey('stream_mode'), mode);

        setTimeout(() => {
            window.location.reload();
        }, 2000)
    }
}

/**
 * Persists the mode and starts the matching core.
 * @param newMode `"webrtc"` or `"websockets"`.
 * @throws On any other mode.
 */
function switchStreamingMode(newMode: string): void {
    safeSetItem(getPrefixedKey('stream_mode'), newMode);
    switch (newMode) {
        case STREAM_MODE_WEBRTC:
            mode = webrtc();
            (mode as StreamingCore).initialize!();
            break;
        case STREAM_MODE_WEBSOCKETS:
            mode = websockets();
            break;
        default:
            throw new Error(`Invalid client mode: ${newMode} received, aborting`);
    }
}

if (typeof window !== 'undefined') {
    window.addEventListener("message", handleMessage)
    window.selkiesCoreInitialize = function(): void {
        titleFromManifest();
        const streamingMode = determineStreamingMode();
        switchStreamingMode(streamingMode);
    };
}

if (typeof window !== 'undefined' && !window.__SELKIES_DEFER_INITIALIZATION) {
    window.selkiesCoreInitialize!();
}
