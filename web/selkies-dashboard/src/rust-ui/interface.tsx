/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The Rust interface as a layout of the dashboard: it draws on a canvas of its
 * own, and reads and changes the state every other layout does.
 * @module
 */
import * as React from "react";
import { useTheme } from "@/components/ui/theme-provider";
import { TOUCH_GAMEPAD_HOST_DIV_ID, useDashboard } from "@/state/dashboard";
import { useHideOnBlur } from "@/state/hide-on-blur";
import { useMediaPlayer, usePlayerChoices } from "@/state/media-player";
import { useSettings } from "@/state/settings-context";
import { useBarPrefs } from "@/layouts/actions";
import { useDisplayChoices } from "@/panels/tools";
import { VirtualKeyboardButton } from "@/panels/gamepads";
import { PageNotices } from "@/panels/notices";
import { useAgentQuestion } from "@/state/agent-question";
import { usePageNotices, withQuestion } from "./page-notices";
import { mountRustUi, type MountedRustUi } from "./mount";

/**
 * Mounts the interface and hands it the state after every render.
 * @param props `onFail` is told where it does not start.
 */
export default function RustInterface({ onFail }: { onFail: () => void }) {
  const place = React.useRef<HTMLDivElement>(null);
  const [mounted, setMounted] = React.useState<MountedRustUi | null>(null);
  const [open, setOpen] = React.useState(false);
  const { resolvedTheme, setTheme } = useTheme();
  const { setTranslucency } = useBarPrefs();
  const session = {
    dashboard: useDashboard(),
    settings: useSettings(),
    hideOnBlur: useHideOnBlur(),
    player: useMediaPlayer(),
    players: usePlayerChoices(),
    displays: useDisplayChoices(),
    notices: withQuestion(usePageNotices(mounted !== null), useAgentQuestion()),
    dark: resolvedTheme === "dark",
    setTheme,
    setTranslucency,
  };

  React.useEffect(() => {
    if (!place.current) return undefined;
    let gone = false;
    let held: MountedRustUi | null = null;
    mountRustUi(place.current, setOpen).then((made) => {
      if (gone) {
        made.dispose();
        return;
      }
      held = made;
      setMounted(made);
    }).catch((err: unknown) => {
      console.error("The Rust interface did not start:", err);
      if (!gone) onFail();
    });
    return () => {
      gone = true;
      held?.dispose();
    };
  }, [onFail]);

  // The interface tells apart what changed; a render without a change costs it a comparison.
  React.useEffect(() => { mounted?.update(session); });

  return (
    <>
      <div ref={place}>
        <div id={TOUCH_GAMEPAD_HOST_DIV_ID} />
      </div>
      {/* Kept while it is not seen, so that it is where it was dragged to once the interface shuts. */}
      <div hidden={open}><VirtualKeyboardButton /></div>
      {/* Until the interface is there to draw them. */}
      {!mounted && <PageNotices />}
    </>
  );
}
