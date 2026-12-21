/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Documents printed in the session, delivered as PDFs.
 *
 * The server announces each document that lands in its print spool. It is
 * fetched once, which takes it out of the spool, so an announcement that
 * comes again while its fetch is under way is the same document said twice
 * (a WebRTC path healing delivers what it held and the server tells the page
 * what is pending) and is dropped; one that comes after finds it taken. It is
 * handed to the dashboards
 * as a blob URL on the `printDocument` window message, and opened in the
 * browser's print dialog when automatic printing is on. A dashboard's
 * `printRequest` message prints one again.
 *
 * The dialog is reached through a frame showing the PDF, which a desktop
 * engine renders with a viewer that prints it. A phone or tablet browser
 * has no such viewer in a frame: WebKit rasterises the first page into an
 * image, Chrome for Android loads nothing, and neither throws, so printing
 * there would print a blank frame or nothing at all. On a touch-first client
 * the document is instead opened as a tab of its own, where the browser's
 * own PDF viewer prints and saves it. A new tab needs a user gesture, which
 * an announcement arriving over the socket has none of, so automatic printing
 * does nothing there and the dashboards raise a notice with an open link per
 * document, since their menus are closed while an application prints.
 * @module
 */
import { sessionAuthHeaders } from './session-token.ts';
import { isMobileClient } from './util.ts';
import { errorMessage } from './narrow.ts';

/** The blob URLs of the documents this page fetched, the only ones it prints. */
const fetchedDocuments = new Set<string>();

/**
 * Prints the PDF at `url`: on a desktop through a frame of no size, so the
 * document prints rather than the page around it, and the frame goes once
 * the dialog closes; on a touch-first client by opening it in a new tab,
 * which reaches the browser's own viewer only from within a user gesture.
 * @param url Blob URL of the PDF.
 */
export function printDocument(url: string): void {
    const prefix = `blob:${window.location.origin}/`;
    if (typeof url !== 'string' || !fetchedDocuments.has(url) || !url.startsWith(prefix)) {
        console.warn('Print request ignored: not a document this page fetched.');
        return;
    }
    // Rebuilt from this page's origin and the blob's identifier, so no other
    // address reaches a frame or a tab.
    const own = `${prefix}${encodeURIComponent(url.slice(prefix.length))}`;
    if (isMobileClient) {
        // A tab of its own, through a link: target _blank opens it without an opener.
        const link = document.createElement('a');
        link.href = own;
        link.target = '_blank';
        link.rel = 'noopener';
        link.click();
        return;
    }
    const frame = document.createElement('iframe');
    frame.style.cssText = 'position:fixed;right:0;bottom:0;width:0;height:0;border:0';
    frame.addEventListener('load', () => {
        const target = frame.contentWindow;
        if (!target) return;
        target.addEventListener('afterprint', () => frame.remove(), { once: true });
        try {
            target.focus();
            target.print();
        } catch (e) {
            frame.remove();
            const link = document.createElement('a');
            link.href = own;
            link.target = '_blank';
            link.rel = 'noopener';
            link.click();
        }
    });
    frame.src = own;
    document.body.appendChild(frame);
}

/** Options for a print jobs handler. */
export interface PrintJobsOptions {
  /** Whether an announced document is printed at once. */
  automatic: boolean;
}

/** A print jobs handler. */
export interface PrintJobs {
  announce: (name: string, sizeBytes: number) => Promise<void>;
  setAutomatic: (value: boolean) => void;
}

/**
 * Creates a print jobs handler.
 * @param options Whether printing is automatic.
 * @returns The handler.
 */
export function createPrintJobs({ automatic }: PrintJobsOptions): PrintJobs {
    let auto = !!automatic;
    const fetching = new Set<string>();
    return {
        /**
         * Fetches the document the server announced and hands it to the
         * dashboards, printing it when automatic printing is on and the
         * client is not touch-first, where no gesture backs the print.
         * @param name File name in the spool.
         * @param sizeBytes Its size, as announced.
         */
        async announce(name: string, sizeBytes: number): Promise<void> {
            if (fetching.has(name)) return;
            const url = new URL('api/print/' + encodeURIComponent(name), window.location.href).href;
            let blob: Blob;
            fetching.add(name);
            try {
                const response = await fetch(url, { headers: sessionAuthHeaders(), credentials: 'same-origin' });
                if (!response.ok) throw new Error(`HTTP ${response.status}`);
                blob = await response.blob();
            } catch (e) {
                console.warn(`Printed document ${name} (${sizeBytes} bytes) was not fetched: ${errorMessage(e)}`);
                return;
            } finally {
                fetching.delete(name);
            }
            const objectUrl = URL.createObjectURL(new Blob([blob], { type: 'application/pdf' }));
            fetchedDocuments.add(objectUrl);
            window.postMessage({ type: 'printDocument', name, size: blob.size, url: objectUrl }, window.location.origin);
            if (auto && !isMobileClient) printDocument(objectUrl);
        },
        setAutomatic(value: boolean): void {
            auto = !!value;
        },
    };
}
