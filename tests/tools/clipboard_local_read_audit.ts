/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a copy on the local clipboard goes to the session as. An office
 * application copying formatted text offers a picture of the selection beside
 * its markup and plain text (Word's bitmap, which Chromium hands the page as
 * image/png), so a copy whose markup carries text is text; a copied picture's
 * markup is only an img tag, so the picture stays the picture. Windows keeps
 * text with CRLF line ends whatever was copied, and Chromium hands them over
 * as they are, so there the text goes with LF; elsewhere a CRLF is the text's
 * own, and so it is for a session that asks for it (`clipboard_crlf`), as a
 * Windows guest's does.
 *
 * The engine's clipboard is modeled by the item its read() returns, and its
 * DOMParser by the text a body shows: what is outside the head, styles,
 * scripts and comments.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { StandIn } from './stand_in.ts';

/** The text `html` shows, read in one pass, so nothing a removal joins up is read as markup. */
function shownText(html: string): string {
    let shown = '';
    let at = 0;
    while (at < html.length) {
        const open = html.indexOf('<', at);
        if (open < 0) {
            shown += html.slice(at);
            break;
        }
        shown += html.slice(at, open);
        const comment = html.startsWith('<!--', open);
        const end = comment ? html.indexOf('-->', open + 4) : html.indexOf('>', open);
        if (end < 0) break;
        at = end + (comment ? 3 : 1);
        const hidden = !comment && /^<(head|style|script|title)\b/i.exec(html.slice(open, at));
        if (hidden) {
            const closing = html.toLowerCase().indexOf(`</${hidden[1].toLowerCase()}`, at);
            const closed = closing < 0 ? -1 : html.indexOf('>', closing);
            at = closed < 0 ? html.length : closed + 1;
        }
    }
    return shown.replaceAll('&nbsp;', '\u00a0');
}

/** A parser that reads the text a document shows. */
class FakeParser implements StandIn<DOMParser> {
    parseFromString(html: string) {
        return { body: { textContent: shownText(html) } };
    }
}
Object.assign(globalThis, { DOMParser: FakeParser });

/** A clipboard item: its types and the blob of each. */
interface FakeItem {
    types: string[];
    getType: (type: string) => Promise<Blob>;
}

let local: FakeItem | null = null;
let localText = '';
/** Why `read()` fails, where it does. */
let refusal: string | null = null;
let platform = 'Linux x86_64';
Object.defineProperty(globalThis, 'navigator', {
    value: {
        get platform() { return platform; },
        clipboard: {
            read: () => (refusal ? Promise.reject(new DOMException('', refusal)) : Promise.resolve([local!])),
            readText: () => Promise.resolve(localText),
        },
    } satisfies StandIn<Navigator>,
    configurable: true, writable: true });

/** A clipboard item of `flavours`, mime to string content. */
function item(flavours: Record<string, string>): FakeItem {
    return {
        types: Object.keys(flavours),
        getType: (type: string) => Promise.resolve(new Blob([flavours[type]], { type })),
    };
}

const { keepClipboardCrlf, readLocalClipboard } = await import('../../web/selkies-web-core/lib/clipboard-sync.ts');

let failed = 0;
/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [clip-local-read] ${label}  ${String(detail)}`);
}

const WORD_HTML = '<html><head><style>p.MsoNormal{margin:0}</style></head><body>'
    + '<!--StartFragment--><p class=MsoNormal><b>Quarterly</b> report&nbsp;draft</p><!--EndFragment--></body></html>';
const PICTURE = '\x89PNG\r\n\x1a\n';

{
    local = item({ 'text/html': WORD_HTML, 'text/plain': 'Quarterly report draft', 'image/png': PICTURE });
    const got = await readLocalClipboard(true);
    check('formatted text with a picture of itself beside it goes as the text',
          got?.kind === 'flavours' && got.html === WORD_HTML && got.text === 'Quarterly report draft',
          JSON.stringify(got && { kind: got.kind, text: 'text' in got ? got.text : undefined }));
}
{
    local = item({ 'text/html': '<meta charset="utf-8"><img src="https://example.org/logo.png" alt="Logo">',
                   'image/png': PICTURE });
    const got = await readLocalClipboard(true);
    check('a copied picture, whose markup is an img tag, goes as the picture',
          got?.kind === 'image' && got.mime === 'image/png', JSON.stringify(got && got.kind));
}
{
    local = item({ 'text/html': '<html><head><title>x</title></head><body><!--StartFragment-->'
                   + '<p>&nbsp;</p><img src="file:///C:/clip_image001.png"><!--EndFragment--></body></html>',
                   'image/png': PICTURE });
    const got = await readLocalClipboard(true);
    check('a picture copied out of a document, its markup only spaces around the img, goes as the picture',
          got?.kind === 'image', JSON.stringify(got && got.kind));
}
{
    local = item({ 'image/png': PICTURE });
    const got = await readLocalClipboard(true);
    check('a picture alone goes as the picture', got?.kind === 'image', JSON.stringify(got && got.kind));
}
{
    local = item({ 'text/html': '<b>bold</b> words', 'text/plain': 'bold words' });
    const got = await readLocalClipboard(true);
    check('formatted text alone goes as the text', got?.kind === 'flavours' && got.text === 'bold words',
          JSON.stringify(got && got.kind));
}

const CRLF_TEXT = 'ls\r\npwd\rtail\r\n';
for (const [on, setting, want] of [
    ['Win32', false, 'ls\npwd\rtail\n'], ['Win32', true, CRLF_TEXT], ['Win32', undefined, 'ls\npwd\rtail\n'],
    ['Linux x86_64', false, CRLF_TEXT], ['MacIntel', false, CRLF_TEXT],
] as const) {
    platform = on;
    // A server from before the setting names none.
    keepClipboardCrlf(setting === undefined ? {} : { clipboard_crlf: { value: setting } });
    localText = CRLF_TEXT;
    const label = `${on}${setting === undefined ? ', no word from the server' : setting ? ', for a session that keeps them' : ''}: text with CRLF line ends goes ${want === CRLF_TEXT ? 'as it is' : 'with LF'}`;
    const textOf = async (binary: boolean): Promise<unknown> => {
        const got = await readLocalClipboard(binary);
        return got && 'text' in got ? got.text : got;
    };
    local = item({ 'text/plain': localText });
    const plain = await textOf(true);
    check(label, plain === want, JSON.stringify(plain));
    local = item({ 'text/html': '<p>ls</p>', 'text/plain': localText });
    const beside = await textOf(true);
    check(`${label}, beside markup`, beside === want, JSON.stringify(beside));
    const textOnly = await textOf(false);
    check(`${label}, with images off`, textOnly === want, JSON.stringify(textOnly));
    refusal = 'DataError';
    const fallback = await textOf(true);
    refusal = null;
    check(`${label}, where the engine reads it only as text`, fallback === want, JSON.stringify(fallback));
}

console.log(`[clip-local-read] ${failed === 0 ? 'all checks passed' : failed + ' failed'}`);
process.exit(failed === 0 ? 0 : 1);
