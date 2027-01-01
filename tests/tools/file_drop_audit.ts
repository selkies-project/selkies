/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** The upload handler consumes a mixed drop and continues after a refusal. @module */
import { join } from 'node:path';
import { bind, readSource, WEB } from './core_source.ts';
import { type StandIn, standIn } from './stand_in.ts';
import { droppedFiles } from '../../web/selkies-web-core/lib/dropped-files.ts';
import { distinctNames, randomId } from '../../web/selkies-web-core/lib/util.ts';
import { elementByTag, isRecord, isTag, messageOf } from '../../web/selkies-web-core/lib/narrow.ts';
import { sessionAuthHeaders, withSessionToken } from '../../web/selkies-web-core/lib/session-token.ts';
import { seeThrough } from '../../web/selkies-web-core/lib/upload-answer.ts';

const requests: string[] = [];
const reports: Record<string, unknown>[] = [];
class FakeRequest {
    upload = {};
    status = 200;
    responseText = '';
    onload: (() => void) | null = null;
    path = '';
    open(): void {}
    setRequestHeader(name: string, value: string): void { if (name === 'X-Upload-Path') this.path = decodeURIComponent(value); }
    getResponseHeader(): null { return null; }
    send(): void {
        requests.push(this.path);
        this.status = this.path === 'bad.txt' ? 403 : 200;
        this.onload?.();
    }
}
Object.assign(globalThis, {
    window: { location: { href: 'https://desk.example/', origin: 'https://desk.example' },
        postMessage: (message: Record<string, unknown>): void => { if (isRecord(message.payload)) reports.push(message.payload); } },
    XMLHttpRequest: FakeRequest,
});

let creditUploads = 0;
class FakeWorker implements StandIn<Worker> {
    onmessage: Worker['onmessage'] = null;
    onerror: Worker['onerror'] = null;
    postMessage(): void { creditUploads++; this.onmessage?.call(standIn<Worker>(this), standIn<MessageEvent>({ data: { type: 'done' } })); }
    terminate(): void {}
}

const source = readSource(join(WEB, 'lib', 'file-upload.ts'));
const moduleBody = source.replace(/^import .*$/gm, '').replace(/^export /gm, '');
const create = bind(`(() => { ${moduleBody} return createFileUploader; })()`, {
    droppedFiles, distinctNames, randomId, elementByTag, isTag, messageOf, sessionAuthHeaders, withSessionToken, seeThrough, UploadWorker: FakeWorker,
    UPLOAD_ENDPOINT: 'api/upload', UPLOAD_CREDIT_BYTES: 4 * 1024 * 1024, UPLOAD_CHUNK_BYTES: 64 * 1024 * 1024,
    ASK_TIMEOUT_MS: 60000, CREDIT_TIMEOUT_MS: 5000, WORKER_IDLE_MS: 5000,
    isFileEntry: (entry: FileSystemEntry): boolean => entry.isFile,
    isDirectoryEntry: (entry: FileSystemEntry): boolean => entry.isDirectory,
});
const made = create({});
if (!isRecord(made) || typeof made.handleDrop !== 'function') throw new Error('uploader not created');
const nested = new File(['nested'], 'nested.txt');
let batch = 0;
const child = standIn<FileSystemFileEntry>({ name: 'nested.txt', isFile: true, isDirectory: false,
    file: (success) => { success(nested); } });
const folder = standIn<FileSystemDirectoryEntry>({ name: 'folder', isFile: false, isDirectory: true,
    createReader: () => standIn<FileSystemDirectoryReader>({ readEntries: (success) => { success(batch++ === 0 ? [child] : []); } }) });
const bad = new File(['bad'], 'bad.txt');
const good = new File(['good'], 'good.txt');
let readable = true;
const items = standIn<DataTransferItemList>([
    standIn<DataTransferItem>({ kind: 'file', webkitGetAsEntry: () => folder }),
    standIn<DataTransferItem>({ kind: 'file', webkitGetAsEntry: () => null, getAsFile: () => readable ? bad : null }),
    standIn<DataTransferItem>({ kind: 'file', getAsFile: () => readable ? good : null }),
]);
const event = standIn<DragEvent>({ preventDefault() {}, stopPropagation() {}, dataTransfer: standIn<DataTransfer>({ items }) });
const handling: unknown = Reflect.apply(made.handleDrop, made, [event]);
readable = false;
await handling;
const expected = ['folder/nested.txt', 'bad.txt', 'good.txt'];
const paths = JSON.stringify(requests) === JSON.stringify(expected);
const continued = reports.some((r) => r.fileName === 'bad.txt' && r.status === 'error') &&
    reports.some((r) => r.fileName === 'good.txt' && r.status === 'end');
