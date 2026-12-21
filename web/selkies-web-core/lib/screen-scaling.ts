/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The scaling picks a page keeps per local screen, and the watch that tells
 * it the window moved to another one.
 *
 * The UI-scaling pick (`scaling_dpi`) and the HiDPI switch (stored as
 * `useCssScaling`, with its `_explicit_choice` marker) answer how the remote
 * desktop should look on the screen the browser shows it on, so a pick made
 * on a laptop panel is wrong on a large external monitor and the other way
 * round. Their storage keys therefore carry the screen they were made on
 * (`screenScopedKey`): every reader and writer in the cores and the
 * dashboard builds keys through one function per page, so a key built after
 * the window moved names the new screen's pick, or none, in which case the
 * setting falls back to its derived default there (the density-derived DPI,
 * the HiDPI ladder) exactly as on a first visit.
 *
 * A screen is named by its size, the longer side first (`screenIdentity`):
 * it needs no permission, unlike the Window Management API's screen labels,
 * and it tells apart the screens that call for different scaling, while two
 * identical monitors sharing their picks is what a user would expect of them.
 * Turning a screen to portrait keeps its picks. A browser zoom must not read
 * as another screen. Chromium and WebKit keep the screen's CSS size under
 * zoom and move the device pixel ratio, so the name is the CSS size there,
 * and two screens of the same CSS size and different densities share their
 * picks. Gecko reports the screen in zoomed CSS pixels, so there the name is
 * the CSS size times the device pixel ratio, the device size, which zoom
 * leaves alone to within Gecko's rounding of the CSS size to whole pixels: a
 * stored name that close names the same screen.
 *
 * A `scaling_dpi` the operator locked or overrode stays in force on every
 * screen (`operatorScalingDpi`).
 *
 * A pick stored before keys were scoped is adopted by the first screen a
 * page builds that key on, so an upgrade keeps it.
 *
 * `watchScreen` calls back when the identity changes: on the Screen `change`
 * event where the engine fires it, on a density change, on a resize, and on a
 * one-second poll for a move between screens of the same density, which no
 * engine reports.
 * @module
 */

import type { ServerSettingEntry } from './conditional-settings.ts';
import { instanceOr } from './narrow.ts';

/** The settings whose picks are kept per screen, by their storage names. */
export const PER_SCREEN_SETTINGS: readonly string[] = ['scaling_dpi', 'useCssScaling'];

/** The suffix an explicit-choice marker carries after its setting's key. */
const EXPLICIT_CHOICE_SUFFIX = '_explicit_choice';

/** How often the watch compares the screen when nothing reported a change, in ms. */
const POLL_MS = 1000;

/** A screen's size as it is named, the longer side first. */
interface ScreenSize {
  long: number;
  short: number;
  /** How far, in either side, a name of the same screen may differ. */
  slack: number;
}

/**
 * Whether the engine reports the screen in zoomed CSS pixels (Gecko, whose
 * user agent carries a `Gecko/<date>` token the others' `like Gecko` lacks).
 * @returns
 */
function screenSizeFollowsZoom(): boolean {
  return /\bGecko\/\d/.test(window.navigator?.userAgent ?? '');
}

/**
 * Measures the screen the window is on, in CSS pixels, or in device pixels
 * where the CSS size follows zoom. Gecko rounds the zoomed CSS size to whole
 * pixels, so the device size it gives back is good to half a device pixel
 * ratio at each zoom; the slack covers two such readings up to a ratio of 2
 * and the current ratio above that.
 * @returns The size, or null where the engine reports none.
 */
function measureScreen(): ScreenSize | null {
  const width = Number(window.screen?.width) || 0;
  const height = Number(window.screen?.height) || 0;
  if (!(width > 0 && height > 0)) return null;
  const zoomed = screenSizeFollowsZoom();
  const dpr = zoomed ? (window.devicePixelRatio || 1) : 1;
  return {
    long: Math.round(Math.max(width, height) * dpr),
    short: Math.round(Math.min(width, height) * dpr),
    slack: zoomed ? Math.ceil(Math.max(dpr, 2)) : 0,
  };
}

/**
 * Whether `size` and the screen named `long` x `short` are the same screen.
 * @param size
 * @param long
 * @param short
 * @returns
 */
function sameScreen(size: ScreenSize, long: number, short: number): boolean {
  return Math.abs(size.long - long) <= size.slack && Math.abs(size.short - short) <= size.slack;
}

/**
 * The name of a measured screen.
 * @param size
 * @returns `<long>x<short>`.
 */
function screenName(size: ScreenSize): string {
  return `${size.long}x${size.short}`;
}

