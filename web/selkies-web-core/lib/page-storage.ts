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
 * Importing the module replaces a store the browser refuses. An entry point
 * imports it first, since modules read their settings as they load. A full one
 * is replaced by the first write it does not take (`storeItem`).
 * @module
 */

/**
 * A `Storage` in memory, its items its own properties as a browser's store has
 * them. Over a full store it starts from the items there and passes every
 * change on, so what is removed frees room and what fits is kept.
 */
class PageStorage implements Storage {
  [name: string]: unknown;
  readonly #full: Storage | null;

  /** @param full The store it stands in for, where there is one to read. */
  constructor(full: Storage | null = null) {
    this.#full = full;
    for (const name of full ? Object.keys(full) : []) this[name] = full?.getItem(name);
  }

  get length(): number {
    return Object.keys(this).length;
  }

  key(index: number): string | null {
    return Object.keys(this)[index] ?? null;
  }

  getItem(name: string): string | null {
    return Object.hasOwn(this, name) ? String(this[name]) : null;
  }

  setItem(name: string, value: string): void {
    this[name] = String(value);
    try {
      this.#full?.setItem(name, value);
    } catch { /* no room: the item lasts as long as the page */ }
  }

  removeItem(name: string): void {
    Reflect.deleteProperty(this, name);
    this.#full?.removeItem(name);
  }

  clear(): void {
    for (const name of Object.keys(this)) this.removeItem(name);
  }
}

/** Whether the browser refuses the page a store. */
function refused(name: 'localStorage' | 'sessionStorage'): boolean {
  try {
    return typeof window[name].length !== 'number';
  } catch {
    return true;
  }
}

/** Puts a page's own store in the place of the browser's. */
function standIn(name: 'localStorage' | 'sessionStorage', why: string, full?: Storage): void {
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