console.log(`${paths ? 'PASS' : 'FAIL'}  [file-drop] directory and fallback files uploaded in order: ${JSON.stringify(requests)}`);
console.log(`${continued ? 'PASS' : 'FAIL'}  [file-drop] a refused fallback file reports error and the next finishes`);
requests.length = 0;
reports.length = 0;
const broken = standIn<FileSystemDirectoryEntry>({ name: 'broken', isFile: false, isDirectory: true,
    createReader: () => standIn<FileSystemDirectoryReader>({ readEntries: (_success, failure) => { failure?.(new DOMException('cannot read')); } }) });
const after = new File(['after'], 'after.txt');
const nextItems = standIn<DataTransferItemList>([
    standIn<DataTransferItem>({ kind: 'file', webkitGetAsEntry: () => broken }),
    standIn<DataTransferItem>({ kind: 'file', getAsFile: () => after }),
]);
const nextEvent = standIn<DragEvent>({ preventDefault() {}, stopPropagation() {}, dataTransfer: standIn<DataTransfer>({ items: nextItems }) });
await Reflect.apply(made.handleDrop, made, [nextEvent]);
const directoryFailed = reports.some((r) => r.fileName === 'broken' && r.status === 'error');
const afterUploaded = requests.includes('after.txt') && reports.some((r) => r.fileName === 'after.txt' && r.status === 'end');
console.log(`${directoryFailed && afterUploaded ? 'PASS' : 'FAIL'}  [file-drop] an unreadable directory reports its name and does not prevent later files`);
let asks = 0;
Object.assign(globalThis, { fetch: () => {
    asks++;
    return Promise.resolve(new Response('', { status: asks === 1 ? 503 : 200, headers: { 'X-Upload-Credit': 'yes' } }));
} });
Object.assign(window, { setTimeout: (): number => 1 });
const retry = create({});
if (!isRecord(retry) || typeof retry.handleDragOver !== 'function' || typeof retry.handleDrop !== 'function') throw new Error('retry uploader not created');
const drag = standIn<DragEvent>({ preventDefault() {}, dataTransfer: standIn<DataTransfer>({}) });
Reflect.apply(retry.handleDragOver, retry, [drag]);
await new Promise((resolve) => setTimeout(resolve, 0));
Reflect.apply(retry.handleDragOver, retry, [drag]);
await new Promise((resolve) => setTimeout(resolve, 0));
const quietDrag = asks === 1;
const large = new File([new Uint8Array(4 * 1024 * 1024)], 'large.bin');
const transfer = standIn<DataTransfer>({ items: standIn<DataTransferItemList>([
    standIn<DataTransferItem>({ kind: 'file', getAsFile: () => large }),
]) });
const drop = standIn<DragEvent>({ preventDefault() {}, stopPropagation() {}, dataTransfer: transfer });
await Reflect.apply(retry.handleDrop, retry, [drop]);
const recovered = asks === 2 && creditUploads === 1;
console.log(`${quietDrag ? 'PASS' : 'FAIL'}  [file-drop] transient preflight errors do not repeat for drag events`);
console.log(`${recovered ? 'PASS' : 'FAIL'}  [file-drop] large upload retries a transient preflight error: asks=${asks}, credit=${creditUploads}`);
let unsupportedAsks = 0;
Object.assign(globalThis, { fetch: () => { unsupportedAsks++; return Promise.resolve(new Response('', { status: 404 })); } });
const unsupported = create({});
if (!isRecord(unsupported) || typeof unsupported.handleDragOver !== 'function' || typeof unsupported.handleDrop !== 'function') throw new Error('unsupported uploader not created');
Reflect.apply(unsupported.handleDragOver, unsupported, [drag]);
await new Promise((resolve) => setTimeout(resolve, 0));
await Reflect.apply(unsupported.handleDrop, unsupported, [drop]);
const cachedUnsupported = unsupportedAsks === 1;
console.log(`${cachedUnsupported ? 'PASS' : 'FAIL'}  [file-drop] unsupported preflight remains cached: asks=${unsupportedAsks}`);
process.exit(paths && continued && directoryFailed && afterUploaded && quietDrag && recovered && cachedUnsupported ? 0 : 1);
