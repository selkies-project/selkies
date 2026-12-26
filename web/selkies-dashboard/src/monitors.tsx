/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Entry point of the dashboard on a host that streams its own monitors
 * (`server_os` is `windows`): the panels of those monitors and what they say,
 * registered ahead of the dashboard itself (`main.tsx`). The server names the
 * page that loads this one, `monitors.html`, as its entry page there, so no
 * other host's page loads any of it, and none asks for a file after it opened.
 * @module
 */
import "../../selkies-web-core/lib/page-storage.ts";
import { DisplayGrid } from "./panels/display-grid";
import { DisplayManagerDialog } from "./panels/display-manager";
import { registerHostMonitorPanels } from "./panels/host-monitors";
import { addTranslations } from "./i18n";
import { monitorTranslations } from "./translations-monitors";
import "./main";

addTranslations(monitorTranslations);
registerHostMonitorPanels({ Grid: DisplayGrid, Manager: DisplayManagerDialog });
