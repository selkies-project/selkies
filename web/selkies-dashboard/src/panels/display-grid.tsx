/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The all-displays grid overview: tiles the parent page's own primary stream
 * and one embedded page for every other detected display, each live, and a
 * press on a cell leaves the grid on that display alone. The parent page stays
 * on the primary display while the grid is open so the streams never contend
 * for one display; each other cell is a same-origin page with `?embed=1`,
 * which runs the core without its dashboard chrome at the full window size and
 * is scaled into its cell, keeping the remote monitor layouts stable. That page
 * is a picture here, so its frame is inert: its core then leaves the keyboard
 * alone, and it is not read out beside the button over it.
 *
 * Opened by the keyboard, the grid takes it, and gives it back to the display
 * switcher as it closes; Escape in it closes it.
 * @module
 */
import * as React from "react";
import { Monitor } from "lucide-react";
import { sessionPageURL } from "../../../selkies-web-core/lib/page-url.ts";
import { useFocusReturn } from "@/lib/focus-return";
import { useDashboard } from "@/state/dashboard";
import { useDisplayChoices, type DisplayChoice } from "@/panels/tools";
import { t } from "@/i18n";

/** One cell's display label over the picture. */
function GridLabel({ text }: { text: string }) {
  return (
    <span className="display-grid-label">
      <Monitor className="size-3.5" aria-hidden />
      <span>{text}</span>
    </span>
  );
}

/** One secondary display's embedded page, sized to the full window and scaled into its cell. */
function SecondaryCell({ choice, viewport }: { choice: DisplayChoice; viewport: { w: number; h: number } }) {
  const d = useDashboard();
  const cellRef = React.useRef<HTMLDivElement | null>(null);
  const [fit, setFit] = React.useState({ scale: 1 });
  const src = React.useMemo(() => {
    const url = new URL(sessionPageURL(`${choice.id}-right`));
    url.searchParams.set("embed", "1");
    return url.href;
  }, [choice.id]);
  React.useLayoutEffect(() => {
    const cell = cellRef.current;
    if (!cell) return undefined;
    const update = () => {
      const rect = cell.getBoundingClientRect();
      const scale = Math.max(0.01, Math.min(rect.width / Math.max(1, viewport.w), rect.height / Math.max(1, viewport.h)));
      setFit((prev) => (Math.abs(prev.scale - scale) < 1e-4 ? prev : { scale }));
    };
    update();
    const observer = new ResizeObserver(update);
    observer.observe(cell);
    return () => observer.disconnect();
  }, [viewport.w, viewport.h]);
  return (
    <div className="display-grid-cell" ref={cellRef}>
      <iframe src={src} title={choice.label} allow="autoplay; fullscreen" inert
        style={{
          left: "50%",
          top: "50%",
          width: `${viewport.w}px`,
          height: `${viewport.h}px`,
          marginLeft: `${-viewport.w / 2}px`,
          marginTop: `${-viewport.h / 2}px`,
          transform: `scale(${fit.scale})`,
          transformOrigin: "center center",
        }} />
      <button type="button" aria-label={choice.label} title={choice.label} onClick={() => d.switchDisplay(choice.id)}>
        <GridLabel text={choice.label} />
      </button>
    </div>
  );
}

/** What takes the keyboard as the grid closes: the display switcher, unless the layout has folded it away. */
const OPENER: React.RefObject<HTMLElement | null> = {
  get current() {
    return document.querySelector<HTMLElement>(".display-switch-trigger, .display-switcher-button");
  },
};

/**
 * The grid overlay, or nothing while the grid is closed.
 * @returns The grid element while the dashboard's grid view is active.
 */
export function DisplayGrid() {
  const d = useDashboard();
  const choices = useDisplayChoices();
  return d.gridView && choices.length > 0 ? <OpenGrid choices={choices} /> : null;
}

/** `DisplayGrid` while it is open. */
function OpenGrid({ choices }: { choices: DisplayChoice[] }) {
  const d = useDashboard();
  const [viewport, setViewport] = React.useState(() => ({ w: window.innerWidth, h: window.innerHeight }));
  const gridRef = React.useRef<HTMLDivElement | null>(null);
  useEffectWindowSize(setViewport);
  const count = choices.length;
  const wide = viewport.w >= viewport.h;
  const cols = Math.max(1, wide ? Math.ceil(Math.sqrt(count)) : 1);
  const rows = Math.max(1, Math.ceil(count / cols));
  React.useLayoutEffect(() => {
    const grid = gridRef.current;
    const root = document.documentElement;
    if (!grid) return undefined;
    const update = () => {
      const cell = grid.querySelector<HTMLElement>(".display-grid-cell");
      if (!cell) return;
      const rect = cell.getBoundingClientRect();
      root.style.setProperty("--display-grid-cell-w", `${rect.width}px`);
      root.style.setProperty("--display-grid-cell-h", `${rect.height}px`);
    };
    update();
    const observer = new ResizeObserver(update);
    observer.observe(grid);
    return () => {
      observer.disconnect();
      root.style.removeProperty("--display-grid-cell-w");
      root.style.removeProperty("--display-grid-cell-h");
    };
  }, [count, cols, rows]);
  useFocusReturn(".display-grid", OPENER);
  React.useEffect(() => {
    // The keyboard is in the menu that opened the grid, or back on its button; a pointer's user types on in the session.
    if (document.activeElement?.closest(".allow-native-input") && document.activeElement.matches(":focus-visible")) {
      gridRef.current?.querySelector("button")?.focus({ preventScroll: true });
    }
  }, []);
  const [primary, ...secondaries] = choices;
  return (
    <div className="display-grid" ref={gridRef} role="group" aria-label={t("sections.screen.displayGridTitle")}
      onKeyDown={(event) => { if (event.key === "Escape") d.toggleGridView(); }}
      style={{
        gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))`,
        gridTemplateRows: `repeat(${rows}, minmax(0, 1fr))`,
      }}>
      <div className="display-grid-cell">
        <button type="button" aria-label={primary.label} title={primary.label} onClick={() => d.switchDisplay(primary.id)}>
          <GridLabel text={primary.label} />
        </button>
      </div>
      {secondaries.map((choice) => (
        <SecondaryCell key={choice.id} choice={choice} viewport={viewport} />
      ))}
    </div>
  );
}

/** Tracks the window's size for the grid's column layout. */
function useEffectWindowSize(setViewport: React.Dispatch<React.SetStateAction<{ w: number; h: number }>>): void {
  React.useEffect(() => {
    const update = () => setViewport({ w: window.innerWidth, h: window.innerHeight });
    window.addEventListener("resize", update);
    return () => window.removeEventListener("resize", update);
  }, [setViewport]);
}
