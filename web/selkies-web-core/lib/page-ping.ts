/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A page's round trip to the server, without a key frame.
 *
 * A still, damage-gated stream sends nothing, so a page cannot tell a quiet
 * server from a dead path. It posts `pagePing` to the core, which sends
 * `_sent,<n>` on the session's transport and answers with a `PagePong` once the
 * server's echo of it arrives. docs/components/web-client.md has the contract.
 *
 * The core keeps no deadline: only the asking page knows whether its own timer
 * ran late. A ping is outstanding until its echo arrives or its connection is
 * gone. Each core says so itself where it drops a connection, rather than wait
 * for a close event.
 * @module
 */

/**
 * How many pings may be outstanding. One asked past them is neither sent nor
 * answered, so a page that keeps asking a server that does not answer queues
 * a bounded number of messages, and those still tell it when the server
 * answers again.
 */
export const PINGS_MAX = 64;

/** What the core posts back for a `pagePing`. */
export interface PagePong {
    type: 'pagePong';
    /** The ping's `id`, as the page sent it. */
    id: unknown;
    /** The round trip in ms, from the ask to the echo. */
    rtt_ms?: number;
    /** Why there is none: no connection, or one that dropped first. */
    error?: 'closed';
}

/** The pings outstanding on a core's connection. */
export interface PagePings {
    /**
     * Sends a ping, or answers it `closed` where there is no connection.
     * @param id The page's own name for it.
     * @param source The window that asked; a sender that is no window gets no reply.
     * @param send Puts the ping on the wire under a number, false where there is no connection.
     */
    ask(id: unknown, source: MessageEventSource | null | undefined, send: (key: number) => boolean): void;
    /**
     * Answers the ping an echo came back for. The numbers are never reused, so
     * an echo of a connection that is gone answers nothing.
     * @param key The number the ping went out under.
     */
    answered(key: number): void;
    /** Answers every outstanding ping `closed`: the connection is gone. */
    closed(): void;
}

/**
 * Makes the pings of one core.
 * @returns The pings, none outstanding, all `closed` when the page unloads.
 */
export function createPagePings(): PagePings {
    const pings = new Map<number, { id: unknown; source: Window; at: number }>();
    let seq = 0;

    const reply = (source: Window, pong: PagePong): void => {
        try {
            source.postMessage(pong, window.location.origin);
        } catch (e) {
            // The asking window is gone.
        }
    };

    const closed = (): void => {
        for (const ping of pings.values()) reply(ping.source, { type: 'pagePong', id: ping.id, error: 'closed' });
        pings.clear();
    };
    window.addEventListener('pagehide', closed);

    return {
        ask(id, source, send): void {
            if (!source || !('parent' in source) || pings.size >= PINGS_MAX) return;
            seq += 1;
            const at = performance.now();
            if (send(seq)) pings.set(seq, { id, source, at });
            else reply(source, { type: 'pagePong', id, error: 'closed' });
        },
        answered(key): void {
            const ping = pings.get(key);
            if (!ping) return;
            pings.delete(key);
            reply(ping.source, { type: 'pagePong', id: ping.id, rtt_ms: Math.round(performance.now() - ping.at) });
        },
        closed,
    };
}
