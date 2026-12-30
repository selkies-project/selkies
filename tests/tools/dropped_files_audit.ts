/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** Browser file drops with and without filesystem entries. @module */
import { droppedFiles } from '../../web/selkies-web-core/lib/dropped-files.ts';
import { standIn } from './stand_in.ts';

const file = new File(['content'], 'file.txt');
const other = new File(['other'], 'other.txt');
const directory = standIn<FileSystemEntry>({ name: 'folder', isDirectory: true, isFile: false });
let readable = true;
const items = standIn<DataTransferItemList>([
    standIn<DataTransferItem>({ kind: 'file', webkitGetAsEntry: () => directory }),
    standIn<DataTransferItem>({ kind: 'file', webkitGetAsEntry: () => null, getAsFile: () => readable ? file : null }),
    standIn<DataTransferItem>({ kind: 'file', getAsFile: () => readable ? other : null }),
    standIn<DataTransferItem>({ kind: 'string' }),
]);
const got = droppedFiles(standIn<DataTransfer>({ items }));
readable = false;
const pass = got.length === 3 && 'entry' in got[0] && got[0].entry === directory &&
    'file' in got[1] && got[1].file === file && 'file' in got[2] && got[2].file === other;
console.log(`${pass ? 'PASS' : 'FAIL'}  [dropped-files] retains directory and both fallback files while readable`);
const fallback = droppedFiles(standIn<DataTransfer>({ files: standIn<FileList>([file, other]) }));
const fallbackPass = fallback.length === 2 && 'file' in fallback[1] && fallback[1].file === other;
console.log(`${fallbackPass ? 'PASS' : 'FAIL'}  [dropped-files] snapshots files when items are unavailable`);
process.exit(pass && fallbackPass ? 0 : 1);
