/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The browser tab's title.
 *
 * The tab starts with the page's own `<title>`, which the server sets to the
 * deployment's name (`ui_app_name`, else `ui_title`) where the operator gave
 * one, and which stands where the manifest cannot be fetched. It is named
 * after the web root's `manifest.json` until the server's settings arrive.
 * An operator who set `ui_app_name` or `ui_title` names it from then on, and
 * a manifest answering late does not take that back. Without either the
 * manifest's name stays, so a web root that renames the app in its manifest
 * keeps doing so.
 *
 * The element that takes the session's input carries the same name for a
 * screen reader (`nameStream`).
 * @module
 */

import type { ServerSettingEntry } from './conditional-settings.ts';

let operatorTitle = '';

/** The id a dashboard gives the element whose text tells how the keyboard gets from the stream to it. */
const STREAM_HELP_ID = 'selkies-stream-help';
/** The element that takes the session's input, once it is there. */
let stream: HTMLElement | null = null;

/** Names the tab, and the stream after it. */
function setTitle(title: string): void {
  document.title = title;
  stream?.setAttribute('aria-label', title);
}

/**
 * Names the element that takes the session's input after the tab, described by
 * the dashboard's `selkies-stream-help` while the page holds one.
 * @param element The element.
 */
export function nameStream(element: HTMLElement): void {
  stream = element;
  element.setAttribute('aria-label', document.title);
  element.setAttribute('aria-describedby', STREAM_HELP_ID);
}

/**
 * Names the tab after the manifest, unless the settings already named it.
 */
export function titleFromManifest(): void {
  fetch('manifest.json')
    .then((response: Response) => response.json())
    .then((manifest: { name?: string }) => {
      if (manifest.name && !operatorTitle) {
        setTitle(manifest.name);
      }
    })
    .catch(() => {
    });
}

/**
 * Names the tab after `ui_app_name`, else `ui_title`, the first the operator
 * set.
 * @param settings The server's settings payload.
 */
export function titleFromSettings(settings: Record<string, ServerSettingEntry>): void {
  const title = [settings.ui_app_name, settings.ui_title].find((entry) => entry?.overridden && entry.value);
  if (!title) return;
  operatorTitle = String(title.value);
  setTitle(operatorTitle);
}
