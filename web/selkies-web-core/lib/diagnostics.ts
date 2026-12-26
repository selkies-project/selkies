/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Client-side diagnostics collector and redactor for bug reports.
 *
 * Reuses the page's existing `window.stream_info`, `window.stream_client`,
 * `window.stream_stats`, decoder probe results (`decoderDiagnostics`), and the
 * active core's `selkiesCollectTransportDiagnostics` hook, merges them with the
 * server's `GET /api/diagnostics` snapshot, and retains a small ring buffer of
 * recent `console.warn` / `console.error` messages. No second per-frame
 * recorder is kept. Credentials, tokens, and TURN/STUN URIs are scrubbed by
 * default before the bundle is shown to the user.
 * @module
 */

import { sessionAuthHeaders } from './session-token.ts';
import { decoderDiagnostics, getRoutePrefix } from './util.ts';

/** Maximum number of recent console warnings/errors retained. */
const MAX_CONSOLE_ISSUES = 50;
/** Maximum number of recent `stream_stats` samples included in the bundle. */
const MAX_STATS_SAMPLES = 30;
/** Maximum length of a single captured console message. */
const MAX_MESSAGE_CHARS = 512;

/** How long the server's half may take, in milliseconds; past it the bundle goes without. */
const SERVER_TIMEOUT_MS = 10000;

/** One captured browser console warning, error, or uncaught failure. */
export interface ConsoleIssue {
    level: 'warn' | 'error';
    at: string;
    message: string;
}

/** Combined server + client diagnostics bundle. */
export interface DiagnosticsBundle {
    generated_at: string;
    server: unknown;
    transport_client: Record<string, unknown> | null;
    browser: {
        user_agent: string;
        platform: string;
        device_pixel_ratio: number;
        viewport: { width: number; height: number };
        decoders: ReturnType<typeof decoderDiagnostics>;
        stream_info: unknown;
        stream_client: unknown;
        stream_stats_latest: unknown;
        stream_stats_samples: unknown[];
        console_issues: ConsoleIssue[];
    };
}

const consoleIssues: ConsoleIssue[] = [];
let consoleHookInstalled = false;

/**
 * Redacts tokens, passwords, URL userinfo, Authorization values, and TURN/STUN
 * server addresses from free-form text before it enters a diagnostics bundle.
 * @param text Raw text to scrub.
 * @returns Redacted text.
 */
