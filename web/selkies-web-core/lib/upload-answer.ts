/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/**
 * What the upload route answers a POST (`crates/selkies/src/files/upload.rs`):
 * that the file is in place, that it is on its way to whom it is for, the guest
 * of a virtual machine, or why it was not taken. One on its way is asked for
 * until it is there, a request each time, as a proxy lets none go unanswered
 * for as long as a slow guest takes.
 * @module
 */
import { fields, stringOr } from './narrow.ts';

/** An answer of the route, or of a proxy before it; the status is 0 where none came. */
export interface UploadAnswer {
    /** The HTTP status. */
    status: number;
    /** The body. */
    body: string;
}

/** How often in a row a question about a delivery may stay without the server's answer, and how long until the next. */
const ASKED_AGAIN = 5;
const ASKED_AGAIN_MS = 2000;
/** The most of a reason that is shown. */
const REASON_CHARS = 300;

/**
 * The fields of an answer that is the server's own.
 * @param answer The answer.
 * @returns Them, none where a proxy answered with a page of its own.
 */
function said({ body }: UploadAnswer): Record<string, unknown> {
    try {
        return fields(JSON.parse(body));
    } catch {
        return {};
    }
}

/**
 * Why an upload was refused, for the user: the server's reason alone.
 * @param answer The refusal.
 * @returns The reason, or the status of an answer that gives none.
 */
export function refusalOf(answer: UploadAnswer): string {
    return stringOr(said(answer).message)?.slice(0, REASON_CHARS) || `the server answered ${answer.status}`;
}

/**
 * Sees an upload through from the answer to its last bytes.
 * @param answer That answer.
 * @param ask Asks the route about a delivery by its id.
 * @param onDelivering Told each time that the delivery goes on, and whether it waits for others before it.
 * @param pause How long to wait before a question that got no answer is asked again, in ms.
 * @throws The refusal, or that the server no longer answers.
 */
export async function seeThrough(answer: UploadAnswer, ask: (delivery: string) => Promise<UploadAnswer>, onDelivering: (waits: boolean) => void, pause: number = ASKED_AGAIN_MS): Promise<void> {
    let last = answer;
    let unanswered = 0;
    let delivery = '';
    for (;;) {
        const message = said(last);
        const next = last.status === 202 ? stringOr(message.delivery) : undefined;
        if (next) {
            delivery = next;
            unanswered = 0;
            onDelivering(message.waits === true);
        } else if (delivery && (last.status === 0 || last.status === 202 || (last.status >= 500 && !stringOr(message.message)))) {
            // The network, a proxy, or an incomplete answer: the delivery goes on without the page.
            if (++unanswered > ASKED_AGAIN) throw new Error('the server no longer says how the upload goes');
            await new Promise<void>((resolve) => { setTimeout(resolve, pause); });
        } else if (last.status === 202) {
            throw new Error('the server accepted the delivery without an id');
        } else if (last.status >= 200 && last.status < 300) {
            return;
        } else {
            throw new Error(refusalOf(last));
        }
        last = await ask(delivery);
    }
}
