/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a page does with the session's file dialogs (lib/file-dialogs.ts): an
 * application's dialog goes to the dashboards once their prompt listens, or is
 * declined by a page with none; their answer goes to the server (an open's
 * files uploaded first, through the upload path); a save this page accepted is
 * written into the file picked for it, or comes down as a download, and no
 * other does; and a dialog closed elsewhere takes no answer from here.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { isRecord } from '../../web/selkies-web-core/lib/narrow.ts';
import { type StandIn, standIn } from './stand_in.ts';

const ORIGIN = 'https://desk.example';
const posted: Array<Record<string, unknown>> = [];
/** A message listener as the stand-in window calls it. */
type MessageListener = (event: StandIn<MessageEvent>) => void;
const listeners: MessageListener[] = [];
const fetched: Array<{ url: string; init?: RequestInit }> = [];
const clicked: Array<{ href: string; download: string }> = [];
let failUploads = false;
let promptable = true;

Object.assign(globalThis, {
    window: {
        location: { origin: ORIGIN, href: `${ORIGIN}/`, search: '' },
        postMessage: (message: Record<string, unknown>) => posted.push(message),
        addEventListener: (type: string, fn: MessageListener) => { if (type === 'message') listeners.push(fn); },
    } satisfies StandIn<Window>,
    document: {
        createElement: () => {
            const link = { href: '', download: '', click(): void { clicked.push({ href: link.href, download: link.download }); } };
            return link;
        },
    } satisfies StandIn<Document>,
    fetch: (url: string, init?: RequestInit): Promise<Response> => {
        fetched.push({ url, init });
        return Promise.resolve(new Response(url.endsWith('/file') ? 'saved bytes' : '{"status":"ok"}'));
    },
});

const { createFileDialogs } = await import('../../web/selkies-web-core/lib/file-dialogs.ts');

const uploads: Array<{ name: string; path: string; endpoint?: string }> = [];
const dialogs = createFileDialogs({
    uploader: standIn({
        uploadFileObject: (file: File, path: string, endpoint?: string): Promise<void> => {
            if (failUploads) return Promise.reject(new Error('refused'));
            uploads.push({ name: file.name, path, endpoint });
            return Promise.resolve();
        },
    }),
    canPrompt: () => promptable,
});

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [file-dialogs] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

const settle = (): Promise<void> => new Promise((r) => setTimeout(r, 20));
const reset = (): void => { posted.length = 0; fetched.length = 0; uploads.length = 0; clicked.length = 0; };

/** A window message from a dashboard. */
function message(data: Record<string, unknown>, origin = ORIGIN): void {
    for (const fn of listeners) fn({ origin, data });
}

/** A dashboard's answer, as the window delivers it. */
const dashboard = (data: Record<string, unknown>, origin = ORIGIN): void => message({ type: 'fileDialogAnswer', ...data }, origin);
const shownIds = (): unknown[] => posted.filter((m) => m.type === 'fileDialog').map((m) => isRecord(m.request) ? m.request.id : null);

/** The JSON bodies posted to a dialog's answer route. */
function answers(id: string): unknown[] {
    return fetched.filter((f) => f.url === `${ORIGIN}/api/file-dialog/${id}/answer`)
        .map((f): unknown => JSON.parse(typeof f.init?.body === 'string' ? f.init.body : 'null'));
}

/** A picked file, at `relative` in a picked folder where given. */
function picked(name: string, relative = ''): File {
    const file = new File(['x'], name);
    if (relative) Object.defineProperty(file, 'webkitRelativePath', { value: relative });
    return file;
}

const ask = (id: string, fields: Record<string, unknown>): void =>
    dialogs.receive({ event: 'ask', id, title: 'Open', accept_label: '', accept: ['.txt'], name: '', ...fields });

{
    reset();
    ask('early', { mode: 'open' });
    message({ type: 'fileDialogReady' }, 'https://other.example');
    check('a dialog asked before the prompt listens waits for it', shownIds().length === 0, shownIds());
    message({ type: 'fileDialogReady' });
    check('and goes to it once it says it listens', JSON.stringify(shownIds()) === '["early"]', shownIds());
    dashboard({ id: 'early', action: 'cancel' });
    await settle();
}

{
    reset();
    promptable = false;
    ask('none', { mode: 'open' });
    await settle();
    promptable = true;
    check('a page with no prompt declines the dialog', JSON.stringify(answers('none')) === '[{"action":"decline"}]'
        && shownIds().length === 0, answers('none'));
}

{
    reset();
    ask('a', { mode: 'open', multiple: true });
    ask('a', { mode: 'open', multiple: true });
    const shown = posted.filter((m) => m.type === 'fileDialog');
    check('an asked dialog goes to the dashboards once', shown.length === 1, shown.length);
    const request = shown[0]?.request;
    check('with what the dashboard shows', isRecord(request) && request.mode === 'open' && request.multiple === true
        && JSON.stringify(request.accept) === '[".txt"]', request);
    dashboard({ id: 'a', action: 'open', files: [picked('one.txt'), picked('two.txt')] }, 'https://other.example');
    await settle();
    check('an answer from another origin is ignored', uploads.length === 0 && answers('a').length === 0);
    dashboard({ id: 'a', action: 'open', files: [picked('one.txt'), picked('two.txt')] });
    await settle();
    check('an open uploads each picked file to the dialog', JSON.stringify(uploads.map((u) => [u.path, u.endpoint]))
        === JSON.stringify([['one.txt', `${ORIGIN}/api/file-dialog/a/upload`], ['two.txt', `${ORIGIN}/api/file-dialog/a/upload`]]), uploads);
    check('then names them', JSON.stringify(answers('a')) === '[{"action":"open","paths":["one.txt","two.txt"]}]', answers('a'));
    dashboard({ id: 'a', action: 'cancel' });
    await settle();
    check('an answered dialog takes no second answer', answers('a').length === 1, answers('a'));
}

