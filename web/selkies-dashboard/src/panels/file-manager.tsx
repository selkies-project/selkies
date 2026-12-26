/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

"use client"

import * as React from "react"
import {
  CornerLeftUp,
  Download,
  Eye,
  EyeOff,
  File as FileIcon,
  Folder,
  FolderPlus,
  Grid2X2,
  List,
  Rows3,
  UploadCloud,
} from "lucide-react"

import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { cn } from "@/lib/utils"
import { toast } from "sonner"
import { onCoreMessage } from "@/utils"
import { tn } from "@/i18n"

import { fields, messageOf } from "../../../selkies-web-core/lib/narrow.ts"
import { type FileManagerItem, downloadSessionFile, listSessionFiles, request } from "@/lib/session-files"

/** How the pane lays a directory out, chosen by the view switcher. */
type FileManagerView = "details" | "list" | "cards"

/** Why a listing failed, by directory path; shown over that directory alone. */
type Failures = Record<string, string>

/** The failures with one directory's dropped. */
const without = (failures: Failures, dir: string): Failures =>
  Object.fromEntries(Object.entries(failures).filter(([failed]) => failed !== dir))

/** Listings by directory path, `""` being the file-manager root; one still on its way, or that failed, has none. */
type Listings = Record<string, FileManagerItem[]>

function normalizePath(path: string): string {
  if (!path || path === "/") return ""
  return path.replace(/^\/+|(?<!\/)\/+$/g, "")
}

function getParentPath(path: string): string {
  const normalized = normalizePath(path)
  if (!normalized) return ""
  const parts = normalized.split("/")
  return parts.slice(0, -1).join("/")
}

function getPathParts(path: string): string[] {
  const normalized = normalizePath(path)
  return normalized ? normalized.split("/") : []
}

function formatBytes(bytes: number | null): string {
  if (bytes === null) return "--"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let value = bytes
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit += 1
  }
  return `${value.toFixed(unit ? 1 : 0)} ${units[unit]}`
}

function formatDate(iso: string): string {
  try {
    return new Date(iso).toLocaleString()
  } catch {
    return "--"
  }
}

interface FileManagerProps {
  /** Whether the session may change the listing (upload, mkdir). */
  canUpload?: boolean
  /** Whether files may be fetched. */
  allowDownload?: boolean
  className?: string
  /** Translator for the row labels, dialog text and toasts. */
  t?: (key: string, vars?: Record<string, unknown>) => string
}


/**
 * The file manager over the JSON file API: one directory at a time, in whichever
 * of the three layouts the user picked, with the upload and mkdir actions in the
 * header and a download on every row. The breadcrumb and the back button move
 * between directories; `cwd` is the one on screen and the one uploads and new
 * folders land in, and its listing is fetched the first time it is opened.
 *
 * A row is one truncating line with its controls beside it, so a phone's width
 * stays usable: the details table drops its size column below `sm` and its
 * modification time below `lg`, and the row's actions become icon-only buttons
 * below `sm`. Nothing here needs a fixed-width grid track, which is what used to
 * make the columns collide.
 *
 * Those columns are hidden with `max-sm:hidden` and `max-lg:hidden` rather than
 * `hidden sm:block`. Both cores inject a stylesheet of their own that carries an
 * unscoped `.hidden { display: none !important }`, which outranks every Tailwind
 * variant that would reveal the column; a `max-*` variant never puts the `hidden`
 * class on the element, so nothing here depends on that rule being scoped.
 *
 * @param props The permissions, translator and class name.
 */
