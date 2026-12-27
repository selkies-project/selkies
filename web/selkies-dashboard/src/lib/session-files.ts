/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session's files over the file manager's JSON API, for the file manager
 * and the file dialogs' prompt alike.
 * @module
 */
import { sessionAuthHeaders, withSessionToken } from "../../../selkies-web-core/lib/session-token.ts"
import { fields, hasFields, stringOr } from "../../../selkies-web-core/lib/narrow.ts"

/** One entry of a directory listing, as the server's file-manager listing returns it. */
export type FileManagerItem = {
  /** Entry name, the segment on its own. */
  name: string
  /** Path relative to the file-manager root, which the client sends back verbatim. */
  path: string
  /** Whether the entry is a directory, following a symlink the server resolved. */
  is_dir: boolean
  /** Size in bytes, or null for a directory. */
  size: number | null
  /** Modification time as an ISO 8601 string. */
  mtime: string
}

/** A path without the slashes at its ends, which is how the file manager's API takes one. */
export function trimSlashes(path: string): string {
  return path.replace(/^\/+|(?<!\/)\/+$/g, "")
}

/** A reply of the file manager's API: its verdict, and what the route answers with. */
interface ApiReply {
  status?: string
  message?: string
  entries?: FileManagerItem[]
}

/**
 * One call to the file manager's API with the session's credentials: a GET, or
 * a POST of `body` as JSON. Resolves to the reply, or throws its message when
 * the route refuses or fails.
 */
export async function request(url: string, body?: unknown): Promise<ApiReply> {
  const resp = await fetch(url, body === undefined
    ? { credentials: "same-origin", headers: sessionAuthHeaders() }
    : {
        method: "POST",
        credentials: "same-origin",
        headers: sessionAuthHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify(body),
      })
  const reply: unknown = await resp.json().catch(() => null)
  const data = fields(reply)
  if (!resp.ok || data.status !== "ok") {
    throw new Error(stringOr(data.message) || `HTTP ${resp.status}`)
  }
  return { status: "ok", entries: Array.isArray(data.entries) ? data.entries.filter(isFileItem) : undefined }
}

/** Whether a listed entry is one the pane can show. */
function isFileItem(entry: unknown): entry is FileManagerItem {
  return hasFields(entry, { name: "string", path: "string", is_dir: "boolean", size: ["number", "null"], mtime: "string" })
}

/**
 * The entries of `dir`, a path under the file-manager root (`""` for the root
 * itself), as the server lists them.
 */
export async function listSessionFiles(dir: string): Promise<FileManagerItem[]> {
  const url = new URL("api/file-manager/browse", window.location.href)
  if (dir) url.searchParams.set("path", dir)
  return (await request(url.href)).entries || []
}

/**
 * Save the entry at `path`, a path under the file-manager root: a file as
 * itself, a folder, which has no single file to fetch, as an archive.
 *
 * A download is a navigation rather than a fetch, so it cannot carry a header;
 * the query token is what reaches the route in that case. It goes through an
 * anchor's download attribute: a navigation to the same URL fires beforeunload
 * before the request leaves, and the core tears the session down on that event
 * even though the attachment keeps the tab.
 */
export function downloadSessionFile(path: string, directory: boolean): void {
  const segments = path.split("/").map((seg) => encodeURIComponent(seg))
  const anchor = document.createElement("a")
  // Page-relative: the browser resolves it against this page.
  anchor.href = withSessionToken(directory
    ? `api/file-manager/zip?path=${encodeURIComponent(path)}`
    : ["api/files", ...segments].join("/"))
  anchor.download = ""
  document.body.appendChild(anchor)
  anchor.click()
  anchor.remove()
}

/** How many downloads Chromium takes from a page in a burst, dropping the rest without a word, and how long a burst lasts, with some to spare. */
const BURST = 10
const BURST_MS = 1200

/**
 * Save several entries, each a download of its own.
 * @param files The path and kind of each, as `downloadSessionFile` takes them.
 */
export function downloadSessionFiles(files: readonly { path: string; directory: boolean }[]): void {
  files.slice(0, BURST).forEach(({ path, directory }) => downloadSessionFile(path, directory))
  if (files.length > BURST) setTimeout(() => downloadSessionFiles(files.slice(BURST)), BURST_MS)
}
