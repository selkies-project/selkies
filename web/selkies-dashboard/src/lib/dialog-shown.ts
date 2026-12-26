/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** Whether a dialog, or the second screen's arrows, is over the page: Escape is for it before it is for what lies under it. */
export function dialogShown(): boolean {
  return document.querySelector('[data-slot="dialog-content"], .screen-placement-overlay') !== null;
}

/** Whether a menu is open, which Escape is for before it is for what the menu was opened from. */
export function menuShown(): boolean {
  return document.querySelector('[role="menu"]') !== null;
}
