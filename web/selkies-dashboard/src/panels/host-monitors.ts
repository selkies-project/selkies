/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The seam the panels of a host's own monitors come through: the grid of its
 * displays and their manager. The page such a host serves registers them
 * before the dashboard starts (`monitors.tsx`), and any other page never
 * loads them, so the dashboard draws them where they are and nothing where
 * they are not.
 * @module
 */
import type { ComponentType } from "react";

/** The panels a host's own monitors have. */
export interface HostMonitorPanels {
  /** Every display at once, over the stream. */
  Grid: ComponentType;
  /** The dialog that switches, shares, and arranges the displays. */
  Manager: ComponentType<{ open: boolean; onClose: () => void }>;
}

let registered: HostMonitorPanels | null = null;

/** Hands the dashboard the panels, before it starts. */
export function registerHostMonitorPanels(panels: HostMonitorPanels): void {
  registered = panels;
}

/** The panels where this page has them, or null. */
export function hostMonitorPanels(): HostMonitorPanels | null {
  return registered;
}
