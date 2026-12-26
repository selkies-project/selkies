/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The dictionaries as the client interface takes them: one flat table of
 * dotted keys, since the interface looks a string up by its whole key.
 * @module
 */
import type { Dictionary } from '../translations.ts';

/**
 * Flattens nested dictionaries into one table of dotted keys; a later
 * dictionary's string stands over an earlier one's.
 * @param dictionaries The nested dictionaries, in order.
 * @returns The table.
 */
export function flattenDictionary(...dictionaries: Dictionary[]): Record<string, string> {
  const flat: Record<string, string> = {};
  const walk = (table: Dictionary, prefix: string): void => {
    for (const [key, value] of Object.entries(table)) {
      const name = prefix ? `${prefix}.${key}` : key;
      if (typeof value === 'string') flat[name] = value;
      else if (Array.isArray(value)) value.forEach((entry, index) => { flat[`${name}.${index}`] = entry; });
      else walk(value, name);
    }
  };
  dictionaries.forEach((table) => { walk(table, ''); });
  return flat;
}
