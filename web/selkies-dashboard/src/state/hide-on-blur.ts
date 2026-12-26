/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The hide-on-blur pick (`panels/hide-on-blur.tsx`): a browser preference
 * under the prefixed `hide_on_blur` key, off unless chosen, shared by the
 * settings switch and the overlay.
 * @module
 */
import * as React from "react";
import { getPrefixedKey, storedBool, storeItem } from "@/utils";

const STORAGE_KEY = "hide_on_blur";
const listeners = new Set<() => void>();
let enabled = storedBool(STORAGE_KEY, false);

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

/** Turns the hiding on or off and stores the pick. */
export function setHideOnBlur(value: boolean): void {
  enabled = value;
  storeItem(getPrefixedKey(STORAGE_KEY), String(value));
  listeners.forEach((listener) => listener());
}

/** The current pick, following later changes. */
export function useHideOnBlur(): boolean {
  return React.useSyncExternalStore(subscribe, () => enabled);
}
