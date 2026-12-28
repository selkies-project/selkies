/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Whether the session's file dialogs may be ended, and are: what the core says
 * of it (`fileDialogLimits`, `lib/file-dialogs.ts`), kept for the panels that
 * mount later.
 * @module
 */
import { useSyncExternalStore } from "react";
import { onCoreMessage } from "@/utils";

/** What the core said last. */
interface FileDialogLimits {
  /** Whether the user said no often enough to be offered an end to them. */
  offered: boolean;
  /** Whether the user takes no more of them. */
  refused: boolean;
}

let limits: FileDialogLimits = { offered: false, refused: false };
const listeners = new Set<() => void>();

onCoreMessage((message) => {
  if (message.type !== "fileDialogLimits") return;
  limits = { offered: message.offered === true, refused: message.refused === true };
  for (const listener of listeners) listener();
});

/** The limits as they are now. */
export function useFileDialogLimits(): FileDialogLimits {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    () => limits,
  );
}

/** Lets the session's applications ask for files again. */
export function allowFileDialogs(): void {
  window.postMessage({ type: "fileDialogsAllow" }, window.location.origin);
}
