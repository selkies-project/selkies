/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Settings a tab holds in place of its user's picks: what a fallback chose (the
 * WebSockets core's encoder fallbacks and crash ladder), and what a display the
 * page shares with another one streams with (`display_settings`). A held value
 * is stored where the pick is, so the settings payloads and the dashboard
 * read it, and the pick it replaces is kept under `<key>_pick` (empty for none);
 * the tab is marked in its own sessionStorage, so its reloads keep the hold,
 * while any other tab or later visit puts the picks back. A browser with no
 * room for the pick beside the held value keeps the pick where it is, and the
 * tab alone has the value (`holdSetting`). Both cores name the same keys, so a
 * tab that switches transports keeps its holds.
 *
 * Paint-over, the rate control, and the CPU threading are read through
 * `storedChoice`, since their stored value can also be one nobody chose:
 *
 * | The page | Picked (marked) | Held | Neither |
 * |---|---|---|---|
 * | owns its display, alone | sent on connect, shown, never derived | - | shown as derived or as the server says; what the dashboard derives it posts, as no pick |
 * | beside the owner | a new pick changes the display and ends the hold | what the display does, shown; nothing derived is posted | - (joining holds paint-over) |
 * | alone, once beside | as alone | sent on connect with the rest of what the display ran, shown, not derived until the user picks Turbo, the encoder, or the setting | as alone |
 *
 * The CPU threading is the exception to the held column: the server settles it
 * by the encoder and tells every page, so a held one is neither shown nor sent.
 * @module
 */

import { endInTab, keepForReload, keepInTab, outlastsPage, storeItem } from './page-storage.ts';

/** What a display streams with, as `display_settings` carries it. */
export const DISPLAY_SETTINGS: string[] = ['encoder', 'framerate', 'video_crf', 'video_fullcolor', 'video_10bit',
  'video_streaming_mode', 'jpeg_quality', 'paint_over_jpeg_quality', 'use_paint_over_quality',
  'video_lossless_still', 'video_paintover_crf', 'video_paintover_burst_frames', 'video_bitrate', 'rate_control_mode', 'use_cpu',
  'cpu_encode_threading', 'audio_bitrate', 'audio_codec', 'audio_frame_duration_ms'];
/**
 * The settings the WebSockets core's crash ladder resets, with their safe
 * values (null clears the setting). A setting the user picks again in the
 * crashing tab is theirs, which ends its hold (`releaseHeldSettings`).
 */
export const CRASH_SAFE_SETTINGS: Record<string, string | null> = {
  video_fullcolor: 'false', video_10bit: 'false', framerate: '60', video_crf: '25',
  manual_resolution: 'false', manual_width: null, manual_height: null,
};
/** Every setting but the encoder a tab can hold. */
export const HELD_SETTINGS: string[] = [...new Set([...Object.keys(CRASH_SAFE_SETTINGS),
  ...DISPLAY_SETTINGS.filter((name) => name !== 'encoder')])];

/** The setting a dashboard derives where nothing is picked, so held also where the page has the display's value already. */
const DERIVED_SETTING = 'use_paint_over_quality';

/** The storage keys a page's holds live under. */
export interface HoldKeys {
  encoderPick: string;
  fallbackTab: string;
  displayTab: string;
}

/**
 * The storage keys a page's holds live under.
 * @param keyFor A setting's storage key.
 * @param appName The storage namespace.
 * @returns The hold keys.
 */
export const holdKeys = (keyFor: (name: string) => string, appName: string): HoldKeys => ({
  encoderPick: `${keyFor('encoder')}_pick`,
  fallbackTab: `${keyFor('encoder')}_pick_tab`,
  displayTab: `${appName}_display_settings_tab`,
});

/** The key a setting's pick is kept under while a hold stands in for it. */
const pickKeyFor = (keyFor: (name: string) => string, name: string): string => `${keyFor(name)}_pick`;

/**
 * Puts the picks back in a tab that holds nothing: a new tab, or a later visit.
 * @param keyFor A setting's storage key.
 * @param appName The storage namespace.
 */
export function restoreHeldPicks(keyFor: (name: string) => string, appName: string): void {
  const keys = holdKeys(keyFor, appName);
  try {
    if (window.sessionStorage.getItem(keys.fallbackTab) !== null
        || window.sessionStorage.getItem(keys.displayTab) !== null) return;
    for (const name of ['encoder', ...HELD_SETTINGS]) {
      const key = keyFor(name);
      const pick = window.localStorage.getItem(pickKeyFor(keyFor, name));
      if (pick === null) continue;
      // First, for the room the pick may need in a full store.
      window.localStorage.removeItem(pickKeyFor(keyFor, name));
      if (pick === '') window.localStorage.removeItem(key);
      else storeItem(key, pick);
    }
  } catch (e) { /* storage unavailable */ }
}

