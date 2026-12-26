/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * An image of the user's put on the session's clipboard.
 *
 * The image picker belongs to the page, not to a view: a view unmounts the
 * moment its menu closes, and a picker unmounted with it never reports the
 * pick; the page outlives every menu.
 * @module
 */
import { t } from "@/i18n";

/** The page's image picker, created on first use and kept for the page's life. */
let imagePicker: HTMLInputElement | null = null;

/**
 * Opens the browser's file dialog for an image and hands the pick to
 * `onPicked`, whether or not the view that asked is still mounted.
 * @param onPicked Receives the chosen file.
 */
export function pickClipboardImage(onPicked: (file: File) => void): void {
  if (!imagePicker) {
    imagePicker = document.createElement('input');
    imagePicker.type = 'file';
    imagePicker.accept = 'image/*';
    imagePicker.style.display = 'none';
    document.body.appendChild(imagePicker);
  }
  const picker = imagePicker;
  picker.onchange = () => {
    const file = picker.files?.[0];
    // Cleared so re-picking the same file fires a change event.
    picker.value = '';
    if (file) onPicked(file);
  };
  picker.click();
}

/**
 * Hands an image to the core for the session's clipboard, or reports a file that is none.
 * @param file The file the user picked.
 * @returns Whether it is an image.
 */
export function sendClipboardImage(file: File): boolean {
  if (!file.type.startsWith('image/')) {
    window.postMessage({
      type: 'fileUpload',
      payload: {
        status: 'warning',
        fileName: 'clipboard-image',
        message: t('notifications.clipboardImageRejected', { name: file.name, mime: file.type || 'unknown' }),
      },
    }, window.location.origin);
    return false;
  }
  window.postMessage({ type: 'clipboardImageUpdate', imageBlob: file }, window.location.origin);
  return true;
}
