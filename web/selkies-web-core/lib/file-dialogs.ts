/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session's file dialogs, answered from this page.
 *
 * Where the server answers the session's file dialogs from the browser
 * (`file_dialogs`), each arrives on the `file_dialog` message, the same over
 * both transports, with an `event`:
 *
 * - `ask`: an application's open or save dialog, handed to the dashboards as a
 *   `fileDialog` window message once the dashboard's prompt says it listens
 *   (`fileDialogReady`), so a dialog that arrives while the page loads waits
 *   for it. A page with no prompt to show, such as one without the dashboard,
 *   declines, and a dialog every controlling page declines is cancelled.
 *   A dashboard answers with `fileDialogAnswer` (`{id, action: 'open',
 *   files}`, `{id, action: 'save'}`, or `{id, action: 'cancel'}`), or names
 *   session files instead, as the file manager lists them (`session`: the
 *   paths an open takes, or the folder a save goes in, with its `name`).
 *   An open's files are uploaded into the dialog's private folder
 *   through the upload path, whose progress the dashboards show as any
 *   upload's, then named to the server, which hands them to the application.
 * - `saved`: the file a save wrote landed whole. Only the page that accepted
 *   the save takes it: into the file the dashboard picked with the browser's
 *   save picker where it answered with one (`handle`), else, or where writing
 *   there fails, as a download. A failed write or close aborts the writable
 *   before that fallback, releasing its pending changes where the browser can.
 * - `closed`: another page answered, the application gave up, or nobody
 *   answered in time; passed on as `fileDialogClosed` so the prompt goes.
 *
 * A session can have its applications ask without end. Once its user has said
 * no to `ENOUGH` dialogs in a row, `fileDialogLimits` (`{offered, refused}`)
 * has the dashboards offer an end to them: the answer `never` cancels the
 * dialog, and from then on this page declines each, which leaves it to another
 * controlling page. That holds until `fileDialogsAllow`, or until the page is
 * loaded anew.
 * @module
 */
import type { FileUploader } from './file-upload.ts';
import { errorMessage, isRecord } from './narrow.ts';
import { sessionAuthHeaders } from './session-token.ts';
import { distinctNames } from './util.ts';

/** An application's dialog, as a dashboard shows it. */
export interface FileDialogRequest {
    id: string;
    mode: 'open' | 'save';
    title: string;
    accept_label: string;
    multiple: boolean;
    directory: boolean;
    /** What the file input may accept: extensions and MIME types, empty for any file. */
    accept: string[];
    /** The file name a save proposes. */
    name: string;
}

/** The handler a core hands its `file_dialog` messages to. */
export interface FileDialogs {
    /** Takes one `file_dialog` message's payload. */
    receive: (message: unknown) => void;
}

/** After how many refusals in a row the user is offered an end to the dialogs. */
const ENOUGH = 2;

/** How many dialogs are declined at a time: a server that asks faster gets no answer. */
const MOST_DECLINES = 16;

/** The ids the server gives its dialogs, the only ones a route of theirs is built from. */
const DIALOG_ID = /^[0-9a-f]{32}$/;

/** A file the browser's save picker gave, as this module writes it. */
interface SaveTarget {
    createWritable: () => Promise<{ write: (data: Blob) => Promise<void>; close: () => Promise<void>; abort: () => Promise<void> }>;
}

/**
 * Whether a value is a file the browser's save picker gave.
 * @param value The answer's `handle`.
 * @returns Whether it is one.
 */
function isSaveTarget(value: unknown): value is SaveTarget {
    return isRecord(value) && typeof value.createWritable === 'function';
}

/** What a dashboard's answer may carry. */
interface Answer {
    id: string;
    action: 'open' | 'save' | 'cancel' | 'never';
    files?: File[];
    handle?: SaveTarget;
    /** Session files picked instead: the paths an open takes, or the folder a save goes in. */
    session?: string[] | string;
    /** The file name a save into the session takes. */
    name?: string;
}

/**
 * The relative paths picked files are uploaded and named under: each its path
 * in the picked folder for a folder pick, else its name, or one like it where
 * an earlier one has that.
 * @param files The picked files.
 * @returns A path for each.
 */
