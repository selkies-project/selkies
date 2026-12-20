/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The input handler's on/off settings, which both cores carry alike. Each is
 * resolved off the shared ladder on every settings payload, then set by a
 * dashboard pick (persisted) or a server-pushed value (not persisted, so a
 * later server-side change stays re-pushable), and applied to the input
 * handler on every change and to every handler the core makes. A setting of
 * two named values (`ime_preedit`) is a toggle too: the handler is told
 * whether it holds the one that turns its behavior on, and a pick is stored
 * as the name, as the server's payload carries it.
 * @module
 */

import type { Input } from './input.ts';
import {
  resolveSpec, IME_PREEDIT_MODES, IME_PREEDIT_SPEC, KEYBOARD_KEYS_ONLY_SPEC, MAC_CMD_AS_CTRL_SPEC,
  MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC, MAC_OPTION_AS_ALT_SPEC, RAW_POINTER_MOTION_SPEC, type ServerSettingEntry,
  type SettingSpec,
} from './conditional-settings.ts';
import { isMacDesktop } from './util.ts';

/** The input handler's setters the toggles are applied through. */
type ToggleSetter = 'setRawPointerMotion' | 'setMacCmdAsCtrl' | 'setMacCtrlClickAsRightClick' | 'setKeysOnly'
  | 'setMacOptionAsAlt' | 'setPreeditOnPage';

/** A toggle: its setting, the dashboard message that picks it, and the handler's setter. */
interface InputToggle {
  spec: SettingSpec;
  message: string;
  setter: ToggleSetter;
  /** For a setting of two named values, its value when on and when off; a boolean setting has none. */
  named?: readonly [on: string, off: string];
}

/** Every toggle, in the order a handler is given them. */
export const INPUT_TOGGLES: readonly InputToggle[] = [
  { spec: RAW_POINTER_MOTION_SPEC, message: 'setRawPointerMotion', setter: 'setRawPointerMotion' },
  { spec: MAC_CMD_AS_CTRL_SPEC, message: 'setMacCmdAsCtrl', setter: 'setMacCmdAsCtrl' },
  { spec: MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC, message: 'setMacCtrlClickAsRightClick', setter: 'setMacCtrlClickAsRightClick' },
  { spec: KEYBOARD_KEYS_ONLY_SPEC, message: 'setKeyboardKeysOnly', setter: 'setKeysOnly' },
  { spec: IME_PREEDIT_SPEC, message: 'setImePreedit', setter: 'setPreeditOnPage',
    named: [IME_PREEDIT_MODES[1], IME_PREEDIT_MODES[0]] },
  { spec: MAC_OPTION_AS_ALT_SPEC, message: 'setMacOptionAsAlt', setter: 'setMacOptionAsAlt' },
];

/**
 * Whether a toggle's setting holds its on value.
 * @param toggle The toggle.
 * @param value The setting's value, as resolved, pushed or picked.
 * @returns True for the on value; a boolean setting reads `true` alone.
 */
function isOn(toggle: InputToggle, value: unknown): boolean {
  return toggle.named ? value === toggle.named[0] : value === true;
}

/**
 * Whether a value is one a toggle's setting takes.
 * @param toggle The toggle.
 * @param value A dashboard pick.
 * @returns True for a boolean where the setting is a boolean, or for one of the two names of a named setting.
 */
function isValue(toggle: InputToggle, value: unknown): value is boolean | string {
  return toggle.named ? toggle.named.some((name) => name === value) : typeof value === 'boolean';
}

/** A core's toggles. */
export interface InputToggles {
  /** Sets a toggle without applying it, before the core has a handler. */
  seed(key: string, on: boolean): void;
  /** Applies every toggle to the handler. */
  applyAll(): void;
  /** Takes and persists a dashboard pick; false for a message that is no toggle's. */
  pick(type: string | undefined, value: unknown): boolean;
  /** Takes the toggles a settings message carries, persisting none. */
  push(settings: Record<string, unknown>): void;
  /** Re-resolves every toggle off a `server_settings` payload, applying the ones that changed. */
  resolve(serverSettings: Record<string, ServerSettingEntry>): void;
}

/**
 * A core's toggles, each at its setting's default until seeded, picked,
 * pushed or resolved.
 * @param io The core's input handler, while it has one, and its stored settings.
 * @param io.handler The input handler, or null before the core makes one.
 * @param io.readStored Reads a stored setting.
 * @param io.store Persists a pick: a boolean, or the name a setting of two named values holds.
 * @returns The toggles.
 */
export function createInputToggles(io: {
  handler: () => Pick<Input, ToggleSetter> | null | undefined;
  readStored: (key: string) => string | null;
  store: (key: string, value: boolean | string) => void;
}): InputToggles {
  const values = new Map(INPUT_TOGGLES.map((toggle) => [toggle.spec.serverKey, isOn(toggle, toggle.spec.fallback)]));
  const take = (toggle: InputToggle, on: boolean): void => {
    values.set(toggle.spec.serverKey, on);
    io.handler()?.[toggle.setter](on);
  };
  return {
    seed: (key, on) => { values.set(key, on); },
    applyAll: () => {
      for (const toggle of INPUT_TOGGLES) take(toggle, values.get(toggle.spec.serverKey) === true);
    },
    pick: (type, value) => {
      const toggle = INPUT_TOGGLES.find((candidate) => candidate.message === type);
      if (!toggle) return false;
      if (isValue(toggle, value)) {
        io.store(toggle.spec.storageKey, value);
        take(toggle, isOn(toggle, value));
      } else {
        console.warn(`Invalid value received for ${toggle.message}:`, value);
      }
      return true;
    },
    push: (settings) => {
      for (const toggle of INPUT_TOGGLES) {
        const value = settings[toggle.spec.serverKey];
        if (value !== undefined) take(toggle, toggle.named ? isOn(toggle, value) : !!value);
      }
    },
    resolve: (serverSettings) => {
      for (const toggle of INPUT_TOGGLES) {
        const on = isOn(toggle, resolveSpec(toggle.spec, serverSettings,
          { macDesktop: isMacDesktop(), allowedImePreedit: serverSettings.ime_preedit?.allowed }, io.readStored));
        if (on !== values.get(toggle.spec.serverKey)) take(toggle, on);
      }
    },
  };
}
