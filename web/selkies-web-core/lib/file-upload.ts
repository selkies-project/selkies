/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * File uploads, shared by both transports.
 *
 * No upload rides the session's own WebSocket or data channel, which it could
 * stall or kill. A file is HTTP POSTs to `/api/upload`, which the server holds
 * to the uplink's pace, so that input and acknowledgments do not wait behind
 * it. Where the server could not, its answer offers credit, and from then on a
 * file of `UPLOAD_CREDIT_BYTES` or more goes over a WebSocket of its own to the
 * same route, sent on that (`lib/upload-credit.ts`). Behind a proxy it never can,
 * so the page asks before its first such file. A smaller one is over before a
 * queue matters, and a page whose socket does not open goes on posting.
 *
 * The POST's destination path rides URL-encoded in the `X-Upload-Path`
 * header, the secure-mode session token as a Bearer header, and progress is
 * reported to the dashboards as `{type: 'fileUpload'}` window messages with
 * the statuses `start`, `progress`, `delivering`, `end`, `error`, and `warning`.
 * `delivering` says that the server has all of the file and hands it on, to the
 * guest of a virtual machine (`lib/upload-answer.ts`), or with `waits` that
 * others go before it; it can come repeatedly.
 *
 * Posted files at or under `UPLOAD_CHUNK_BYTES` go up as one plain POST (the whole
 * Blob, no extra headers, the shape every server accepts). Larger files are
 * sliced with `Blob.slice`, never read into memory, into sequential POSTs of
 * at most `UPLOAD_CHUNK_BYTES` so no single request body exceeds a fronting
 * proxy's per-request cap (Cloudflare rejects bodies over 100 MB). Each slice
 * carries the same `X-Upload-Path` plus `X-Upload-Id` (an opaque per-file
 * transfer id), `X-Upload-Offset` (the slice's absolute byte offset),
 * `X-Upload-Total` (the final file size in bytes), and, on the last slice,
 * `X-Upload-Final: 1`. The server appends slices to a `.part` file and
 * atomically renames it into place on the final one. Progress is cumulative
 * across slices, so the dashboards render one smooth bar per file.
 *
 * One upload operation (a file-picker set or a dropped tree) runs at a time:
 * sequential uploads keep server-side writes ordered and the progress UI
 * coherent.
 * @module
 */
import UploadWorker from '../upload-worker.ts?worker&inline';
import { sessionAuthHeaders, withSessionToken } from './session-token.ts';
import { seeThrough, type UploadAnswer } from './upload-answer.ts';
import type { CreditReport, CreditUpload } from './upload-credit.ts';
import { randomId } from './util.ts';
import { elementByTag, isTag, messageOf } from './narrow.ts';

const UPLOAD_CHUNK_BYTES = 64 * 1024 * 1024;
/** The upload route, the only one that takes an upload on credit. */
const UPLOAD_ENDPOINT = 'api/upload';
/** The smallest file sent on credit: the server's `TRANSFER_MIN_GAUGED_BYTES`. */
const UPLOAD_CREDIT_BYTES = 4 * 1024 * 1024;
/** How long a question about a delivery may take, which the server answers well before. */
const ASK_TIMEOUT_MS = 60000;
/** How long the question whether to send on credit may take. */
const CREDIT_TIMEOUT_MS = 5000;
/** How long an upload's worker and socket wait for a next file. */
const WORKER_IDLE_MS = 5000;

/** The upload handlers a core wires to its page. */
export interface FileUploader {
  /** Uploads one file to the given destination path, reporting progress; `endpoint` is `api/upload` unless another route takes the upload route's shapes. */
  uploadFileObject: (file: File, pathToSend: string, endpoint?: string) => Promise<void>;
  /** Opens the hidden file picker; a `requestFileUpload` event whose `detail.directory` names a directory under the file-manager root sends the picked files there rather than to the root. */
  handleRequestFileUpload: (event?: CustomEvent) => void;
  /** Uploads the picker's files sequentially; one that fails is reported and the rest still go. */
  handleFileInputChange: (event: Event) => Promise<void>;
  /** Sets the drop effect. */
  handleDragOver: (ev: DragEvent) => void;
  /** Uploads dropped files and directory trees sequentially. */
  handleDrop: (ev: DragEvent) => Promise<void>;
  /** Whether a file is on its way up. */
  busy: () => boolean;
  /** Ends an upload on credit with the page, whose worker a browser that holds the page would let run on. */
  leave: () => void;
}

/** Options for a file uploader. */
export interface FileUploaderOptions {
  /** Per-core gate; a shared or viewer session returns `false` and every entry point refuses. */
  canUpload?: () => boolean;
}

/** Whether a dropped entry is a file, which the entry says of itself. */
const isFileEntry = (entry: FileSystemEntry): entry is FileSystemFileEntry => entry.isFile;

/** Whether a dropped entry is a directory, which the entry says of itself. */
const isDirectoryEntry = (entry: FileSystemEntry): entry is FileSystemDirectoryEntry => entry.isDirectory;

/**
 * Creates the upload handlers a core wires to its page.
 * @param options Per-core gate.
 * @returns The upload handlers.
 */
export function createFileUploader({ canUpload = () => true }: FileUploaderOptions = {}): FileUploader {
    let operationInFlight = false;
    /** The files on their way up, a file dialog's among them, which is no operation of its own. */
    let sending = 0;
    /** Whether a file goes on credit: once the server offers it, until a socket or its worker is refused. */
    let creditOffered = false;
    /** The page's question whether to send its first larger file so, until it goes unanswered. */
    let asked: Promise<void> | null = null;
    /** The worker the last upload on credit ran in, kept a moment for the next. */
    let worker: Worker | null = null;
    let idle = 0;
    // Where the picker's files go, relative to the file-manager root: set by
    // the request that opened the picker, so a dashboard browsing a folder can
    // upload into it, and taken by the one change it opened the picker for, so
    // no later upload inherits it. The server confines the path either way.
    let pickerDirectory = '';

    function post(payload: Record<string, unknown>): void {
        window.postMessage({ type: 'fileUpload', payload }, window.location.origin);
    }

    function beginOperation(): boolean {
        if (operationInFlight) {
            console.warn("Simultaneous uploading of files with distinct upload operations is not supported yet");
            post({ status: 'warning', fileName: '_N/A_', message: "Please let the ongoing upload complete." });
            return false;
        }
        operationInFlight = true;
        return true;
    }

    /** Ends the worker and the socket it holds, and with them the file they were at. */
    function leave(): void {
        clearTimeout(idle);
        worker?.terminate();
        worker = null;
    }

    /**
     * One POST of a File or Blob slice. Resolves with the answer and rejects
     * where none came; upload progress is relayed to `onProgress` raw so the
     * caller can accumulate across slices.
     * @param url The upload endpoint.
     * @param pathToSend Destination path.
     * @param body The bytes.
     * @param extraHeaders Slice headers, if any.
     * @param onProgress Upload progress listener.
     * @returns The answer.
     */
    function postUploadBody(url: string, pathToSend: string, body: Blob, extraHeaders: Record<string, string> | null, onProgress: (e: ProgressEvent) => void): Promise<UploadAnswer> {
        return new Promise<UploadAnswer>((resolve, reject) => {
            const xhr = new XMLHttpRequest();
            xhr.open('POST', url, true);
            xhr.withCredentials = true;
            xhr.setRequestHeader('Content-Type', 'application/octet-stream');
            xhr.setRequestHeader('X-Upload-Path', encodeURIComponent(pathToSend));
            for (const [name, value] of Object.entries(sessionAuthHeaders(extraHeaders || undefined))) {
                xhr.setRequestHeader(name, value);
            }
            xhr.upload.onprogress = onProgress;
            xhr.onload = (): void => {
                if (xhr.status >= 200 && xhr.status < 300 && xhr.getResponseHeader('X-Upload-Credit')) creditOffered = true;
                resolve({ status: xhr.status, body: xhr.responseText });
            };
            xhr.onerror = (): void => {
                reject(new Error(`network error uploading ${pathToSend}`));
            };
            xhr.send(body);
        });
    }

    /**
     * Asks how a delivery goes.
     * @param url The upload endpoint.
     * @param delivery The delivery's id.
     * @returns The answer.
     */
    async function askDelivery(url: string, delivery: string): Promise<UploadAnswer> {
        try {
            const signal = typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(ASK_TIMEOUT_MS) : undefined;
            const answer = await fetch(url, {
                method: 'POST', credentials: 'include', cache: 'no-store', signal,
                headers: sessionAuthHeaders({ 'X-Upload-Delivery': delivery }),
            });
            return { status: answer.status, body: await answer.text() };
        } catch {
            return { status: 0, body: '' };
        }
    }

    /**
     * Asks the server once, on the path an upload takes, whether to send the
     * larger ones on credit from the first on: it is where a proxy is in
     * front, whose connection is all the server could hold. A server that
     * does not know the question refuses it, and the file is posted.
     * @returns Once it answered, or took too long.
     */
    function askCredit(): Promise<void> {
        return (asked ??= ask());
    }

    async function ask(): Promise<void> {
        try {
            const signal = typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(CREDIT_TIMEOUT_MS) : undefined;
            const answer = await fetch(new URL(UPLOAD_ENDPOINT, window.location.href).href, {
                method: 'POST', credentials: 'include', cache: 'no-store', signal,
                headers: sessionAuthHeaders({ 'X-Upload-Ask': 'credit' }),
            });
            if (answer.ok && answer.headers.get('X-Upload-Credit')) creditOffered = true;
        } catch {
            // This file is posted, and the next one asks again.
            asked = null;
        }
    }

    /**
     * Sends one file on the server's credit.
     * @param pathToSend Destination path.
     * @param file The file.
     * @param onProgress Receives the bytes the server has.
     * @param onDelivering Told that the server hands the file on, and whether it waits for others.
     * @returns Whether it was sent; `false` where no socket opened, with nothing sent.
     * @throws The upload failure.
     */
    function uploadOnCredit(pathToSend: string, file: File, onProgress: (arrived: number) => void, onDelivering: (waits: boolean) => void): Promise<boolean> {
        clearTimeout(idle);
        const running = worker ??= new UploadWorker();
        /** Lets go of the worker, and with it the socket: now, or once no upload follows. */
        const release = (after = 0): void => {
            idle = window.setTimeout((): void => {
                running.terminate();
                if (worker === running) worker = null;
            }, after);
        };
        return new Promise<boolean>((resolve, reject) => {
            running.onmessage = ({ data }: MessageEvent<CreditReport>): void => {
                if (data.type === 'progress') {
                    onProgress(data.arrived);
                    return;
                }
                if (data.type === 'delivering') {
                    onDelivering(data.waits);
                    return;
                }
                release(WORKER_IDLE_MS);
                if (data.type === 'error') reject(new Error(data.message));
                else resolve(data.type === 'done');
            };
            // Only a worker that never ran: what fails in the upload is reported.
            running.onerror = (): void => {
                release();
                resolve(false);
            };
            const url = new URL(withSessionToken(UPLOAD_ENDPOINT), window.location.href);
            url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
            const upload: CreditUpload = { url: url.href, path: pathToSend, file };
            running.postMessage(upload);
        });
    }

    /**
     * Uploads one file, on credit or as one POST or slices by size, reporting
     * `start`, cumulative `progress`, `delivering`, and `end` or `error`.
     * @param file The file.
     * @param pathToSend Destination path.
     * @param endpoint The route taking the upload.
     * @throws The upload failure, after reporting it.
     */
    async function uploadFileObject(file: File, pathToSend: string, endpoint = UPLOAD_ENDPOINT): Promise<void> {
        post({ status: 'start', fileName: pathToSend, fileSize: file.size });
        const report = (status: string, extra?: Record<string, unknown>): void =>
            post({ status, fileName: pathToSend, fileSize: file.size, ...extra });
        const percentOf = (sentBytes: number): number => (file.size > 0)
            ? Math.min(100, Math.round((sentBytes / file.size) * 100)) : 0;
        const delivering = (waits: boolean): void => report('delivering', { waits });
        sending++;
        try {
            const url = new URL(endpoint, window.location.href).href;
            const larger = endpoint === UPLOAD_ENDPOINT && file.size >= UPLOAD_CREDIT_BYTES;
            if (larger) await askCredit();
            if (creditOffered && larger) {
                creditOffered = await uploadOnCredit(pathToSend, file, (arrived) => {
                    report('progress', { progress: percentOf(arrived) });
                }, delivering);
                if (creditOffered) {
                    report('progress', { progress: 100 });
                    report('end');
                    return;
                }
            }
            const ask = (delivery: string): Promise<UploadAnswer> => askDelivery(url, delivery);
            if (file.size <= UPLOAD_CHUNK_BYTES) {
                const answer = await postUploadBody(url, pathToSend, file, null, (e) => {
                    const progress = (e.lengthComputable && file.size > 0)
                        ? Math.min(100, Math.round((e.loaded / e.total) * 100)) : 0;
                    report('progress', { progress });
                });
                await seeThrough(answer, ask, delivering);
            } else {
                const transferId = randomId();
                for (let offset = 0; offset < file.size;) {
                    const end = Math.min(offset + UPLOAD_CHUNK_BYTES, file.size);
                    const headers: Record<string, string> = {
                        'X-Upload-Id': transferId,
                        'X-Upload-Offset': String(offset),
                        'X-Upload-Total': String(file.size),
                    };
                    if (end >= file.size) headers['X-Upload-Final'] = '1';
                    const sentBefore = offset;
                    const answer = await postUploadBody(url, pathToSend, file.slice(offset, end), headers, (e) => {
                        if (!e.lengthComputable) return;
                        report('progress', { progress: percentOf(sentBefore + e.loaded) });
                    });
                    await seeThrough(answer, ask, delivering);
                    offset = end;
                    report('progress', { progress: percentOf(offset) });
                }
            }
            report('progress', { progress: 100 });
            report('end');
        } catch (error) {
            const msg = messageOf(error) || `error during upload of ${pathToSend}: ${String(error)}`;
            report('error', { message: msg });
            throw error;
        } finally {
            sending--;
        }
    }

    function getFileFromEntry(fileEntry: FileSystemFileEntry): Promise<File> {
        return new Promise<File>((resolve, reject) => fileEntry.file(resolve, reject));
    }

    /**
     * Uploads a dropped file or, recursively, a dropped directory. The
     * entry's `fullPath` preserves a dropped directory's internal structure;
     * the fallback rebuilds it from the recursion for browsers without one.
     * @param entry The dropped entry.
     * @param basePathFallback Parent path when `fullPath` is absent.
     */
    async function handleDroppedEntry(entry: FileSystemEntry, basePathFallback = ""): Promise<void> {
        let pathToSend: string;
        if (entry.fullPath && typeof entry.fullPath === 'string' && entry.fullPath !== entry.name &&
            (entry.fullPath.includes('/') || entry.fullPath.includes('\\'))) {
            pathToSend = entry.fullPath;
            if (pathToSend.startsWith('/')) {
                pathToSend = pathToSend.substring(1);
            }
        } else {
            pathToSend = basePathFallback ? `${basePathFallback}/${entry.name}` : entry.name;
        }

        if (isFileEntry(entry)) {
            let file: File;
            try {
                file = await getFileFromEntry(entry);
            } catch (err) {
                console.error(`Error reading ${pathToSend}: ${String(err)}`);
                post({ status: 'error', fileName: pathToSend, message: messageOf(err) || String(err) });
                return;
            }
            try {
                await uploadFileObject(file, pathToSend);
            } catch (err) {
                // Reported already; the rest still go.
                console.error(`Error uploading ${pathToSend}: ${messageOf(err) || String(err)}`);
            }
        } else if (isDirectoryEntry(entry)) {
            const dirReader = entry.createReader();
            let entries: FileSystemEntry[];
            do {
                entries = await new Promise<FileSystemEntry[]>((resolve, reject) => dirReader.readEntries(resolve, reject));
                for (const subEntry of entries) {
                    await handleDroppedEntry(subEntry, pathToSend);
                }
            } while (entries.length > 0);
        }
    }

    function handleRequestFileUpload(event?: CustomEvent): void {
        if (!canUpload()) {
            console.log("File upload blocked (shared/viewer session).");
            return;
        }
        void askCredit();
        const detail = (event as CustomEvent<Record<string, unknown>> | undefined)?.detail as { directory?: unknown } | undefined;
        const directory = detail?.directory;
        pickerDirectory = typeof directory === 'string' ? directory.split('/').filter(Boolean).join('/') : '';
        const hiddenInput = elementByTag('globalFileInput', 'input');
        if (!hiddenInput) {
            console.error("Global file input not found!");
            return;
        }
        hiddenInput.click();
    }

    async function handleFileInputChange(event: Event): Promise<void> {
        const target = event.target;
        if (!isTag(target, 'input')) return;
        const files = target.files;
        const directory = pickerDirectory;
        pickerDirectory = '';
        if (!canUpload() || !files || files.length === 0) {
            target.value = '';
            return;
        }
        if (!beginOperation()) {
            target.value = '';
            return;
        }
        console.log(`File input changed, processing ${files.length} files sequentially.`);
        try {
            for (let i = 0; i < files.length; i++) {
                const file = files[i];
                const pathToSend = directory ? `${directory}/${file.name}` : file.name;
                try {
                    await uploadFileObject(file, pathToSend);
                } catch (error) {
                    console.error(`Error uploading ${pathToSend}: ${messageOf(error) || String(error)}`);
                }
            }
        } finally {
            target.value = '';
            operationInFlight = false;
        }
    }

    function handleDragOver(ev: DragEvent): void {
        ev.preventDefault();
        ev.dataTransfer!.dropEffect = canUpload() ? 'copy' : 'none';
        if (canUpload()) void askCredit();
    }

    async function handleDrop(ev: DragEvent): Promise<void> {
        ev.preventDefault();
        ev.stopPropagation();
        if (!canUpload()) {
            console.log("File upload via drag-drop blocked (shared/viewer session).");
            return;
        }
        if (!beginOperation()) {
            return;
        }
        try {
            const entriesToProcess: FileSystemEntry[] = [];
            const transfer = ev.dataTransfer!;
            if (transfer.items) {
                for (let i = 0; i < transfer.items.length; i++) {
                    const item = transfer.items[i];
                    if (item.kind !== 'file') continue;
                    const entry = typeof item.webkitGetAsEntry === 'function' ? item.webkitGetAsEntry() : null;
                    if (entry) entriesToProcess.push(entry);
                }
            } else if (transfer.files.length > 0) {
                for (let i = 0; i < transfer.files.length; i++) {
                    await uploadFileObject(transfer.files[i], transfer.files[i].name);
                }
                return;
            }
            try {
                for (const entry of entriesToProcess) await handleDroppedEntry(entry);
            } catch (error) {
                const errorMsg = `Error during sequential upload: ${messageOf(error) || String(error)}`;
                post({ status: 'error', fileName: 'N/A', message: errorMsg });
            }
        } finally {
            operationInFlight = false;
        }
    }

    return {
        uploadFileObject,
        handleRequestFileUpload,
        handleFileInputChange,
        handleDragOver,
        handleDrop,
        busy: () => sending > 0,
        leave,
    };
}