/**
 * The name of the screen the window is on: its size, the longer side first,
 * in CSS pixels, or in device pixels where the CSS size follows zoom.
 * @returns `<long>x<short>`, or an empty string where the engine reports no size.
 */
export function screenIdentity(): string {
  const size = measureScreen();
  return size ? screenName(size) : '';
}

/**
 * The scoped key `key` already has for a screen within the slack of `size`,
 * so a zoomed reading of a screen finds the picks made at another zoom.
 * @param key The unscoped key.
 * @param size The screen the window is on.
 * @returns The stored key, or null where none is that close.
 */
function nearbyScopedKey(key: string, size: ScreenSize): string | null {
  const prefix = `${key}@`;
  for (let i = 0; i < window.localStorage.length; i++) {
    const stored = window.localStorage.key(i);
    if (!stored?.startsWith(prefix)) continue;
    const match = /^(\d+)x(\d+)$/.exec(stored.slice(prefix.length));
    if (match && sameScreen(size, Number(match[1]), Number(match[2]))) return stored;
  }
  return null;
}

/**
 * The key a setting is stored under on the current screen: `key` itself for
 * a setting kept once, `key@<screen>` for one in `PER_SCREEN_SETTINGS`.
 *
 * The first time a screen asks for a per-screen key it holds nothing under,
 * a value stored under the unscoped key (by a client from before keys were
 * scoped) moves there, explicit-choice marker included.
 * @param name The setting's storage name.
 * @param key The key the page stores it under otherwise: the storage
 *     namespace and any display suffix applied.
 * @returns The key to read and write.
 */
export function screenScopedKey(name: string, key: string): string {
  if (!PER_SCREEN_SETTINGS.includes(name)) return key;
  const size = measureScreen();
  if (!size) return key;
  let scoped = `${key}@${screenName(size)}`;
  try {
    if (size.slack > 0 && window.localStorage.getItem(scoped) === null) {
      scoped = nearbyScopedKey(key, size) ?? scoped;
    }
    const legacy = window.localStorage.getItem(key);
    if (legacy !== null) {
      if (window.localStorage.getItem(scoped) === null) {
        window.localStorage.setItem(scoped, legacy);
        const marker = window.localStorage.getItem(`${key}${EXPLICIT_CHOICE_SUFFIX}`);
        if (marker !== null) window.localStorage.setItem(`${scoped}${EXPLICIT_CHOICE_SUFFIX}`, marker);
      }
      window.localStorage.removeItem(key);
      window.localStorage.removeItem(`${key}${EXPLICIT_CHOICE_SUFFIX}`);
    }
  } catch { /* storage unavailable: the scoped key reads as unset */ }
  return scoped;
}

/**
 * The `scaling_dpi` the operator locked or overrode, which no screen's pick
 * displaces.
 * @param serverSettings The server's settings payload, if one arrived.
 * @returns The server's value, or null where the client picks.
 */
export function operatorScalingDpi(serverSettings: Record<string, ServerSettingEntry> | null): number | null {
  const entry = serverSettings?.scaling_dpi;
  if (!entry || !(entry.locked || entry.overridden)) return null;
  const value = Number.parseInt(String(entry.value), 10);
  return Number.isFinite(value) ? value : null;
}

/** A screen watch. */
export interface ScreenWatch {
  /** Compares the screen now, calling back where it changed. */
  check: () => void;
  /** Removes the listeners and the poll. */
  stop: () => void;
}

/**
 * Watches which screen the window is on, calling `onChange` with the new
 * identity each time it changes; the first identity is taken without a call,
 * and a reading within the slack of the last screen is that screen.
 * @param onChange Called with the new and the previous identity.
 * @returns The watch.
 */
export function watchScreen(onChange: (screenId: string, previous: string) => void): ScreenWatch {
  let last = measureScreen();
  let density: MediaQueryList | null = null;
  const check = (): void => {
    const now = measureScreen();
    if (!now || (last && sameScreen(now, last.long, last.short))) return;
    const previous = last ? screenName(last) : '';
    last = now;
    onChange(screenName(now), previous);
  };
  const onDensity = (): void => {
    armDensity();
    check();
  };
  const armDensity = (): void => {
    density = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
    density.addEventListener('change', onDensity, { once: true });
  };
  const screen = instanceOr(window.screen, EventTarget);
  screen?.addEventListener('change', check);
  window.addEventListener('resize', check);
  armDensity();
  const poll = setInterval(check, POLL_MS);
  return {
    check,
    stop(): void {
      clearInterval(poll);
      screen?.removeEventListener('change', check);
      window.removeEventListener('resize', check);
      density?.removeEventListener('change', onDensity);
    },
  };
}
