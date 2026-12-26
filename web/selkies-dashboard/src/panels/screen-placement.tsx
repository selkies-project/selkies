/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The arrows that ask which side a second display goes, a dialog over the whole
 * page while `placements` holds the sides; a click outside them, or Escape,
 * dismisses it. It is portaled out of the dashboard's root, so it carries
 * allow-native-input itself. Each arrow is placed by a wrapper and neither
 * animates nor shifts while pressed: the shared button's press shift replaces
 * the translate that centers an arrow, so it would jump away under the pointer
 * and the release would miss it.
 * @module
 */
import { Dialog as DialogPrimitive } from "@base-ui/react/dialog";
import { Button } from "@/components/ui/button";
import { t } from "@/i18n";
import { useDashboard } from "@/state/dashboard";

const SIDES: Array<{ side: "up" | "down" | "left" | "right"; glyph: string; name: string; className: string }> = [
  { side: "up", glyph: "▲", name: "sections.screen.sideUp", className: "top-10 left-1/2 -translate-x-1/2" },
  { side: "down", glyph: "▼", name: "sections.screen.sideDown", className: "bottom-10 left-1/2 -translate-x-1/2" },
  { side: "left", glyph: "◄", name: "sections.screen.sideLeft", className: "left-10 top-1/2 -translate-y-1/2" },
  { side: "right", glyph: "►", name: "sections.screen.sideRight", className: "right-10 top-1/2 -translate-y-1/2" },
];

/** Renders the arrows, or nothing while no placement is asked. */
export function ScreenPlacement() {
  const { placements, launchWindow, dismissPlacements } = useDashboard();
  if (!placements) return null;
  return (
    <DialogPrimitive.Root open onOpenChange={(open) => { if (!open) dismissPlacements(); }}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Popup className="screen-placement-overlay allow-native-input fixed inset-0 z-[2150] outline-none"
          aria-label={t("sections.screen.addScreenTitle")} onClick={dismissPlacements}>
          {SIDES.filter(({ side }) => placements[side] !== undefined).map(({ side, glyph, name, className }) => (
            <div key={side} className={`absolute ${className}`}>
              <Button className="size-24 text-4xl transition-none active:not-aria-[haspopup]:translate-y-0" aria-label={t(name)}
                onClick={(event) => { event.stopPropagation(); launchWindow(side, placements[side]); }}>
                {glyph}
              </Button>
            </div>
          ))}
        </DialogPrimitive.Popup>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
