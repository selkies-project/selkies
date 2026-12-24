/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Storage for a page whose browser keeps none, or no more. With cookies
 * blocked, and in some frames of another site, `localStorage` and
 * `sessionStorage` throw as they are touched, or are null; a full one throws
 * on a write. The client reads its settings back out of storage to apply them,
 * so a store that lasts as long as the page takes the place of such a one: a
 * visitor loses only what a reload would have remembered.
 *
 * What stops a reload from repeating itself must outlive it all the same
 * (`keepForReload`): where the browser's store does not take it, it rides the
 * page's `history.state`, which `location.reload()` carries.
 *
 * Importing the module replaces a store the browser refuses. An entry point
 * imports it first, since modules read their settings as they load. A full one
 * is replaced by the first write it does not take (`storeItem`).
 * @module
 */

import { fields, isRecord } from './narrow.ts';

/** The two stores a browser has for a page. */
type StoreName = 'localStorage' | 'sessionStorage';

/**
 * Where a stand-in shows the browser's store behind it, null for none. The core
 * and the dashboard are scripts of their own, each with its copy of this
 * module, so the name is one both find.
 */
const BEHIND = Symbol.for('selkies.storage.behind');
/** The entry of `history.state` that holds what `keepForReload` could not store. */
const KEPT = '__selkiesKept';

/**
 * A `Storage` in memory, its items also its own properties as a browser's store
 * has them, save those named like a member of it (`length`, `key`), which
 * would hide the member. Over a full store it starts from the items there and
 * passes every change on, so what is removed frees room and what fits is kept.
 */
class PageStorage implements Storage {
  [name: string]: unknown;
  readonly #items = new Map<string, string>();
  readonly #full: Storage | null;

  /** @param full The store it stands in for, where there is one to read. */
  constructor(full: Storage | null = null) {
    this.#full = full;
    for (let i = 0; full && i < full.length; i++) {
      const name = full.key(i);
      if (name !== null) this.#put(name, full.getItem(name) ?? '');
    }
  }

  get [BEHIND](): Storage | null {
    return this.#full;
  }

  get length(): number {
    return this.#items.size;
  }

  #put(name: string, value: string): void {
    this.#items.set(name, value);
    if (!(name in PageStorage.prototype)) this[name] = value;
  }

  key(index: number): string | null {
    return [...this.#items.keys()][index] ?? null;
  }

  getItem(name: string): string | null {
    return this.#items.get(String(name)) ?? null;
  }

  setItem(name: string, value: string): void {
    this.#put(String(name), String(value));
    try {
      this.#full?.setItem(name, value);
    } catch { /* no room: the item lasts as long as the page */ }
  }

  removeItem(name: string): void {
    this.#items.delete(String(name));
    if (Object.hasOwn(this, name)) Reflect.deleteProperty(this, name);
    this.#full?.removeItem(name);
  }

  clear(): void {
    for (const name of [...this.#items.keys()]) this.removeItem(name);
  }
}

/** Whether the browser refuses the page a store. */
function refused(name: StoreName): boolean {
  try {
    return typeof window[name].length !== 'number';
  } catch {
    return true;
  }
}

/** Puts a page's own store in the place of the browser's. */
function standIn(name: StoreName, why: string, full?: Storage): void {
  console.warn(`Selkies: ${name} is ${why}; what it does not take lasts as long as the page.`);
  Object.defineProperty(window, name, { configurable: true, value: new PageStorage(full) });
}

for (const name of typeof window === 'undefined' ? [] : ['localStorage', 'sessionStorage'] as const) {
  if (refused(name)) standIn(name, 'refused by the browser');
}

/**
 * Stores an item in `localStorage`, or for as long as the page lasts where
 * there is no room.
 * @param key
 * @param value
 */
export function storeItem(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    standIn('localStorage', 'full', window.localStorage);
    window.localStorage.setItem(key, value);
  }
}

/**
 * Whether a store's item is the browser's to keep, so that the page's next load
 * reads it: false where a stand-in alone has it, or nothing does.
 * @param name
 * @param key
 */
export function outlastsPage(name: StoreName, key: string): boolean {
  try {
    const store: Storage & { [BEHIND]?: Storage | null } = window[name];
    const browsers = store[BEHIND] === undefined ? store : store[BEHIND];
    const value = store.getItem(key);
    return value !== null && browsers?.getItem(key) === value;
  } catch {
    return false;
  }
}

/** What the page's `history.state` keeps for its next load. */
function keptInHistory(): Record<string, unknown> {
  try {
    return fields(fields(window.history.state)[KEPT]);
  } catch {
    return {};
  }
}

/** Keeps `value` in `history.state`, or drops the item (null); a state that is not a plain object is its host's and stays. */
function keepInHistory(key: string, value: string | null): void {
  const kept = { ...keptInHistory() };
  if (value === null && !Object.hasOwn(kept, key)) return;
  if (value === null) Reflect.deleteProperty(kept, key);
  else kept[key] = value;
  try {
    const state: unknown = window.history.state;
    if (state !== null && state !== undefined && (!isRecord(state) || Array.isArray(state))) return;
    window.history.replaceState({ ...state, [KEPT]: kept }, '');
  } catch { /* no history: nothing outlives this load */ }
}

/**
 * Stores an item the page's next load must find: in the store named, else in
 * `history.state`.
 * @param name
 * @param key
 * @param value
 */
export function keepForReload(name: StoreName, key: string, value: string): void {
  try {
    if (name === 'localStorage') storeItem(key, value);
    else window[name].setItem(key, value);
  } catch { /* full: the history has it */ }
  keepInHistory(key, outlastsPage(name, key) && window[name].getItem(key) === value ? null : value);
}

/**
 * An item `keepForReload` stored, in this load or an earlier one.
 * @param name
 * @param key
 * @returns Null where there is none.
 */
export function keptForReload(name: StoreName, key: string): string | null {
  const kept = keptInHistory()[key];
  if (typeof kept === 'string') return kept;
  try {
    return window[name].getItem(key);
  } catch {
    return null;
  }
}

/**
 * Drops an item `keepForReload` stored.
 * @param name
 * @param key
 */
export function dropKept(name: StoreName, key: string): void {
  try {
    window[name].removeItem(key);
  } catch { /* nothing there to drop */ }
  keepInHistory(key, null);
}
