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
 * page's `history.state`, which `location.reload()` carries, and the next load
 * finds it in the store that stands in. So it stays with the tab, as an item of
 * `sessionStorage` does, until the page writes or removes it.
 *
 * Importing the module replaces a store the browser refuses, or one that did
 * not take what the page's last load kept. An entry point imports it first,
 * since modules read their settings as they load. A full one is replaced by the
 * first write it does not take (`storeItem`).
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
/** The method of a stand-in that changes an item in the page alone. */
const LAY = Symbol.for('selkies.storage.lay');
/** The entry of `history.state` that holds, by store, what `keepForReload` could not store. */
const KEPT = '__selkiesKept';

/** What the page's `history.state` keeps of a store for its next load. */
function keptInHistory(name: StoreName): Record<string, unknown> {
  try {
    return fields(fields(fields(window.history.state)[KEPT])[name]);
  } catch {
    return {};
  }
}

/**
 * Keeps an item in `history.state`: its value, null for one the page finds
 * removed, or nothing (undefined) for what the store itself has. A state that
 * is not a plain object is its host's and stays.
 */
function keepInHistory(name: StoreName, key: string, value?: string | null): void {
  const kept = { ...keptInHistory(name) };
  if (value === undefined && !Object.hasOwn(kept, key)) return;
  if (value === undefined) Reflect.deleteProperty(kept, key);
  else kept[key] = value;
  try {
    const state: unknown = window.history.state;
    if (state !== null && state !== undefined && (!isRecord(state) || Array.isArray(state))) return;
    window.history.replaceState({ ...state, [KEPT]: { ...fields(fields(state)[KEPT]), [name]: kept } }, '');
  } catch { /* no history: nothing outlives this load */ }
}

/**
 * A `Storage` in memory, its items also its own properties as a browser's store
 * has them, save those named like a member of it (`length`, `key`), which
 * would hide the member. Over a full store it starts from the items there and
 * passes every change on, so what is removed frees room and what fits is kept.
 * What the history keeps of the store goes over those items, and is changed or
 * dropped there as the page changes it; written again as it is, as a core does
 * with the settings it reads, it stays the tab's alone.
 */
class PageStorage implements Storage {
  [name: string]: unknown;
  readonly #items = new Map<string, string>();
  readonly #store: StoreName;
  readonly #full: Storage | null;

  /**
   * @param store The store it stands in for.
   * @param full The browser's own, where there is one to read.
   */
  constructor(store: StoreName, full: Storage | null = null) {
    this.#store = store;
    this.#full = full;
    for (let i = 0; full && i < full.length; i++) {
      const name = full.key(i);
      if (name !== null) this.#put(name, full.getItem(name) ?? '');
    }
    for (const [name, value] of Object.entries(keptInHistory(store))) {
      if (typeof value === 'string' || value === null) this.#put(name, value);
    }
  }

  get [BEHIND](): Storage | null {
    return this.#full;
  }

  get length(): number {
    return this.#items.size;
  }

  /** Changes the item in the page: null removes it. */
  #put(name: string, value: string | null): void {
    if (value === null) {
      this.#items.delete(name);
      if (Object.hasOwn(this, name)) Reflect.deleteProperty(this, name);
      return;
    }
    this.#items.set(name, value);
    if (!(name in PageStorage.prototype)) this[name] = value;
  }

  [LAY](name: string, value: string | null): void {
    this.#put(name, value);
    keepInHistory(this.#store, name, value);
  }

  key(index: number): string | null {
    return [...this.#items.keys()][index] ?? null;
  }

  getItem(name: string): string | null {
    return this.#items.get(String(name)) ?? null;
  }

  setItem(name: string, value: string): void {
    const kept = keptInHistory(this.#store);
    if (kept[name] === String(value) && this.getItem(name) === String(value)) return;
    this.#put(String(name), String(value));
    try {
      this.#full?.setItem(name, value);
    } catch { /* no room: the item lasts as long as the page */ }
    if (!Object.hasOwn(kept, name)) return;
    keepInHistory(this.#store, name, this.#full?.getItem(name) === String(value) ? undefined : String(value));
  }

  removeItem(name: string): void {
    this.#put(String(name), null);
    this.#full?.removeItem(name);
    keepInHistory(this.#store, name);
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
  Object.defineProperty(window, name, { configurable: true, value: new PageStorage(name, full) });
}

for (const name of typeof window === 'undefined' ? [] : ['localStorage', 'sessionStorage'] as const) {
  if (refused(name)) standIn(name, 'refused by the browser');
  else if (Object.keys(keptInHistory(name)).length > 0 && !(BEHIND in window[name])) standIn(name, 'full', window[name]);
}

/** Writes an item, over a store that stands in where the browser's has no room for it. */
function write(name: StoreName, key: string, value: string): void {
  try {
    window[name].setItem(key, value);
  } catch {
    standIn(name, 'full', window[name]);
    window[name].setItem(key, value);
  }
}

/**
 * Stores an item in `localStorage`, or for as long as the page lasts where
 * there is no room.
 * @param key
 * @param value
 */
export function storeItem(key: string, value: string): void {
  write('localStorage', key, value);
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

/**
 * Stores an item the page's next load must find: in the store named, else in
 * `history.state`.
 * @param name
 * @param key
 * @param value
 */
export function keepForReload(name: StoreName, key: string, value: string): void {
  write(name, key, value);
  keepInHistory(name, key, outlastsPage(name, key) ? undefined : value);
}

/**
 * Changes an item for this tab alone, reloads included, whatever the browser's
 * store has of it staying there for the next visit.
 * @param name
 * @param key
 * @param value Null for an item the tab finds removed.
 */
export function keepInTab(name: StoreName, key: string, value: string | null): void {
  if (!(BEHIND in window[name])) standIn(name, 'full', window[name]);
  const store: Storage & { [LAY]?: (key: string, value: string | null) => void } = window[name];
  store[LAY]?.(key, value);
}

/**
 * Ends what `keepInTab` keeps of an item, which the page goes on reading as it
 * is: the next value stored is the browser's to keep, the same one too.
 * @param name
 * @param key
 */
export function endInTab(name: StoreName, key: string): void {
  if (BEHIND in window[name]) keepInHistory(name, key);
}

/**
 * An item `keepForReload` stored, in this load or an earlier one.
 * @param name
 * @param key
 * @returns Null where there is none.
 */
export function keptForReload(name: StoreName, key: string): string | null {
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
}