{
    reset();
    ask('b', { mode: 'open', multiple: false });
    dashboard({ id: 'b', action: 'open', files: [picked('one.txt'), picked('two.txt')] });
    await settle();
    check('a single-file open takes the first file', JSON.stringify(answers('b')) === '[{"action":"open","paths":["one.txt"]}]'
        && uploads.length === 1, answers('b'));
}

{
    reset();
    ask('c', { mode: 'open', directory: true });
    dashboard({ id: 'c', action: 'open', files: [picked('x.txt', 'docs/x.txt'), picked('y.txt', 'docs/sub/y.txt')] });
    await settle();
    check('a folder keeps its layout and is named whole', JSON.stringify(uploads.map((u) => u.path)) === '["docs/x.txt","docs/sub/y.txt"]'
        && JSON.stringify(answers('c')) === '[{"action":"open","paths":["docs"]}]', { uploads, answers: answers('c') });
}

{
    reset();
    failUploads = true;
    ask('d', { mode: 'open' });
    dashboard({ id: 'd', action: 'open', files: [picked('one.txt')] });
    await settle();
    failUploads = false;
    check('a failed upload cancels the dialog', JSON.stringify(answers('d')) === '[{"action":"cancel"}]', answers('d'));
}

{
    reset();
    ask('e', { mode: 'save', name: 'out.txt' });
    dashboard({ id: 'e', action: 'save' });
    await settle();
    check('a save is accepted', JSON.stringify(answers('e')) === '[{"action":"save"}]', answers('e'));
    dialogs.receive({ event: 'closed', id: 'e' });
    dialogs.receive({ event: 'saved', id: 'e', name: 'out.txt', size_bytes: 11 });
    await settle();
    check('its file comes down once written, after its prompt closed',
        fetched.some((f) => f.url === `${ORIGIN}/api/file-dialog/e/file`) && clicked.length === 1 && clicked[0].download === 'out.txt', clicked);
    dialogs.receive({ event: 'saved', id: 'e', name: 'out.txt', size_bytes: 11 });
    await settle();
    check('and only once', clicked.length === 1, clicked.length);
}

{
    reset();
    const written: string[] = [];
    const picker = {
        createWritable: () => Promise.resolve({
            write: async (data: Blob): Promise<void> => { written.push(await data.text()); },
            close: (): Promise<void> => Promise.resolve(),
        }),
    };
    ask('p', { mode: 'save', name: 'pick.txt' });
    dashboard({ id: 'p', action: 'save', handle: picker });
    await settle();
    dialogs.receive({ event: 'saved', id: 'p', name: 'pick.txt', size_bytes: 11 });
    await settle();
    check('a save answered with a picked file is written into it', JSON.stringify(written) === '["saved bytes"]' && clicked.length === 0,
        { written, clicked });

    reset();
    ask('q', { mode: 'save', name: 'pick.txt' });
    dashboard({ id: 'q', action: 'save', handle: { createWritable: () => Promise.reject(new Error('revoked')) } });
    await settle();
    dialogs.receive({ event: 'saved', id: 'q', name: 'pick.txt', size_bytes: 11 });
    await settle();
    check('and comes down instead where it cannot be written', clicked.length === 1 && clicked[0].download === 'pick.txt', clicked);
}

{
    reset();
    ask('s1', { mode: 'open', multiple: true });
    dashboard({ id: 's1', action: 'open', session: ['docs/a.txt', 'b.txt'] });
    ask('s2', { mode: 'save', name: 'out.txt' });
    dashboard({ id: 's2', action: 'save', session: 'docs', name: 'kept.txt' });
    await settle();
    dialogs.receive({ event: 'saved', id: 's2', name: 'kept.txt', size_bytes: 1 });
    await settle();
    check('session files are named to the server as picked, nothing uploaded',
        JSON.stringify([...answers('s1'), ...answers('s2')])
            === '[{"action":"open","session":["docs/a.txt","b.txt"]},{"action":"save","session":"docs","name":"kept.txt"}]'
        && uploads.length === 0, [...answers('s1'), ...answers('s2')]);
    check('and a save into the session comes down nowhere', clicked.length === 0 && !fetched.some((f) => f.url.endsWith('/s2/file')), clicked);
}

{
    reset();
    ask('f', { mode: 'save', name: 'theirs.txt' });
    dialogs.receive({ event: 'closed', id: 'f' });
    check('a dialog closed elsewhere leaves the dashboards', posted.some((m) => m.type === 'fileDialogClosed' && m.id === 'f'));
    dialogs.receive({ event: 'saved', id: 'f', name: 'theirs.txt', size_bytes: 3 });
    dashboard({ id: 'f', action: 'save' });
    await settle();
    check('and neither takes an answer nor brings down a save another page accepted',
        answers('f').length === 0 && clicked.length === 0 && !fetched.some((f) => f.url.endsWith('/f/file')), { fetched, clicked });
}

{
    reset();
    ask('g', { mode: 'save', name: 'out.txt' });
    dashboard({ id: 'g', action: 'open', files: [picked('one.txt')] });
    await settle();
    check('an answer the dialog cannot take cancels it', JSON.stringify(answers('g')) === '[{"action":"cancel"}]' && uploads.length === 0, answers('g'));
}

process.exit(failed ? 1 : 0);
