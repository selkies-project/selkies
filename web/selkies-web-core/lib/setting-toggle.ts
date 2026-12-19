/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * An on/off setting a core's module holds by itself, both cores alike: off
 * until the server's settings are there, resolved off the shared ladder on each
 * of their payloads, then set by a dashboard's pick (persisted) or by a
 * server-pushed value (not persisted). The input handler's, which are applied to
 * a handler the core makes anew, are lib/input-toggles.ts.
 * @module
 */
import { resolveBoolean, type ServerSettingEntry, type SettingSpec } from './conditional-settings.ts';

/** Where a core keeps the user's picks. */
export interface StoredPicks {
  /** Reads a stored setting. */
  readStored: (key: string) => string | null;
  /** Persists a pick. */
  store: (key: string, on: boolean) => void;
}

/** The setting as its module and the core use it. */
export interface SettingToggle {
  /** Whether it is on. */
  on: () => boolean;
  /** Takes and persists a dashboard's pick; false for a message that is not this setting's. */
  pick(type: string | undefined, value: unknown): boolean;
  /** Takes the setting where a settings message carries it, persisting nothing. */
  push(settings: Record<string, unknown>): void;
  /** Re-resolves the setting off a `server_settings` payload. */
  resolve(serverSettings: Record<string, ServerSettingEntry>): void;
}

/**
 * Makes a toggle.
 * @param spec The setting.
 * @param message The dashboard message that picks it.
 * @param io Where picks are kept.
 * @param changed Called after each change.
 * @returns The toggle, off.
 */
export function createSettingToggle(spec: SettingSpec, message: string, io: StoredPicks, changed: () => void): SettingToggle {
  let on = false;
  const turn = (to: boolean): void => {
    if (to === on) return;
    on = to;
    changed();
  };
  return {
    on: () => on,
    pick: (type, value) => {
      if (type !== message) return false;
      if (typeof value === 'boolean') {
        io.store(spec.storageKey, value);
        turn(value);
      } else {
        console.warn(`Invalid value received for ${message}:`, value);
      }
      return true;
    },
    push: (settings) => {
      const value = settings[spec.serverKey];
      if (typeof value === 'boolean') turn(value);
    },
    resolve: (serverSettings) => { turn(resolveBoolean(spec, serverSettings, {}, io.readStored)); },
  };
}