function pickedPaths(files: readonly File[]): string[] {
    // A folder's own names are apart as they are, "Makefile" and "makefile" too.
    if (files.every((file) => file.webkitRelativePath)) return files.map((file) => file.webkitRelativePath);
    return distinctNames(files.map((file) => file.name));
}

/**
 * Creates the handler and starts listening for the dashboards' answers.
 * @param hooks
 * @param hooks.uploader The core's uploader, whose upload path an open's files take.
 * @param hooks.canPrompt Whether this page has a dashboard to show a dialog:
 *   by default whether the dashboard mounted its root, or is still loading
 *   behind the core (`__SELKIES_EARLY__`); a dialog then waits for it.
 * @returns The handler.
 */
export function createFileDialogs({ uploader, canPrompt = () => document.getElementById('dashboard-root') !== null || window.__SELKIES_EARLY__ !== undefined }: {
    uploader: Pick<FileUploader, 'uploadFileObject'>;
    canPrompt?: () => boolean;
}): FileDialogs {
    /** The dialogs this page was asked, by id. */
    const asked = new Map<string, FileDialogRequest>();
    /** The saves this page accepted, whose file it takes, with the file picked for each, if any. */
    const accepted = new Map<string, SaveTarget | undefined>();
    /** Whether the dashboard's prompt listens. */
    let ready = false;
    /** How many dialogs in a row the user said no to. */
    let refusals = 0;
    /** Whether the user takes no more of them. */
    let refused = false;
    let declining = 0;

    const toDashboards = (body: Record<string, unknown>): void => window.postMessage(body, window.location.origin);
    const route = (id: string, leaf: string): string => `api/file-dialog/${encodeURIComponent(id)}/${leaf}`;

    async function post(id: string, body: Record<string, unknown>): Promise<void> {
        const response = await fetch(route(id, 'answer'), {
            method: 'POST',
            headers: sessionAuthHeaders({ 'Content-Type': 'application/json' }),
            credentials: 'same-origin',
            body: JSON.stringify(body),
        });
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
    }

    /** Says to the dashboards whether an end to the dialogs is offered, and whether it came. */
    const tellLimits = (): void => toDashboards({ type: 'fileDialogLimits', offered: refusals >= ENOUGH, refused });

    /**
     * Leaves a dialog to another controlling page.
     * @param id The dialog.
     */
    function decline(id: string): void {
        if (declining >= MOST_DECLINES) return;
        declining++;
        post(id, { action: 'decline' }).catch(() => {}).finally(() => { declining--; });
    }

    /**
     * Counts an answer, and ends the dialogs where it says so, those that wait too.
     * @param action The answer.
     */
    function count(action: Answer['action']): void {
        refusals = action === 'open' || action === 'save' ? 0 : refusals + 1;
        if (action === 'never') {
            refused = true;
            for (const id of asked.keys()) {
                decline(id);
                toDashboards({ type: 'fileDialogClosed', id });
            }
            asked.clear();
        }
        tellLimits();
    }

    /**
     * Answers a dialog as a dashboard asked; a failure cancels it, so the
     * application is never left waiting on this page.
     * @param answer The dashboard's answer.
     */
    async function answer({ id, action, files, handle, session, name }: Answer): Promise<void> {
        const request = asked.get(id);
        if (!request) return;
        asked.delete(id);
        count(action);
        try {
            if (action === 'open' && request.mode === 'open' && Array.isArray(session) && session.length > 0) {
                await post(id, { action: 'open', session });
            } else if (action === 'save' && request.mode === 'save' && typeof session === 'string' && name) {
                await post(id, { action: 'save', session, name });
            } else if (action === 'open' && request.mode === 'open' && files && files.length > 0) {
                const picked = request.multiple || request.directory ? files : files.slice(0, 1);
                const sent = pickedPaths(picked);
                for (const [i, file] of picked.entries()) {
                    await uploader.uploadFileObject(file, sent[i], route(id, 'upload'));
                }
                const paths = request.directory ? [...new Set(sent.map((path) => path.split('/')[0]))] : sent;
                await post(id, { action: 'open', paths });
            } else if (action === 'save' && request.mode === 'save') {
                accepted.set(id, handle);
                await post(id, { action: 'save' });
            } else {
                await post(id, { action: 'cancel' });
            }
        } catch (e) {
            accepted.delete(id);
            console.warn(`File dialog ${id} was not answered: ${errorMessage(e)}`);
            post(id, { action: 'cancel' }).catch(() => {});
        }
    }

    /**
     * Takes the file a save of this page's wrote, as a download.
     * @param id The dialog.
     * @param name The file's name.
     */
    async function download(id: string, name: string): Promise<void> {
        if (!accepted.has(id)) return;
        const target = accepted.get(id);
        accepted.delete(id);
        try {
            const response = await fetch(route(id, 'file'), { headers: sessionAuthHeaders(), credentials: 'same-origin' });
            if (!response.ok) throw new Error(`HTTP ${response.status}`);
            const blob = await response.blob();
            if (target) {
                try {
                    const writable = await target.createWritable();
                    try {
                        await writable.write(blob);
                        await writable.close();
                    } catch (error) {
                        await writable.abort().catch(() => {});
                        throw error;
                    }
                    return;
                } catch (e) {
                    console.warn(`The file picked for ${name} was not written, so it comes down instead: ${errorMessage(e)}`);
                }
            }
            const url = URL.createObjectURL(blob);
            const link = document.createElement('a');
            link.href = url;
            link.download = name;
            link.click();
            setTimeout(() => URL.revokeObjectURL(url), 60000);
        } catch (e) {
            console.warn(`The file saved as ${name} was not taken: ${errorMessage(e)}`);
        }
    }

    /** Takes the dashboards' readiness and answers, from this page's own origin alone. */
    const onMessage = (event: MessageEvent): void => {
        if (event.origin !== window.location.origin) return;
        if (!isRecord(event.data)) return;
        if (event.data.type === 'fileDialogReady') {
            ready = true;
            tellLimits();
            for (const request of asked.values()) toDashboards({ type: 'fileDialog', request });
            return;
        }
        if (event.data.type === 'fileDialogsAllow') {
            refusals = 0;
            refused = false;
            tellLimits();
            return;
        }
        if (event.data.type !== 'fileDialogAnswer') return;
        const { id, action, files, handle, session, name } = event.data;
        if (typeof id !== 'string' || !DIALOG_ID.test(id) || (action !== 'open' && action !== 'save' && action !== 'cancel' && action !== 'never')) return;
        const picked = Array.isArray(files) ? files.filter((f): f is File => f instanceof File) : undefined;
        const inSession = Array.isArray(session) ? session.filter((p): p is string => typeof p === 'string') : session;
        void answer({
            id, action, files: picked, handle: isSaveTarget(handle) ? handle : undefined,
            session: typeof inSession === 'string' || Array.isArray(inSession) ? inSession : undefined,
            name: typeof name === 'string' ? name : undefined,
        });
    };
    window.addEventListener('message', onMessage);

    return {
        receive(message: unknown): void {
            if (!isRecord(message) || typeof message.id !== 'string' || !DIALOG_ID.test(message.id)) return;
            const { id } = message;
            if (message.event === 'ask' && (message.mode === 'open' || message.mode === 'save')) {
                const request: FileDialogRequest = {
                    id,
                    mode: message.mode,
                    title: typeof message.title === 'string' ? message.title : '',
                    accept_label: typeof message.accept_label === 'string' ? message.accept_label : '',
                    multiple: message.multiple === true,
                    directory: message.directory === true,
                    accept: Array.isArray(message.accept) ? message.accept.filter((a): a is string => typeof a === 'string') : [],
                    name: typeof message.name === 'string' ? message.name : '',
                };
                if (asked.has(id)) return;
                if (refused || !canPrompt()) {
                    decline(id);
                    return;
                }
                asked.set(id, request);
                if (ready) toDashboards({ type: 'fileDialog', request });
            } else if (message.event === 'closed') {
                asked.delete(id);
                toDashboards({ type: 'fileDialogClosed', id });
            } else if (message.event === 'saved' && typeof message.name === 'string') {
                void download(id, message.name);
            }
        },
    };
}
