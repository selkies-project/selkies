/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The prompt for the session's file dialogs (the core's `fileDialog`
 * messages, `lib/file-dialogs.ts`): an application in the session opens or
 * saves a file, and the user answers here. It listens from the page's root,
 * beside the notices, so it shows whatever the layout, a hidden sidebar
 * included, and tells the core once it listens (`fileDialogReady`), which then
 * hands it the dialogs that arrived before. An open picks files, or a folder, on this computer through the
 * browser's own picker, which only a click may open; a save opens the
 * browser's save picker where it has one (`showSaveFilePicker`, Chromium's),
 * whose file the core writes once the application has, and elsewhere accepts,
 * the file coming down as a download. Closing the save picker cancels. Dialogs
 * that arrive while one shows wait their turn; closing the prompt cancels its
 * dialog, and `fileDialogClosed` withdraws one answered elsewhere.
 * @module
 */
import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { t } from "@/i18n";
import { onCoreMessage } from "@/utils";
import type { FileDialogRequest } from "../../../selkies-web-core/lib/file-dialogs.ts";
import { isRecord } from "../../../selkies-web-core/lib/narrow.ts";

/** The browser's save picker, where it has one. */
type SavePicker = (options: { suggestedName?: string }) => Promise<FileSystemFileHandle>;

/** Whether a message's `request` is a dialog the core passed on. */
function isRequest(value: unknown): value is FileDialogRequest {
  return isRecord(value) && typeof value.id === "string" && (value.mode === "open" || value.mode === "save");
}

/** Renders the first waiting dialog's prompt, or nothing. */
export function FileDialogPrompt() {
  const [queue, setQueue] = useState<FileDialogRequest[]>([]);
  const picker = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const stop = onCoreMessage((message) => {
      const { request, id } = message;
      if (message.type === "fileDialog" && isRequest(request)) {
        setQueue((waiting) => (waiting.some((r) => r.id === request.id) ? waiting : [...waiting, request]));
      } else if (message.type === "fileDialogClosed" && typeof id === "string") {
        setQueue((waiting) => waiting.filter((r) => r.id !== id));
      }
    });
    window.postMessage({ type: "fileDialogReady" }, window.location.origin);
    return stop;
  }, []);

  const request = queue[0];
  useEffect(() => {
    if (picker.current) picker.current.webkitdirectory = !!request?.directory;
  }, [request]);
  if (!request) return null;

  const answer = (action: "open" | "save" | "cancel", files?: File[], handle?: FileSystemFileHandle) => {
    window.postMessage({ type: "fileDialogAnswer", id: request.id, action, files, handle }, window.location.origin);
    setQueue((waiting) => waiting.filter((r) => r.id !== request.id));
  };
  // A picker the page may not open here (a frame of another site's) refuses, and the save comes
  // down as a download instead.
  const save = async () => {
    const pick = (window as Window & { showSaveFilePicker?: SavePicker }).showSaveFilePicker;
    let handle: FileSystemFileHandle | undefined;
    try {
      handle = await pick?.call(window, { suggestedName: request.name || undefined });
    } catch (e) {
      if (e instanceof DOMException && e.name === "AbortError") {
        answer("cancel");
        return;
      }
    }
    answer("save", undefined, handle);
  };
  const opening = request.mode === "open";
  const fallbackTitle = opening ? t("fileDialog.openTitle") : t("fileDialog.saveTitle");
  const description = opening
    ? t("fileDialog.openDescription")
    : t("fileDialog.saveDescription", { name: request.name });
  let action = t("fileDialog.save");
  if (opening) action = request.directory ? t("fileDialog.chooseFolder") : t("fileDialog.choose");

  return (
    <Dialog open onOpenChange={(open) => { if (!open) answer("cancel"); }}>
      <DialogContent className="allow-native-input">
        <DialogHeader>
          <DialogTitle>{request.title || fallbackTitle}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <input
          ref={picker}
          type="file"
          className="hidden"
          multiple={request.multiple}
          accept={request.accept.join(",") || undefined}
          onChange={(event) => {
            const files = Array.from(event.target.files ?? []);
            event.target.value = "";
            if (files.length) answer("open", files);
          }}
        />
        <DialogFooter>
          <Button variant="outline" onClick={() => answer("cancel")}>{t("fileDialog.cancel")}</Button>
          <Button onClick={() => (opening ? picker.current?.click() : void save())}>
            {request.accept_label || action}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
