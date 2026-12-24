/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a page of the client shows of its stream: video on either transport,
 * and its console's errors, with the bound every page call is held to.
 * @module
 */

import type { Browser, BrowserContext, Page } from '@playwright/test';

import { PAGE_CALL_TIMEOUT_S, sleep } from './env.ts';
import { reportStall } from './stall.ts';

/** A page call the engine never answered: what the driver repeats a suite once for. */
export class PageStalled extends Error {}

/**
 * `call`, failing with `PageStalled` past `seconds` (the suites' page-call
 * bound by default): `evaluate` and `close` wait on the engine with no
 * deadline of their own.
 * @param call The browser call.
 * @param what Who did not answer, for the message.
 * @param seconds The bound; 0 waits for ever.
 * @returns What the call returned.
 */
export async function within<T>(call: Promise<T>, what = 'the page', seconds = PAGE_CALL_TIMEOUT_S): Promise<T> {
    if (seconds <= 0) return call;
    let timer: NodeJS.Timeout | undefined;
    const stalled = new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
            const why = `${what} did not answer within ${seconds.toFixed(0)}s`;
            void reportStall(why).finally(() => { reject(new PageStalled(why)); });
        }, seconds * 1000);
    });
    try {
        return await Promise.race([call, stalled]);
    } finally {
        clearTimeout(timer);
    }
}

/** A video's size, and its audio track count on WebRTC (-1 when it has no stream). */
export interface VideoSize {
    w: number;
    h: number;
    audio?: number;
}

/**
 * The notice a page shows for a stream its browser cannot decode, or '' where
 * it shows none.
 */
const undecodable = (page: Page): Promise<string> => within(page.evaluate((): string => {
    const bar = document.getElementById('status-display');
    const text = bar && !bar.classList.contains('hidden') ? bar.textContent : '';
    return text.includes('cannot decode') ? text : '';
}));

/** What the WebSocket client's page holds of its stream. */
interface WsShown {
    chunks: number;
    /** The first canvas as wide as asked. */
    size: VideoSize | null;
    /** The sink that shows a decoded frame, or '' where every one is blank. */
    sink: string;
}

/**
 * Reads what the WebSocket client shows. Its layers lie over each other: a
 * `<video>`, the video worker's canvas, and the page's own, which it hides
 * once either of the others has a frame. Its own is drawn by the page and
 * transparent until then, while a black desktop is opaque.
 */
const wsShown = (page: Page, minWidth: number): Promise<WsShown> => within(page.evaluate((least: number): WsShown => {
    const wide = [...document.querySelectorAll('canvas')].find((c) => c.width >= least);
    const seen = <T extends HTMLElement>(id: string, kind: new () => T): T | null => {
        const el = document.getElementById(id);
        return el instanceof kind && getComputedStyle(el).display !== 'none' ? el : null;
    };
    const video = seen('videoStream', HTMLVideoElement);
    const own = seen('videoCanvas', HTMLCanvasElement);
    let sink = '';
    if (video && video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA && video.videoWidth > 0) sink = 'video';
    else if (!own && seen('videoWorkerCanvas', HTMLCanvasElement)) sink = 'worker canvas';
    else if (own && own.width > 0 && own.height > 0) {
        const probe = document.createElement('canvas');
        probe.width = probe.height = 16;
        const ctx = probe.getContext('2d', { willReadFrequently: true });
        ctx?.drawImage(own, 0, 0, 16, 16);
        if (ctx?.getImageData(0, 0, 16, 16).data.some((v, k) => k % 4 === 3 && v > 0)) sink = 'canvas';
    }
    return {
        chunks: Number(Reflect.get(window, 'videoChunksReceived')) || 0,
        size: wide ? { w: wide.width, h: wide.height } : null,
        sink,
    };
}, minWidth));

/**
 * Wait for WebSocket video: a stream-sized canvas, a received chunk, and a
 * decoded frame on the sink that shows it. The client sizes its canvas from
 * layout messages before any frame arrives, and receives a stream its browser
 * cannot decode as it does any other. On a timeout what the page holds is
 * printed, with the notice it shows for such a stream.
 * @param page The client.
 * @param timeoutS How long to wait.
 * @param minWidth The narrowest canvas that counts as the stream's, under a phone's page width for one.
 * @returns The canvas size, or null on a timeout or a page that stopped answering.
 */
export async function waitWsVideo(page: Page, timeoutS = 15, minWidth = 640): Promise<VideoSize | null> {
    const deadline = Date.now() + timeoutS * 1000;
    let last: (WsShown & { notice: string }) | null = null;
    while (Date.now() < deadline) {
        try {
            last = { ...await wsShown(page, minWidth), notice: await undecodable(page) };
            if (last.chunks > 0 && last.size && last.sink && !last.notice) return last.size;
        } catch (e) {
            if (!(e instanceof PageStalled)) throw e;
            process.stdout.write(`[ws-video] ${e.message}\n`);
            return null;
        }
        await sleep(500);
    }
    process.stdout.write(`[ws-video] no frame shown in ${timeoutS.toFixed(0)}s: ${JSON.stringify(last)}\n`);
    return null;
}

/**
 * What the page's `<video>` and peer connections report, for a stream that
 * never showed: element state and the inbound counters.
 * @param page The client.
 * @returns The report, or why it could not be read.
 */
