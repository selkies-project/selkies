/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Hide on blur: while the page's window lacks focus, an image on black, the
 * Selkies logo or the deployment's own, covers the whole page, so what the
 * browser keeps of a page it stops rendering (a tab thumbnail, the frame shown
 * on return before the page draws again) is that rather than the desktop as it
 * was when left. The image is in the page while hidden, so it is loaded before
 * the window loses focus, and decoded with the frame that shows it. The overlay
 * is shown in the `blur` handler itself, by a style change rather than a React
 * render, so the window's next frame already carries it while the window still
 * shows. It passes pointer events through, so the click that refocuses the
 * window reaches the stream. `blur` covers without asking `document.hasFocus()`,
 * whose answer during the event browsers do not agree on (focus moving into
 * one of the page's own iframes covers too); `focus` and a page shown again
 * uncover where the document has focus. A tab that was hidden long enough for
 * the core to pause its video still holds the frame it had when left, so there
 * the overlay stays until the core reports a fresh one on the screen
 * (`window.videoStale`, `videoFresh`), for `FRESH_FRAME_WAIT_MS` at most: a
 * stream that does not return must not hide what the page says about it.
 * `state/hide-on-blur.ts` holds the pick.
 * @module
 */
import * as React from "react";
import { createPortal } from "react-dom";
import { useHideOnBlur } from "@/state/hide-on-blur";
import { onCoreMessage } from "@/utils";

/**
 * The overlay, whose one row is the page's upper 2:1 part: all a browser's tab
 * thumbnail shows of a taller page. `display` is the focus listeners' to change,
 * so it stays the same here in every render.
 */
const OVERLAY_STYLE: React.CSSProperties = {
  position: "fixed", inset: 0, background: "#000", zIndex: 2147483647,
  pointerEvents: "none", display: "none", placeItems: "center",
  gridTemplateRows: "min(100vh, 50vw)",
};

/** The client's own logo, in whose place the server sends the image `ui_unfocused_image` names, of any type. */
const IMAGE_URL = "unfocused.svg";

/** What the image fits in, whole and centered: 90% of that row each way. */
const IMAGE_STYLE: React.CSSProperties = { width: "90vw", height: "min(90vh, 45vw)", maxWidth: "none", objectFit: "contain" };

/** How long a focused page waits for the resumed stream's first frame. */
const FRESH_FRAME_WAIT_MS = 2000;

/** The overlay and its focus listeners, while the pick is on. */
export function HideOnBlur() {
  const on = useHideOnBlur();
  const ref = React.useRef<HTMLDivElement>(null);
  React.useEffect(() => {
    const overlay = ref.current;
    if (!on || !overlay) return;
    let waitTimer: number | undefined;
    const cover = (): void => {
      window.clearTimeout(waitTimer);
      overlay.style.display = "grid";
    };
    const update = (): void => {
      cover();
      if (!document.hasFocus()) return;
      if (!window.videoStale) {
        overlay.style.display = "none";
        return;
      }
      waitTimer = window.setTimeout(() => {
        window.videoStale = false;
        update();
      }, FRESH_FRAME_WAIT_MS);
    };
    const offMessages = onCoreMessage((message) => {
      if (message.type === "videoFresh") update();
    });
    window.addEventListener("blur", cover);
    window.addEventListener("focus", update);
    window.addEventListener("pagehide", cover);
    window.addEventListener("pageshow", update);
    document.addEventListener("visibilitychange", update);
    update();
    return () => {
      window.clearTimeout(waitTimer);
      offMessages();
      window.removeEventListener("blur", cover);
      window.removeEventListener("focus", update);
      window.removeEventListener("pagehide", cover);
      window.removeEventListener("pageshow", update);
      document.removeEventListener("visibilitychange", update);
    };
  }, [on]);
  if (!on) return null;
  return createPortal(
    <div ref={ref} id="hide-on-blur" aria-hidden="true" style={OVERLAY_STYLE}>
      <img src={IMAGE_URL} alt="" decoding="sync" style={IMAGE_STYLE} />
    </div>,
    document.body,
  );
}
