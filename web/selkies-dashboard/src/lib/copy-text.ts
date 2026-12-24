/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the dashboard's copy buttons do. The browser's clipboard interface is
 * missing over plain HTTP and can be refused elsewhere, in a frame without the
 * permission for one; the text is then copied out of a selected field, which a
 * click allows everywhere. Where that fails too, a toast says so.
 * @module
 */
import { toast } from "sonner";
import { t } from "@/i18n";

/**
 * Copies the text out of a field made for it, beside the focus: a dialog or a
 * menu closes, or takes the focus back, when it goes elsewhere.
 * @param text
 * @returns Whether the clipboard took it.
 */
function copyFromField(text: string): boolean {
  const from = document.activeElement;
  const field = document.createElement("textarea");
  field.value = text;
  field.readOnly = true;
  field.className = "allow-native-input";
  field.style.cssText = "position: fixed; top: 0; left: 0; opacity: 0; pointer-events: none; font-size: 16px;";
  (from?.closest('[role="dialog"], [role="menu"]') ?? document.body).appendChild(field);
  try {
    field.focus({ preventScroll: true });
    field.setSelectionRange(0, text.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    if (from instanceof HTMLElement) from.focus({ preventScroll: true });
    field.remove();
  }
}

/** Writes the text through the browser's clipboard interface, where there is one and it lets the page. */
async function writeClipboard(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/**
 * Copies a text to this device's clipboard, from a click.
 * @param text
 * @param label What it is, for the toast that says it could not be copied.
 * @param description More on that, where there is any.
 * @returns Whether the clipboard took it.
 */
export async function copyText(text: string, label: string, description?: string): Promise<boolean> {
  // The clipboard interface is missing, whatever its type says, outside a secure context.
  if ((window.isSecureContext && await writeClipboard(text)) || copyFromField(text)) return true;
  toast.error(t("notifications.copyFailedTitle", { label }), { description, duration: 5000 });
  return false;
}
