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
import { sessionAuthHeaders } from "../../../selkies-web-core/lib/session-token.ts"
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
