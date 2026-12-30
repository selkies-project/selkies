/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Snapshot a drop while its drag data store is readable. Directory entries
 * preserve their trees; ordinary files fall back to the standard File API
 * where the browser cannot supply an entry.
 * @module
 */

/** One dropped file or directory. */
export type DroppedFile = { entry: FileSystemEntry; name: string } | { file: File; name: string };

/** Collects the items synchronously before the drop event handler yields. */
export function droppedFiles(transfer: DataTransfer): DroppedFile[] {
    const dropped: DroppedFile[] = [];
    if (transfer.items) {
        for (const item of Array.from(transfer.items)) {
            if (item.kind !== 'file') continue;
            const entry = typeof item.webkitGetAsEntry === 'function' ? item.webkitGetAsEntry() : null;
            if (entry) dropped.push({ entry, name: entry.name });
            else {
                const file = item.getAsFile();
                if (file) dropped.push({ file, name: file.name });
            }
        }
    } else {
        for (const file of Array.from(transfer.files)) dropped.push({ file, name: file.name });
    }
    return dropped;
}
