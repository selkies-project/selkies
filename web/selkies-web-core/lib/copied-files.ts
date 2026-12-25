/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Files copied in the session's desktop, offered to this browser.
 *
 * A page cannot put a file on the browser's clipboard, so a copy of files the
 * server announces (`clipboard_files`, from a Windows host) goes to the
 * dashboards as the `clipboardFiles` window message, which offers them as
 * downloads. The announcement names only what the file manager lists and the
 * download routes serve, and it is left alone where the user turned off what
 * the session copies.
 * @module
 */
import { fields } from './narrow.ts';

/** One file or folder of the file manager's, by its path there. */
export interface CopiedFile {
  /** Its path under the file manager's folder, with forward slashes. */
  path: string;
  /** Whether it is a folder, which downloads as an archive. */
  directory: boolean;
}

/**
 * The files a `clipboard_files` announcement or a `clipboardFiles` message names.
 * @param value Its `files`.
 * @returns The entries that name a path; none where it is no list.
 */
export function copiedFiles(value: unknown): CopiedFile[] {
    if (!Array.isArray(value)) return [];
    return value.map(fields).flatMap(({ path, directory }) =>
        typeof path === 'string' && path ? [{ path, directory: directory === true }] : []);
}

/**
 * Hands the copy a server announced to the dashboards.
 * @param message The announcement.
 */
export function offerCopiedFiles(message: Record<string, unknown>): void {
    const files = copiedFiles(message.files);
    if (files.length) window.postMessage({ type: 'clipboardFiles', files }, window.location.origin);
}