export function FileManager({
  canUpload = true,
  allowDownload = true,
  className,
  t = (key) => key,
}: FileManagerProps) {
  const [listings, setListings] = React.useState<Listings>({})
  const [cwd, setCwd] = React.useState("")
  const [view, setView] = React.useState<FileManagerView>("details")
  const [showHidden, setShowHidden] = React.useState(false)
  const [failures, setFailures] = React.useState<Failures>({})

  const [newFolderOpen, setNewFolderOpen] = React.useState(false)
  const [newFolderName, setNewFolderName] = React.useState("")
  const folderNameRef = React.useRef<HTMLInputElement>(null)

  const apiBase = React.useMemo(() => new URL("api/file-manager", window.location.href).href, [])

  /** Lists a directory; one that fails says so in its own place, whichever is on screen by then. */
  const load = React.useCallback(
    async (dir: string) => {
      setFailures((prev) => without(prev, dir))
      try {
        const entries = await listSessionFiles(dir)
        setListings((prev) => ({ ...prev, [dir]: entries }))
      } catch (e) {
        setFailures((prev) => ({ ...prev, [dir]: messageOf(e) || String(e) }))
      }
    },
    []
  )

  React.useEffect(() => {
    let live = true
    listSessionFiles("").then(
      (entries) => {
        if (!live) return
        setListings((prev) => ({ ...prev, "": entries }))
      },
      (e: Error) => {
        if (!live) return
        setFailures((prev) => ({ ...prev, "": e?.message || String(e) }))
      }
    )
    return () => {
      live = false
    }
  }, [])

  /** Opens a directory's listing the first time it is asked for. */
  const ensureLoaded = React.useCallback(
    (dir: string) => {
      if (!Object.hasOwn(listings, dir)) void load(dir)
    },
    [listings, load]
  )

  /** Re-reads the root and the directory the pane is showing. */
  const refresh = React.useCallback(async () => {
    await Promise.all(["", cwd].map((dir) => load(dir)))
  }, [cwd, load])

  // An upload that ends shows in the listing without a manual refresh.
  React.useEffect(() => onCoreMessage((message) => {
    if (message.type === "fileUpload" && fields(message.payload).status === "end") {
      void refresh()
    }
  }), [refresh])

  /** Shows the directory at `path`, fetching its listing the first time. */
  const navigateTo = React.useCallback(
    (path: string) => {
      setCwd(path)
      ensureLoaded(path)
    },
    [ensureLoaded]
  )

  const post = (action: string, body: unknown) => request(`${apiBase}/${action}`, body)

  // A file's name is not its download: the row's Download button is, so a
  // click on a file does nothing rather than saving it, and a click on a
  // folder is what opens it.
  const handleOpenItem = React.useCallback(
    (item: FileManagerItem) => {
      if (item.is_dir) navigateTo(item.path)
    },
    [navigateTo]
  )

  const handleDownload = React.useCallback(
    (item: FileManagerItem) => downloadSessionFile(item.path, item.is_dir),
    []
  )

  const handleCreateFolder = async () => {
    const name = newFolderName.trim()
    if (!name) return

    const target = cwd ? `${cwd}/${name}` : name
    try {
      await post("mkdir", { path: target })
      setNewFolderOpen(false)
      setNewFolderName("")
      await refresh()
      toast.success(t("files.folderCreated", { name }))
    } catch (e) {
      toast.error(t("files.folderCreateFailed", { error: messageOf(e) || String(e) }))
    }
  }

  // The core's uploader runs the transfer, so its progress shows in the
  // dashboard's upload notifications like any other; the request names the
  // folder on screen, which is where the picked files go.
  const handleUpload = () => {
    window.dispatchEvent(new CustomEvent("requestFileUpload", { detail: { directory: cwd } }))
  }

  /**
   * A directory's entries with the hidden ones dropped, unless the header's
   * toggle has asked for them. The leading dot is the filesystem's own name for
   * an entry nobody meant to see, so the manager hides them by default and says
   * so on the toggle; a session rooted at a home directory would otherwise open
   * on its dotfiles rather than its documents.
   */
  const visible = React.useCallback(
    (items: FileManagerItem[] | undefined): FileManagerItem[] =>
      (items || []).filter((item) => showHidden || !item.name.startsWith(".")),
    [showHidden]
  )

  const pathParts = getPathParts(cwd)
  const listed = Object.hasOwn(listings, cwd)
  const entries = visible(listed ? listings[cwd] : [])
  const error = Object.hasOwn(failures, cwd) ? failures[cwd] : ""

  return (
    <div className={cn("flex h-full flex-col overflow-hidden rounded-md border bg-card", className)}>
      {/* Header */}
      <div className="shrink-0 border-b p-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex min-w-0 items-center gap-2">
            {/* Up to the parent folder, offered only where there is one. */}
            {cwd && (
              <Button
                type="button"
                variant="ghost"
                size="icon"
                title={t("files.goBack")}
                onClick={() => navigateTo(getParentPath(cwd))}
              >
                <CornerLeftUp className="h-4 w-4" />
                <span className="sr-only">{t("files.goBack")}</span>
              </Button>
            )}
            <nav aria-label={t("files.rootLabel")} className="flex min-w-0 flex-wrap items-center gap-1 text-sm font-medium">
              <button
                type="button"
                className="shrink-0 rounded px-1 py-0.5 outline-none hover:bg-muted focus-visible:ring-3 focus-visible:ring-ring"
                onClick={() => navigateTo("")}
              >
                {t("files.rootLabel")}
              </button>
              {pathParts.map((part, index) => (
                <React.Fragment key={`${part}-${index}`}>
                  <span className="text-muted-foreground">/</span>
                  <button
                    type="button"
                    className="min-w-0 truncate rounded px-1 py-0.5 outline-none hover:bg-muted focus-visible:ring-3 focus-visible:ring-ring"
                    onClick={() => navigateTo(pathParts.slice(0, index + 1).join("/"))}
                  >
                    {part}
                  </button>
                </React.Fragment>
              ))}
            </nav>
          </div>
          <div className="flex items-center gap-2">
            {canUpload && (
              <>
                {/* Icon-only below sm, where the label would cost more width
                    than the row has; aria-label keeps the name either way. */}
                <Button
                  size="sm"
                  variant="outline"
                  aria-label={t("files.newFolder")}
                  title={t("files.newFolder")}
                  onClick={() => setNewFolderOpen(true)}
                >
                  <FolderPlus className="h-4 w-4" />
                  <span className="max-sm:hidden">{t("files.newFolder")}</span>
                </Button>
                <Button
                  size="sm"
                  aria-label={t("files.upload")}
                  title={t("files.upload")}
                  onClick={handleUpload}
                >
                  <UploadCloud className="h-4 w-4" />
                  <span className="max-sm:hidden">{t("files.upload")}</span>
                </Button>
              </>
            )}
          </div>
        </div>
        {/* The count and the two view controls share the second row, so the
            first row keeps only the path and the actions that change it and a
            narrow viewport has one row of each to wrap. */}
        <div className="mt-2 flex items-center justify-between gap-3">
          <span aria-live="polite" className="pl-10 text-xs text-muted-foreground">
            {tn("files.itemCount", entries.length)}
          </span>
          <div className="flex items-center gap-1">
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-pressed={showHidden}
              title={showHidden ? t("files.hideHidden") : t("files.showHidden")}
              onClick={() => setShowHidden((shown) => !shown)}
            >
              {showHidden ? <Eye className="h-4 w-4" /> : <EyeOff className="h-4 w-4" />}
              <span className="sr-only">{t("files.showHidden")}</span>
            </Button>
            <div className="flex rounded-md border bg-background p-0.5">
              {(
                [
                  { value: "details" as const, icon: Rows3, label: t("files.viewDetails") },
                  { value: "list" as const, icon: List, label: t("files.viewList") },
                  { value: "cards" as const, icon: Grid2X2, label: t("files.viewCards") },
                ]
              ).map((item) => {
                const Icon = item.icon
                return (
                  <Button
                    key={item.value}
                    variant={view === item.value ? "secondary" : "ghost"}
                    size="icon-sm"
                    aria-pressed={view === item.value}
                    onClick={() => setView(item.value)}
                  >
                    <Icon className="h-4 w-4" />
                    <span className="sr-only">{item.label}</span>
                  </Button>
                )
              })}
            </div>
          </div>
        </div>
      </div>

      {/* Error Display */}
      {error && (
        <div role="alert" className="shrink-0 border-b bg-destructive/10 px-4 py-2 text-sm text-destructive">
          {error}
        </div>
      )}

      <div className="thin-scroll min-h-0 flex-1 overflow-y-auto">
        {/* The column is what centres the loading and empty states when the
            listing is short, and what grows with it when it is not. */}
        <div className="flex min-h-full flex-col p-3">
        {!listed ? !error && (
          <div className="flex flex-1 items-center justify-center text-muted-foreground">
            {t("files.loading")}
          </div>
        ) : entries.length === 0 ? (
          <div className="flex flex-1 items-center justify-center rounded-md border border-dashed px-4 py-10 text-center text-sm text-muted-foreground">
            {t("files.emptyFolder")}
          </div>
        ) : view === "details" ? (
          <div className="overflow-hidden rounded-md border">
            <div className="grid grid-cols-[minmax(0,1fr)_2rem] gap-3 border-b bg-muted/30 px-3 py-2 text-xs font-medium text-muted-foreground sm:grid-cols-[minmax(0,1fr)_5rem_2rem] lg:grid-cols-[minmax(0,1fr)_5rem_10rem_2rem]">
              <div>{t("files.name")}</div>
              <div className="max-sm:hidden">{t("files.size")}</div>
              <div className="max-lg:hidden">{t("files.modified")}</div>
              <div />
            </div>
            {entries.map((file) => (
              <FileRow
                key={file.path}
                file={file}
                view="details"
                allowDownload={allowDownload}
                t={t}
                onOpen={handleOpenItem}
                onDownload={handleDownload}
              />
            ))}
          </div>
        ) : (
          <div className={cn("grid gap-2", view === "cards" && "sm:grid-cols-2 lg:grid-cols-3")}>
            {entries.map((file) => (
              <FileRow
                key={file.path}
                file={file}
                view={view}
                allowDownload={allowDownload}
                t={t}
                onOpen={handleOpenItem}
                onDownload={handleDownload}
              />
            ))}
          </div>
        )}
        </div>
      </div>

      {/* New Folder Dialog */}
      <Dialog open={newFolderOpen} onOpenChange={setNewFolderOpen}>
        {/* The dialog moves the focus itself: an autofocus ahead of it would leave it no opener to go back to. */}
        <DialogContent initialFocus={folderNameRef} className="allow-native-input sm:max-w-md">
          <DialogHeader>
            <DialogTitle>{t("files.newFolderTitle")}</DialogTitle>
            <DialogDescription>
              {t("files.newFolderDescription", { path: cwd || t("files.rootLabel") })}
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <Label htmlFor="folder-name">{t("files.folderName")}</Label>
            <Input
              id="folder-name"
              ref={folderNameRef}
              value={newFolderName}
              onChange={(e) => setNewFolderName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault()
                  void handleCreateFolder()
                }
              }}
              placeholder={t("files.folderNamePlaceholder")}
            />
          </div>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setNewFolderOpen(false)}>
              {t("files.cancel")}
            </Button>
            <Button
              type="button"
              onClick={handleCreateFolder}
              disabled={!newFolderName.trim()}
            >
              {t("files.create")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

    </div>
  )
}
interface FileRowProps {
  /** The entry the row shows. */
  file: FileManagerItem
  /** Which layout the row is drawn in. */
  view: FileManagerView
  /** Whether files may be fetched. */
  allowDownload: boolean
  /** Translator for the row's labels. */
  t: (key: string, vars?: Record<string, unknown>) => string
  /** Called with the entry: a folder opens it; a file's name is not its download. */
  onOpen: (item: FileManagerItem) => void
  /** Called with the entry to download it: a file as itself, a folder as an archive. */
  onDownload: (item: FileManagerItem) => void
}

