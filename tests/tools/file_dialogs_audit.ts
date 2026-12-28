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
    fetch: (path: string, init?: RequestInit): Promise<Response> => {
        const url = new URL(path, `${ORIGIN}/`).href;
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

/** A dialog id as the server makes them (32 hex digits), told apart by `name`. */
const dialog = (name: string): string => Buffer.from(name).toString('hex').padEnd(32, '0');

const ask = (id: string, fields: Record<string, unknown>): void =>
    dialogs.receive({ event: 'ask', id, title: 'Open', accept_label: '', accept: ['.txt'], name: '', ...fields });

{
    reset();
    ask(dialog('early'), { mode: 'open' });
    message({ type: 'fileDialogReady' }, 'https://other.example');
    check('a dialog asked before the prompt listens waits for it', shownIds().length === 0, shownIds());
    message({ type: 'fileDialogReady' });
    check('and goes to it once it says it listens', JSON.stringify(shownIds()) === JSON.stringify([dialog('early')]), shownIds());
    dashboard({ id: dialog('early'), action: 'cancel' });
    await settle();
}

{
    reset();
    ask('../file-manager/mkdir?', { mode: 'open' });
    dashboard({ id: '../file-manager/mkdir?', action: 'cancel' });
    await settle();
    check('an id the server would not give is neither shown nor answered', shownIds().length === 0 && fetched.length === 0, fetched);
}

{
    reset();
    promptable = false;
    ask(dialog('none'), { mode: 'open' });
    await settle();
    promptable = true;
    check('a page with no prompt declines the dialog', JSON.stringify(answers(dialog('none'))) === '[{"action":"decline"}]'
        && shownIds().length === 0, answers(dialog('none')));
}

{
    reset();
    ask(dialog('a'), { mode: 'open', multiple: true });
    ask(dialog('a'), { mode: 'open', multiple: true });
    const shown = posted.filter((m) => m.type === 'fileDialog');
    check('an asked dialog goes to the dashboards once', shown.length === 1, shown.length);
    const request = shown[0]?.request;
    check('with what the dashboard shows', isRecord(request) && request.mode === 'open' && request.multiple === true
        && JSON.stringify(request.accept) === '[".txt"]', request);
    dashboard({ id: dialog('a'), action: 'open', files: [picked('one.txt'), picked('two.txt')] }, 'https://other.example');
    await settle();
    check('an answer from another origin is ignored', uploads.length === 0 && answers(dialog('a')).length === 0);
    dashboard({ id: dialog('a'), action: 'open', files: [picked('one.txt'), picked('two.txt')] });
    await settle();
    check('an open uploads each picked file to the dialog', JSON.stringify(uploads.map((u) => [u.path, u.endpoint]))
        === JSON.stringify([['one.txt', `api/file-dialog/${dialog('a')}/upload`], ['two.txt', `api/file-dialog/${dialog('a')}/upload`]]), uploads);
    check('then names them', JSON.stringify(answers(dialog('a'))) === '[{"action":"open","paths":["one.txt","two.txt"]}]', answers(dialog('a')));
    dashboard({ id: dialog('a'), action: 'cancel' });
    await settle();
    check('an answered dialog takes no second answer', answers(dialog('a')).length === 1, answers(dialog('a')));
}

{
    reset();
    ask(dialog('b'), { mode: 'open', multiple: false });
    dashboard({ id: dialog('b'), action: 'open', files: [picked('one.txt'), picked('two.txt')] });
    await settle();
    check('a single-file open takes the first file', JSON.stringify(answers(dialog('b'))) === '[{"action":"open","paths":["one.txt"]}]'
        && uploads.length === 1, answers(dialog('b')));
}

{
    reset();
    ask(dialog('n'), { mode: 'open', multiple: true });
    dashboard({ id: dialog('n'), action: 'open', files: ['bill.pdf', 'bill (1).pdf', 'Bill.pdf', 'bill.pdf', 'README', 'readme', '.rc', '.rc'].map((name) => picked(name)) });
    await settle();
    const names = ['bill.pdf', 'bill (1).pdf', 'Bill (2).pdf', 'bill (3).pdf', 'README', 'readme (1)', '.rc', '.rc (1)'];
    check('files of one name go up and are named under one each, whatever the case', JSON.stringify(uploads.map((u) => u.path)) === JSON.stringify(names)
        && JSON.stringify(answers(dialog('n'))) === JSON.stringify([{ action: 'open', paths: names }]), { uploads, answers: answers(dialog('n')) });
}

{
    reset();
    ask(dialog('m'), { mode: 'open', directory: true });
    dashboard({ id: dialog('m'), action: 'open', files: [picked('Makefile', 'src/Makefile'), picked('makefile', 'src/makefile')] });
    await settle();
    check('the files of a picked folder keep their names', JSON.stringify(uploads.map((u) => u.path)) === JSON.stringify(['src/Makefile', 'src/makefile']), uploads);
}

{
    reset();
    ask(dialog('c'), { mode: 'open', directory: true });
    dashboard({ id: dialog('c'), action: 'open', files: [picked('x.txt', 'docs/x.txt'), picked('y.txt', 'docs/sub/y.txt')] });
    await settle();
    check('a folder keeps its layout and is named whole', JSON.stringify(uploads.map((u) => u.path)) === '["docs/x.txt","docs/sub/y.txt"]'
        && JSON.stringify(answers(dialog('c'))) === '[{"action":"open","paths":["docs"]}]', { uploads, answers: answers(dialog('c')) });
}

{
    reset();
    failUploads = true;
    ask(dialog('d'), { mode: 'open' });
    dashboard({ id: dialog('d'), action: 'open', files: [picked('one.txt')] });
    await settle();
    failUploads = false;
    check('a failed upload cancels the dialog', JSON.stringify(answers(dialog('d'))) === '[{"action":"cancel"}]', answers(dialog('d')));
}

{
    reset();
    ask(dialog('e'), { mode: 'save', name: 'out.txt' });
    dashboard({ id: dialog('e'), action: 'save' });
    await settle();
    check('a save is accepted', JSON.stringify(answers(dialog('e'))) === '[{"action":"save"}]', answers(dialog('e')));
    dialogs.receive({ event: 'closed', id: dialog('e') });
    dialogs.receive({ event: 'saved', id: dialog('e'), name: 'out.txt', size_bytes: 11 });
    await settle();
    check('its file comes down once written, after its prompt closed',
        fetched.some((f) => f.url === `${ORIGIN}/api/file-dialog/${dialog('e')}/file`) && clicked.length === 1 && clicked[0].download === 'out.txt', clicked);
    dialogs.receive({ event: 'saved', id: dialog('e'), name: 'out.txt', size_bytes: 11 });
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
    ask(dialog('p'), { mode: 'save', name: 'pick.txt' });
    dashboard({ id: dialog('p'), action: 'save', handle: picker });
    await settle();
    dialogs.receive({ event: 'saved', id: dialog('p'), name: 'pick.txt', size_bytes: 11 });
    await settle();
    check('a save answered with a picked file is written into it', JSON.stringify(written) === '["saved bytes"]' && clicked.length === 0,
        { written, clicked });

    reset();
    ask(dialog('q'), { mode: 'save', name: 'pick.txt' });
    dashboard({ id: dialog('q'), action: 'save', handle: { createWritable: () => Promise.reject(new Error('revoked')) } });
    await settle();
    dialogs.receive({ event: 'saved', id: dialog('q'), name: 'pick.txt', size_bytes: 11 });
    await settle();
    check('and comes down instead where it cannot be written', clicked.length === 1 && clicked[0].download === 'pick.txt', clicked);
}

{
    reset();
    ask(dialog('s1'), { mode: 'open', multiple: true });
    dashboard({ id: dialog('s1'), action: 'open', session: ['docs/a.txt', 'b.txt'] });
    ask(dialog('s2'), { mode: 'save', name: 'out.txt' });
    dashboard({ id: dialog('s2'), action: 'save', session: 'docs', name: 'kept.txt' });
    await settle();
    dialogs.receive({ event: 'saved', id: dialog('s2'), name: 'kept.txt', size_bytes: 1 });
    await settle();
    check('session files are named to the server as picked, nothing uploaded',
        JSON.stringify([...answers(dialog('s1')), ...answers(dialog('s2'))])
            === '[{"action":"open","session":["docs/a.txt","b.txt"]},{"action":"save","session":"docs","name":"kept.txt"}]'
        && uploads.length === 0, [...answers(dialog('s1')), ...answers(dialog('s2'))]);
    check('and a save into the session comes down nowhere', clicked.length === 0 && !fetched.some((f) => f.url.endsWith(`/${dialog('s2')}/file`)), clicked);
}

{
    reset();
    ask(dialog('f'), { mode: 'save', name: 'theirs.txt' });
    dialogs.receive({ event: 'closed', id: dialog('f') });
    check('a dialog closed elsewhere leaves the dashboards', posted.some((m) => m.type === 'fileDialogClosed' && m.id === dialog('f')));
    dialogs.receive({ event: 'saved', id: dialog('f'), name: 'theirs.txt', size_bytes: 3 });
    dashboard({ id: dialog('f'), action: 'save' });
    await settle();
    check('and neither takes an answer nor brings down a save another page accepted',
        answers(dialog('f')).length === 0 && clicked.length === 0 && !fetched.some((f) => f.url.endsWith(`/${dialog('f')}/file`)), { fetched, clicked });
}

{
    reset();
    ask(dialog('g'), { mode: 'save', name: 'out.txt' });
    dashboard({ id: dialog('g'), action: 'open', files: [picked('one.txt')] });
    await settle();
    check('an answer the dialog cannot take cancels it', JSON.stringify(answers(dialog('g'))) === '[{"action":"cancel"}]' && uploads.length === 0, answers(dialog('g')));
}

process.exit(failed ? 1 : 0);