export function redactDiagnosticText(text: string): string {
    return text
        .replace(/:\/\/[^/\s@"'`,;]+@/g, '://[redacted]@')
        .replace(/\b(turns?:)[^\s"'`,;]+/gi, '$1[redacted]')
        .replace(/\b(stuns?:)[^\s"'`,;]+/gi, '$1[redacted]')
        .replace(/\b(Bearer|Basic)\s+[^\s"'`,;]+/gi, '$1 [redacted]')
        .replace(/\b(token|password|passwd|secret|api_key|apikey)=([^\s&"'`,;]+)/gi, '$1=[redacted]');
}

/** Formats one console argument into a short safe string. */
function formatArg(arg: unknown): string {
    if (arg instanceof Error) {
        return arg.message ? `${arg.name}: ${arg.message}` : arg.name;
    }
    if (typeof arg === 'string') return arg;
    if (typeof arg === 'number' || typeof arg === 'boolean' || arg === null || arg === undefined) {
        return String(arg);
    }
    try {
        return JSON.stringify(arg);
    } catch {
        return '[unserializable]';
    }
}

/** Appends one scrubbed issue into the bounded console ring buffer. */
function recordConsoleIssue(level: 'warn' | 'error', args: unknown[]): void {
    const joined = redactDiagnosticText(args.map(formatArg).join(' '));
    const message = joined.length > MAX_MESSAGE_CHARS ? `${joined.slice(0, MAX_MESSAGE_CHARS)}…` : joined;
    if (consoleIssues.length >= MAX_CONSOLE_ISSUES) {
        consoleIssues.shift();
    }
    consoleIssues.push({ level, at: new Date().toISOString(), message });
}

/**
 * Installs an idempotent hook around `console.warn` / `console.error` and
 * `window` error events to capture recent browser warnings and errors for bug
 * reports. Safe to call from both cores.
 */
export function installConsoleDiagnostics(): void {
    if (consoleHookInstalled) return;
    consoleHookInstalled = true;
    const origWarn = console.warn.bind(console);
    const origError = console.error.bind(console);
    console.warn = (...args: unknown[]): void => {
        recordConsoleIssue('warn', args);
        origWarn(...args);
    };
    console.error = (...args: unknown[]): void => {
        recordConsoleIssue('error', args);
        origError(...args);
    };
    if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
        window.addEventListener('error', (ev: ErrorEvent) => {
            recordConsoleIssue('error', [ev.message || 'window error']);
        });
        window.addEventListener('unhandledrejection', (ev: PromiseRejectionEvent) => {
            recordConsoleIssue('error', ['unhandledrejection:', ev.reason]);
        });
    }
}

/**
 * Returns a copy of the recent captured browser console warnings and errors.
 * @returns Captured issues, oldest first.
 */
export function getRecentConsoleIssues(): ConsoleIssue[] {
    return consoleIssues.map((entry) => ({ ...entry }));
}

/** Clears captured console issues (for unit tests). */
export function clearConsoleDiagnosticsForTest(): void {
    consoleIssues.length = 0;
}

/**
 * Collects the combined server + browser + transport diagnostics bundle for a
 * controller/owner bug report.
 * @param options Optional fetch override for tests.
 * @returns The assembled, redacted diagnostics bundle.
 */
export async function collectDiagnosticsBundle(options?: {
    fetchFn?: (input: string, init?: RequestInit) => Promise<Response>;
}): Promise<DiagnosticsBundle> {
    const doFetch = options?.fetchFn ?? (typeof fetch === 'function' ? fetch.bind(globalThis) : null);
    let server: unknown = null;
    if (doFetch) {
        const prefix = typeof window !== 'undefined' ? getRoutePrefix() : '';
        const url = `${prefix}/api/diagnostics`;
        try {
            const headers: Record<string, string> = { Accept: 'application/json', ...sessionAuthHeaders() };
            const signal = typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(SERVER_TIMEOUT_MS) : undefined;
            const res = await doFetch(url, { method: 'GET', headers, credentials: 'same-origin', signal });
            if (res.ok) {
                server = await res.json();
            } else {
                server = { error: `HTTP ${res.status}` };
            }
        } catch (err) {
            server = { error: redactDiagnosticText(formatArg(err)) };
        }
    }

    let transportClient: Record<string, unknown> | null = null;
    if (typeof window !== 'undefined' && typeof window.selkiesCollectTransportDiagnostics === 'function') {
        try {
            transportClient = await window.selkiesCollectTransportDiagnostics();
        } catch (err) {
            transportClient = { error: redactDiagnosticText(formatArg(err)) };
        }
    }

    const nav = typeof navigator !== 'undefined' ? navigator : null;
    const win = typeof window !== 'undefined' ? window : null;
    const history = win?.stream_stats?.history ?? [];

    return {
        generated_at: new Date().toISOString(),
        server,
        transport_client: transportClient,
        browser: {
            user_agent: nav?.userAgent ?? '',
            platform: nav?.platform ?? '',
            device_pixel_ratio: win?.devicePixelRatio ?? 1,
            viewport: {
                width: win?.innerWidth ?? 0,
                height: win?.innerHeight ?? 0,
            },
            decoders: decoderDiagnostics(),
            stream_info: win?.stream_info ?? null,
            stream_client: win?.stream_client ?? null,
            stream_stats_latest: win?.stream_stats?.latest ?? null,
            stream_stats_samples: history.slice(-MAX_STATS_SAMPLES),
            console_issues: getRecentConsoleIssues(),
        },
    };
}

/**
 * Serializes a diagnostics bundle as indented JSON ready for preview, copy, or
 * download.
 * @param bundle Bundle returned by `collectDiagnosticsBundle`.
 * @returns Pretty-printed JSON string.
 */
export function formatDiagnosticsBundle(bundle: DiagnosticsBundle): string {
    return JSON.stringify(bundle, null, 2);
}
