/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Where the keyboard goes when the part of the chrome that holds it goes.
 * @module
 */
import * as React from "react";

/**
 * Gives the keyboard back as a part of the chrome that holds it goes away. An
 * element removed with the focus in it leaves the focus on the page, whose
 * keys are the session's: the next Tab would leave the dashboard. One who last
 * pressed the pointer in the part, with no Tab since, types on in the session,
 * so that focus is left to go. `:focus-visible` does not tell the two apart: it
 * matches a text field always, and a button the pointer focused once any key is
 * pressed, the Escape that shuts the part among them. Called by a component
 * that is mounted for as long as the part shows.
 * @param part What selects the part, or each piece of it.
 * @param opener What takes the keyboard; by default what had it as the part came. Where that is gone, or was nothing, the way into the layout does.
 */
export function useFocusReturn(part: string, opener?: React.RefObject<HTMLElement | null>): void {
  React.useLayoutEffect(() => {
    const before = opener ?? { current: document.activeElement };
    let byPointer = false;
    const onPointerDown = ({ target }: PointerEvent) => { byPointer ||= target instanceof Element && target.closest(part) !== null; };
    const onKeyDown = ({ key }: KeyboardEvent) => { if (key === "Tab") byPointer = false; };
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKeyDown, true);
      if (byPointer || !document.activeElement?.closest(part)) return;
      const opened = before.current;
      const back = opened instanceof HTMLElement && opened !== document.body && opened.isConnected && !opened.closest("[inert]")
        ? opened : document.querySelector<HTMLElement>("[data-hotkey-entry]");
      back?.focus({ preventScroll: true });
    };
  }, [part, opener]);
}
