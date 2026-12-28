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
 * dialog, and `fileDialogClosed` withdraws one answered elsewhere. *Session
 * files* answers from the session's own files instead, those the file manager
 * lists: the files or folder an open takes, or the folder and name a save
 * writes to, which then stays in the session. After two refusals in a row an end to
 * them all is offered beside the no, which the Files dialog takes back.
 * @module
 */
import { type KeyboardEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { t } from "@/i18n";
import { cn } from "@/lib/utils";
import { useFileDialogLimits } from "@/state/file-dialog-limits";
import { type FileManagerItem, listSessionFiles } from "@/lib/session-files";
import { onCoreMessage } from "@/utils";
import type { FileDialogRequest } from "../../../selkies-web-core/lib/file-dialogs.ts";
import { isRecord, messageOf } from "../../../selkies-web-core/lib/narrow.ts";

/** The browser's save picker, where it has one. */
type SavePicker = (options: { suggestedName?: string }) => Promise<FileSystemFileHandle>;

/** Whether a message's `request` is a dialog the core passed on. */
function isRequest(value: unknown): value is FileDialogRequest {
  return isRecord(value) && typeof value.id === "string" && (value.mode === "open" || value.mode === "save");
}

/** What the prompt answers a dialog with, as the core takes it. */
interface Reply {
  action: "open" | "save" | "cancel" | "never";
  files?: File[];
  handle?: FileSystemFileHandle;
  session?: string[] | string;
  name?: string;
}

/**
 * The session's own files, as the file manager lists them, to answer from
 * instead of this computer: an open picks files, or a folder, there; a save
 * picks the folder and the name, and a name already there takes a Replace
 * rather than a Save, as the application asks no more once the portal answered.
 */
function SessionFiles({ request, onAnswer, footer }: {
  request: FileDialogRequest;
  onAnswer: (reply: Reply) => void;
  footer: ReactNode;
}) {
  const [dir, setDir] = useState("");
  const [entries, setEntries] = useState<FileManagerItem[] | null>(null);
  const [error, setError] = useState("");
  const [picked, setPicked] = useState<string[]>([]);
  const [name, setName] = useState(request.name);
  const go = (to: string) => {
    setDir(to);
    setEntries(null);
    setError("");
    setPicked([]);
  };
  useEffect(() => {
    let live = true;
    listSessionFiles(dir).then(
      (listed) => { if (live) setEntries(listed.filter((entry) => !entry.name.startsWith("."))); },
      (e: unknown) => { if (live) setError(messageOf(e) ?? String(e)); },
    );
    return () => { live = false; };
  }, [dir]);

  const saving = request.mode === "save";
  const pickingFiles = !saving && !request.directory;
  const toggle = (path: string) => setPicked((now) => {
    if (now.includes(path)) return now.filter((p) => p !== path);
    return request.multiple ? [...now, path] : [path];
  });
  const choose = (entry: FileManagerItem) => {
    if (entry.is_dir) go(entry.path);
    else if (saving) setName(entry.name);
    else if (pickingFiles) toggle(entry.path);
  };
  const named = name.trim();
  const ready = pickingFiles ? picked.length > 0 : !saving || (named !== "" && !named.includes("/"));
  const replacing = saving && !!entries?.some((entry) => !entry.is_dir && entry.name === named);
  const finish = () => {
    if (saving) onAnswer({ action: "save", session: dir, name: named });
    else onAnswer({ action: "open", session: pickingFiles ? picked : [dir || "."] });
  };
  let action = t("fileDialog.open");
  if (saving) action = replacing ? t("fileDialog.replace") : t("fileDialog.saveHere");
  else if (request.directory) action = t("fileDialog.useFolder");

  // What a list box answers beside Tab: the arrows walk the entries, and Enter or Space takes one.
  const onListKey = (event: KeyboardEvent<HTMLDivElement>) => {
    const options = [...event.currentTarget.querySelectorAll<HTMLElement>('[role="option"]')];
    const at = options.findIndex((option) => option === document.activeElement);
    const to = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: options.length - 1 }[event.key];
    if (to === undefined) return;
    event.preventDefault();
    options[Math.max(0, Math.min(options.length - 1, to))]?.focus();
  };
  let listing: ReactNode = null;
  if (error) listing = <p role="alert" className="p-2 text-sm text-destructive">{error}</p>;
  else if (entries?.length === 0) listing = <p className="p-2 text-sm text-muted-foreground">{t("fileDialog.empty")}</p>;
  else if (entries) {
    listing = entries.map((entry) => (
      <button
        key={entry.path}
        type="button"
        role="option"
        aria-selected={picked.includes(entry.path)}
        className={cn("block w-full truncate px-2 py-1 text-left text-sm hover:bg-accent", picked.includes(entry.path) && "bg-accent")}
        onClick={() => choose(entry)}
      >
        {entry.is_dir ? `${entry.name}/` : entry.name}
      </button>
    ));
  }
  return (
    <>
      <div className="flex items-center gap-2 text-sm">
        <Button variant="ghost" size="sm" disabled={!dir} onClick={() => go(dir.split("/").slice(0, -1).join("/"))}>
          {t("fileDialog.up")}
        </Button>
        <span className="truncate">/{dir}</span>
      </div>
      <div role="listbox" aria-label={t("fileDialog.sessionFiles")} onKeyDown={onListKey} aria-multiselectable={request.multiple} className="max-h-64 overflow-y-auto rounded border">
        {listing}
      </div>
      {saving && <Input aria-label={t("fileDialog.fileName")} value={name} onChange={(e) => setName(e.target.value)} />}
      {replacing && <p role="alert" className="text-sm text-destructive">{t("fileDialog.replaceWarning", { name: named })}</p>}
      <DialogFooter className="sm:flex-wrap">
        {footer}
        <Button disabled={!ready} onClick={finish}>{action}</Button>
      </DialogFooter>
    </>
  );
}

