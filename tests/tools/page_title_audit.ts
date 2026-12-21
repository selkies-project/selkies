/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The browser tab's title (`lib/page-title.ts`): the page's own `<title>`,
 * which the server names after the deployment, stands until the manifest or
 * the server's settings name the tab, and a failed manifest fetch leaves it;
 * `ui_app_name` names the tab over `ui_title`, and left blank or unset leaves
 * it to `ui_title`; a manifest answering after the settings does not take
 * their name back. A stand-in `document` carries the title and a stand-in
 * `fetch` answers the manifest when a case says.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { type StandIn, freshModule, standIn } from './stand_in.ts';

/** The module under audit, as each load of it is typed. */
type TitleModule = typeof import('../../web/selkies-web-core/lib/page-title.ts');

const MODULE = '../../web/selkies-web-core/lib/page-title.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [page-title] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

const page = { title: '' } satisfies StandIn<Document>;
Object.assign(globalThis, { document: page });

/** Settles the pending manifest fetch: with a manifest naming the app, or failed for `null`. */
let answer: (name: string | null) => void = () => {};
globalThis.fetch = () => new Promise<Response>((resolve, reject) => {
  answer = (name) => {
    if (name === null) reject(new Error('offline'));
    else resolve(standIn<Response>({ json: () => Promise.resolve({ name }) }));
  };
});

/** Lets the fetch's handlers run. */
const settle = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 0); });

let variant = 0;

/** A fresh instance of the module, with no title named by settings yet. */
async function load(): Promise<TitleModule> {
  return freshModule<TitleModule>(await import(`${MODULE}?variant=${variant++}`), ['titleFromManifest', 'titleFromSettings']);
}

/**
 * The server's payload for the two names: a string as the operator gave it,
 * `null` for one left unset. The server reads a blank value as unset, keeping
 * the default and saying it was not overridden.
 */
function payload(appName: string | null, uiTitle: string | null): Record<string, ServerSettingEntry> {
  const entry = (given: string | null, fallback: string): ServerSettingEntry => {
    const overridden = given !== null && given.trim() !== '';
    return { value: overridden ? given : fallback, overridden };
  };
  return { ui_app_name: entry(appName, ''), ui_title: entry(uiTitle, 'Selkies') };
}

{
  const title = await load();
  page.title = 'Desk';
  title.titleFromManifest();
  check("the page's own title stands while the manifest is fetched", page.title === 'Desk', page.title);
  answer(null);
  await settle();
  check("a failed manifest fetch leaves the page's own title", page.title === 'Desk', page.title);
}

{
  const title = await load();
  page.title = 'Selkies';
  title.titleFromManifest();
  answer('Kiosk');
  await settle();
  check("without a name in the settings the manifest's names the tab", page.title === 'Kiosk', page.title);
  title.titleFromSettings(payload(null, null));
  check('settings that name nothing leave it', page.title === 'Kiosk', page.title);
}

{
  const title = await load();
  page.title = 'Desk';
  title.titleFromManifest();
  title.titleFromSettings(payload('Desk', 'Board'));
  check('ui_app_name names the tab over ui_title', page.title === 'Desk', page.title);
  answer('Kiosk');
  await settle();
  check('a manifest answering later does not take the name back', page.title === 'Desk', page.title);
}

for (const [label, appName] of [['blank', '  '], ['unset', null]] as const) {
  const title = await load();
  page.title = 'Board';
  title.titleFromManifest();
  title.titleFromSettings(payload(appName, 'Board'));
  answer('Kiosk');
  await settle();
  check(`ui_app_name ${label}: ui_title names the tab`, page.title === 'Board', page.title);
}

console.log(`[page-title] ${passed}/${passed + failed} passed`);
process.exit(failed ? 1 : 0);