/**
 * One entry of the pane's directory, in the details table or as a card.
 *
 * The details table's columns are per-breakpoint rather than fixed: the name
 * truncates and the size appears from `sm` and the modification time from `lg`,
 * so the row never needs more width than the viewport has. Below `sm` it is the
 * name and the download button, which is all a phone can usefully show.
 *
 * The trailing column is pinned to the download button's width, and the header
 * repeats the same template with an empty cell there: left `auto`, the header's
 * empty cell would collapse the track and every label would sit a button's width
 * right of the values under it.
 *
 * @param props The entry, the layout, whether files may be fetched, and the
 *     two things the row can be asked to do.
 */
function FileRow({ file, view, allowDownload, t, onOpen, onDownload }: FileRowProps) {
  const Icon = file.is_dir ? Folder : FileIcon
  const nameId = React.useId()

  // Every row carries the button, named with the file it is for: a file's downloads that file, a folder's
  // downloads the folder as an archive. The row's own click is the navigation,
  // so the button is what keeps the download from depending on knowing a row
  // is clickable.
  const download = allowDownload ? (
    <Button
      variant="ghost"
      size="icon-sm"
      aria-label={t("files.download")}
      id={`${nameId}-download`}
      aria-labelledby={`${nameId}-download ${nameId}`}
      title={t("files.download")}
      className="relative"
      onClick={() => onDownload(file)}
    >
      <Download className="h-4 w-4" />
    </Button>
  ) : (
    <div />
  )

  if (view === "details") {
    return (
      <div className="relative grid grid-cols-[minmax(0,1fr)_2rem] items-center gap-3 border-b px-3 py-2 last:border-b-0 hover:bg-muted/50 sm:grid-cols-[minmax(0,1fr)_5rem_2rem] lg:grid-cols-[minmax(0,1fr)_5rem_10rem_2rem]">
        {/* The overlay is what makes the whole row the target: the name button is
            the only focusable control, but it reaches past its own column to the
            row's edges, so the size and modification columns are not dead. The
            download button sits above it and keeps its own clicks. */}
        <button
          type="button"
          onClick={() => onOpen(file)}
          className="flex min-w-0 items-center gap-2 text-left after:absolute after:inset-0 after:content-['']"
        >
          <Icon className="h-4 w-4 shrink-0 text-muted-foreground" {...(file.is_dir ? { role: "img", "aria-label": t("files.folderLabel") } : {})} />
          <span id={nameId} className="truncate text-sm font-medium">{file.name}</span>
        </button>
        <div className="max-sm:hidden text-xs text-muted-foreground">{formatBytes(file.size)}</div>
        <div className="max-lg:hidden text-xs text-muted-foreground">{formatDate(file.mtime)}</div>
        {download}
      </div>
    )
  }

  return (
    <div className="flex items-center gap-3 rounded-md border bg-background p-3 hover:bg-muted/50">
      <button
        type="button"
        onClick={() => onOpen(file)}
        className="flex min-w-0 flex-1 items-center gap-3 text-left"
      >
        <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-md border bg-muted/40">
          <Icon className="h-4 w-4 text-muted-foreground" />
        </div>
        <div className="min-w-0">
          <div id={nameId} className="truncate text-sm font-medium">{file.name}</div>
          <div className="mt-1 text-xs text-muted-foreground">
            {file.is_dir ? t("files.folderLabel") : formatBytes(file.size)} · {formatDate(file.mtime)}
          </div>
        </div>
      </button>
      {download}
    </div>
  )
}