/** Renders the first waiting dialog's prompt, or nothing. */
export function FileDialogPrompt() {
  const [queue, setQueue] = useState<FileDialogRequest[]>([]);
  const [sessionFor, setSessionFor] = useState("");
  const picker = useRef<HTMLInputElement>(null);
  const { offered } = useFileDialogLimits();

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
  const inSession = sessionFor === request.id;

  const answer = (reply: Reply) => {
    window.postMessage({ type: "fileDialogAnswer", id: request.id, ...reply }, window.location.origin);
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
        answer({ action: "cancel" });
        return;
      }
    }
    answer({ action: "save", handle });
  };
  const opening = request.mode === "open";
  const fallbackTitle = opening ? t("fileDialog.openTitle") : t("fileDialog.saveTitle");
  const description = opening
    ? t("fileDialog.openDescription")
    : t("fileDialog.saveDescription", { name: request.name });
  let action = t("fileDialog.save");
  if (opening) action = request.directory ? t("fileDialog.chooseFolder") : t("fileDialog.choose");

  const cancel = (
    <>
      <Button variant="outline" onClick={() => answer({ action: "cancel" })}>{t("fileDialog.cancel")}</Button>
      {offered && <Button variant="outline" onClick={() => answer({ action: "never" })}>{t("fileDialog.noMore")}</Button>}
    </>
  );
  return (
    <Dialog open onOpenChange={(open) => { if (!open) answer({ action: "cancel" }); }}>
      <DialogContent className="allow-native-input">
        <DialogHeader>
          <DialogTitle>{request.title || fallbackTitle}</DialogTitle>
          <DialogDescription>{inSession ? t("fileDialog.sessionDescription") : description}</DialogDescription>
        </DialogHeader>
        {inSession && (
          <SessionFiles
            key={request.id}
            request={request}
            onAnswer={answer}
            footer={<>{cancel}<Button variant="outline" onClick={() => setSessionFor("")}>{t("fileDialog.thisComputer")}</Button></>}
          />
        )}
        <input
          ref={picker}
          type="file"
          className="hidden"
          multiple={request.multiple}
          accept={request.accept.join(",") || undefined}
          onChange={(event) => {
            const files = Array.from(event.target.files ?? []);
            event.target.value = "";
            if (files.length) answer({ action: "open", files });
          }}
        />
        {!inSession && (
          <DialogFooter className="sm:flex-wrap">
            {cancel}
            <Button variant="outline" onClick={() => setSessionFor(request.id)}>{t("fileDialog.sessionFiles")}</Button>
            <Button onClick={() => (opening ? picker.current?.click() : void save())}>
              {request.accept_label || action}
            </Button>
          </DialogFooter>
        )}
      </DialogContent>
    </Dialog>
  );
}
