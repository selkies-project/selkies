/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The page under a phone's notch and home indicator.
 *
 * The browser keeps a page clear of them unless its viewport tag says
 * `viewport-fit=cover`. The Rust interface keeps its own controls out of the
 * insets, so it takes the whole screen; the layouts and the stream do not know
 * the insets, and a page without the interface is left as the browser lays it.
 * @module
 */

/** What the viewport tag gains. */
const COVER = ', viewport-fit=cover';

/**
 * Has the page reach under them.
 * @param page The document.
 * @returns What puts the viewport tag back.
 */
export function coverCutouts(page: Pick<Document, 'querySelector'>): () => void {
  const tag = page.querySelector<HTMLMetaElement>('meta[name="viewport"]');
  if (!tag) return () => {};
  const before = tag.content;
  tag.content = before + COVER;
  return () => { tag.content = before; };
}
