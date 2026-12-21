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
 * @module
 */

import type { ServerSettingEntry } from './conditional-settings.ts';

let operatorTitle = '';

/**
 * Names the tab after the manifest, unless the settings already named it.
 */
export function titleFromManifest(): void {
  fetch('manifest.json')
    .then((response: Response) => response.json())
    .then((manifest: { name?: string }) => {
      if (manifest.name && !operatorTitle) {
        document.title = manifest.name;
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
  document.title = operatorTitle;
}