/**
 * Holds one setting for this tab, keeping the pick it replaces: first, since a
 * held value the browser stored without it would be the next visit's pick.
 * @param keyFor A setting's storage key.
 * @param name The setting.
 * @param value The value held, null for none.
 */
export function holdSetting(keyFor: (name: string) => string, name: string, value: string | null): void {
  const key = keyFor(name);
  const pickKey = pickKeyFor(keyFor, name);
  if (window.localStorage.getItem(pickKey) === null) {
    keepForReload('localStorage', pickKey, window.localStorage.getItem(key) ?? '');
  }
  if (!outlastsPage('localStorage', pickKey)) keepInTab('localStorage', key, value);
  else if (value === null) window.localStorage.removeItem(key);
  else keepForReload('localStorage', key, value);
}

/**
 * Holds what this page's display streams with for its tab, keeping the picks it replaces.
 * @param keyFor A setting's storage key.
 * @param appName The storage namespace.
 * @param values A `display_settings` payload.
 * @param stamp The tab's mark: when and why.
 * @returns The values that differ from what the tab had, or that it did not hold.
 */
export function holdDisplaySettings(keyFor: (name: string) => string, appName: string, values: Record<string, unknown>, stamp: string): Record<string, unknown> {
  const changed: Record<string, unknown> = {};
  try {
    for (const name of DISPLAY_SETTINGS) {
      if (values[name] === undefined || values[name] === null) continue;
      const key = keyFor(name);
      const value = String(values[name]);
      const pickKey = pickKeyFor(keyFor, name);
      if (window.localStorage.getItem(key) === value
          && (name !== DERIVED_SETTING || window.localStorage.getItem(pickKey) !== null)) continue;
      holdSetting(keyFor, name, value);
      changed[name] = values[name];
    }
    if (Object.keys(changed).length > 0) {
      keepForReload('sessionStorage', holdKeys(keyFor, appName).displayTab, stamp);
    }
  } catch (e) { /* storage unavailable */ }
  return changed;
}

/**
 * Ends the hold of each setting in `names`: the user picked it. A pick a full
 * store had no room for beside the hold has it once the hold is gone; one
 * stored after this call is kept, also where it equals what was held.
 * @param keyFor A setting's storage key.
 * @param names The names to release.
 */
export function releaseHeldSettings(keyFor: (name: string) => string, names: string[]): void {
  try {
    for (const name of names) {
      if (name !== 'encoder' && !HELD_SETTINGS.includes(name)) continue;
      const key = keyFor(name);
      const pickKey = pickKeyFor(keyFor, name);
      const browsers = outlastsPage('localStorage', pickKey);
      window.localStorage.removeItem(pickKey);
      const pick = window.localStorage.getItem(key);
      if (!browsers) endInTab('localStorage', key);
      if (!browsers || pick === null || outlastsPage('localStorage', key)) continue;
      window.localStorage.removeItem(key);
      storeItem(key, pick);
    }
  } catch (e) { /* storage unavailable */ }
}

/**
 * Whether a tab holds a setting: what its storage has is not its user's pick.
 * @param keyFor A setting's storage key.
 * @param name The setting.
 */
export function isHeldSetting(keyFor: (name: string) => string, name: string): boolean {
  try {
    return window.localStorage.getItem(pickKeyFor(keyFor, name)) !== null;
  } catch (e) { return false; }
}

/**
 * The stored value that stands for a setting which is stored also when nobody
 * chose it (the table above): the user's pick, marked as one by the dashboard
 * (`<key>_explicit_choice`), or the display's while the tab holds that.
 * @param keyFor A setting's storage key.
 * @param name The setting.
 * @returns Null where the server's value or a derived one stands.
 */
export function storedChoice(keyFor: (name: string) => string, name: string): string | null {
  const key = keyFor(name);
  const stands = isHeldSetting(keyFor, name) ? name !== 'cpu_encode_threading'
    : window.localStorage.getItem(`${key}_explicit_choice`) === 'true';
  return stands ? window.localStorage.getItem(key) : null;
}

/**
 * A dashboard's post without the values it derived itself (`derived`) for
 * settings the tab holds: the display's value stands until the user picks.
 * @param keyFor A setting's storage key.
 * @param settings The posted settings.
 * @param derived The names among them no user picked.
 */
export function withoutHeldDerived(keyFor: (name: string) => string, settings: Record<string, unknown>, derived: readonly string[]): Record<string, unknown> {
  return Object.fromEntries(Object.entries(settings).filter(([name]) => !(derived.includes(name) && isHeldSetting(keyFor, name))));
}