export async function wrVideoState(page: Page): Promise<unknown> {
    try {
        return await within(page.evaluate(async () => {
            const v = document.querySelector('video');
            const stream = v?.srcObject instanceof MediaStream ? v.srcObject : null;
            const video = v ? {
                readyState: v.readyState, w: v.videoWidth, h: v.videoHeight, paused: v.paused,
                error: v.error ? v.error.code : null,
                tracks: stream ? stream.getTracks().map((t) => `${t.kind}:${t.readyState}${t.muted ? ':muted' : ''}`) : null,
            } : null;
            const tapped: unknown = Reflect.get(window, '__pcs');
            const pcs = [];
            for (const pc of Array.isArray(tapped) ? tapped : []) {
                if (!(pc instanceof RTCPeerConnection)) continue;
                const inbound: Record<string, unknown>[] = [];
                let statsError: string | undefined;
                try {
                    const stats = await pc.getStats();
                    const codecs = new Map<unknown, string>();
                    stats.forEach((r: Record<string, unknown>) => {
                        const text = (v: unknown): string => (typeof v === 'string' ? v : '');
                        if (r.type === 'codec') codecs.set(r.id, `${text(r.mimeType)} ${text(r.sdpFmtpLine)}`);
                    });
                    stats.forEach((r: Record<string, unknown>) => {
                        if (r.type !== 'inbound-rtp') return;
                        inbound.push({
                            kind: r.kind, packets: r.packetsReceived, bytes: r.bytesReceived, lost: r.packetsLost,
                            frames: r.framesReceived, decoded: r.framesDecoded, dropped: r.framesDropped,
                            keyframes: r.keyFramesDecoded, pli: r.pliCount, decoder: r.decoderImplementation,
                            codec: codecs.get(r.codecId) ?? r.codecId,
                        });
                    });
                } catch (e) { statsError = String(e); }
                pcs.push({ connection: pc.connectionState, ice: pc.iceConnectionState, signaling: pc.signalingState, inbound, statsError });
            }
            return { video, pcs };
        }));
    } catch (e) {
        return `unreadable: ${String(e)}`;
    }
}

/**
 * Wait for a decoding WebRTC `<video>` on a page that shows no notice of a
 * stream it cannot decode; on a timeout, that notice and what the page
 * received and decoded are printed, so a stream that never showed can be read
 * from the run's output.
 * @param page The client.
 * @param timeoutS How long to wait.
 * @returns The video's size and audio tracks, or null.
 */
export async function waitWrVideo(page: Page, timeoutS = 45): Promise<VideoSize | null> {
    const deadline = Date.now() + timeoutS * 1000;
    let notice = '';
    while (Date.now() < deadline) {
        try {
            const info = await within(page.evaluate((): VideoSize | null => {
                const v = document.querySelector('video');
                if (v && v.readyState >= 2 && v.videoWidth > 0) {
                    const stream = v.srcObject instanceof MediaStream ? v.srcObject : null;
                    return { w: v.videoWidth, h: v.videoHeight, audio: stream ? stream.getAudioTracks().length : -1 };
                }
                return null;
            }));
            notice = await undecodable(page);
            if (info && !notice) return info;
        } catch (e) {
            if (!(e instanceof PageStalled)) throw e;
            process.stdout.write(`[wr-video] ${e.message}\n`);
            return null;
        }
        await sleep(500);
    }
    process.stdout.write(`[wr-video] no frame shown in ${timeoutS.toFixed(0)}s: ${notice} ${JSON.stringify(await wrVideoState(page))}\n`);
    return null;
}

/**
 * The console errors and 404s that are not known noise: a failed resource
 * load, the client's own 409 transport probe, and the browser's manifest and
 * favicon probes.
 * @param errors The console errors seen.
 * @param notFound The URLs answered 404.
 * @returns The real ones of each.
 */
export function realConsole(errors: readonly string[], notFound: readonly string[] = []): { errors: string[]; notFound: string[] } {
    const benign = ['Failed to load resource', 'Unexpected server response:'];
    return {
        errors: errors.filter((e) => !benign.some((b) => e.includes(b))),
        notFound: notFound.filter((u) => !(u.endsWith('/manifest.json') || u.includes('favicon'))),
    };
}

/**
 * Close a browser or a persistent context, abandoning one that will not go:
 * the checks are done by the time anything closes, so a browser that does
 * not answer is left to the driver to reap.
 * @param closer The browser or context.
 * @param timeoutS How long it is given.
 * @returns Whether it closed on its own.
 */
export async function closeBrowser(closer: Browser | BrowserContext, timeoutS = 30): Promise<boolean> {
    try {
        await within(closer.close(), 'the browser', timeoutS);
        return true;
    } catch (e) {
        if (!(e instanceof PageStalled)) return true;
        process.stdout.write(`note: the browser did not close within ${timeoutS.toFixed(0)}s; abandoning it\n`);
        return false;
    }
}

declare global {
    interface Window {
        fps?: number;
    }
}

/**
 * The first non-zero fps the client reports.
 * @param page The client.
 * @param timeoutS How long to wait.
 * @returns The fps, or 0 when none came or the page stopped answering.
 */
export async function pageFps(page: Page, timeoutS = 10): Promise<number> {
    for (const until = Date.now() + timeoutS * 1000; Date.now() < until;) {
        try {
            const fps = await within(page.evaluate(() => window.fps ?? 0));
            if (fps > 0) return fps;
        } catch (e) {
            if (!(e instanceof PageStalled)) throw e;
            process.stdout.write(`[page-fps] ${e.message}\n`);
            return 0;
        }
        await sleep(500);
    }
    return 0;
}
