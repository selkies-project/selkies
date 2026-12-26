/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Writes the dictionaries the native client reads,
 * `crates/selkies-ui/locales/<locale>.json`, from the dashboard's and the
 * client interface's own: one flat table of dotted keys per locale, sorted, a
 * key the locale lacks left out. `--check` writes nothing and fails where a
 * file differs from what it would write.
 * @module
 */
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { flattenDictionary } from './src/rust-ui/dictionary.ts';
import { clientTranslations } from './src/translations-client.ts';
import { translations } from './src/translations.ts';

const target = join(dirname(fileURLToPath(import.meta.url)), '../../crates/selkies-ui/locales');
const check = process.argv.includes('--check');
let stale = 0;

mkdirSync(target, { recursive: true });
for (const locale of Object.keys(translations)) {
  const entries = Object.entries(flattenDictionary(translations[locale], clientTranslations[locale] ?? {}));
  entries.sort(([a], [b]) => (a < b ? -1 : 1));
  const text = `${JSON.stringify(Object.fromEntries(entries), null, 1)}\n`;
  const path = join(target, `${locale}.json`);
  if (!check) {
    writeFileSync(path, text);
    continue;
  }
  let have = '';
  try {
    have = readFileSync(path, 'utf8');
  } catch {
    // Counted as stale below.
  }
  if (have !== text) {
    console.error(`${path} is stale: run npm run locales in web/selkies-dashboard`);
    stale += 1;
  }
}
process.exitCode = stale > 0 ? 1 : 0;
