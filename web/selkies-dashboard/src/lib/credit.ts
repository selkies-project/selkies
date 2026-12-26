/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Whose work the dashboard is, for a deployment of any name.
 * @module
 */
import type { DashboardState } from "@/state/dashboard";

/** Where the paper to cite is named. */
export const CITATION_URL = "https://docs.selkies.io/citation/";

/**
 * Whether `ui_title` or `ui_app_name` names the deployment other than "Selkies", which is then credited.
 * @param d The dashboard's state.
 */
export function isRenamed(d: Pick<DashboardState, "uiTitle" | "serverSettings">): boolean {
  return [d.uiTitle, d.serverSettings?.ui_app_name?.value].some((name) => {
    const text = String(name ?? "").trim();
    return text !== "" && text !== "Selkies";
  });
}
