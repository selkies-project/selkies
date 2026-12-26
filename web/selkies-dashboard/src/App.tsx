/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Root of the primary-display dashboard: the theme (which a pick of its user's
 * also hands the desktop as its color scheme), the shared state, the
 * stream settings, and under them the layout the page shows beside what
 * every layout shares: the dialogs, the stats over the stream (the layout's
 * own, from its registry entry), the placement
 * arrows, the on-screen keyboard button, the notices, the prompt for the
 * session's file dialogs, the grid and the manager of a host's own monitors
 * where the page came with them (`host-monitors.ts`), and the toaster. The
 * chrome is portaled into the dashboard root main.tsx creates over the
 * stream; a viewer, or `ui_show_sidebar` off, gets no layout at all, only
 * the floating touch-gamepad toggle on a touch client.
 * @module
 */
import * as React from "react";
import ReactDOM from "react-dom";
import { toast } from "sonner";
import { ThemeProvider } from "@/components/ui/theme-provider";
import { TooltipProvider } from "@/components/ui/tooltip";
import { t } from "@/i18n";
import { Apps } from "@/panels/apps";
import { FilesDialog } from "@/panels/files";
import { FileDialogPrompt } from "@/panels/file-dialogs";
import { VirtualKeyboardButton } from "@/panels/gamepads";
import { Notices, PageNotices } from "@/panels/notices";
import { ViewerControls } from "@/panels/viewer-controls";
import { ScreenPlacement } from "@/panels/screen-placement";
import { StreamHelp } from "@/panels/shortcuts";
import { SettingsProvider } from "@/state/settings-context";
import { DashboardProvider, useDashboard } from "@/state/dashboard";
import { useBarPrefs } from "@/layouts/actions";
import { DesktopColorScheme } from "@/panels/appearance";
import { HideOnBlur } from "@/panels/hide-on-blur";
import { hostMonitorPanels } from "@/panels/host-monitors";

/** What draws the dashboard in a layout's place; `onFail` has the layout back where it does not start. */
export type InterfaceComponent = React.ComponentType<{ onFail: () => void }>;

/** What `App` hands on of it. */
interface InterfaceProps {
  interface?: InterfaceComponent;
}

/** The notices, unless the interface the server chose is there and draws them (`rust-ui/interface.tsx`). */
function Spoken({ interface: Interface }: InterfaceProps) {
  const d = useDashboard();
  const drawn = Interface && d.renderable.chrome && (!d.isViewer || d.isViewShare);
  return drawn ? null : <PageNotices />;
}

/** The layout and what sits beside it, read from the shared state. */
function Chrome({ interface: Interface, onFail }: InterfaceProps & { onFail: () => void }) {
  const d = useDashboard();
  // Mirrored on the document so the surface tokens tint (`index.css` rules)
  // ahead of whichever panel the layout draws next.
  const { translucency } = useBarPrefs();
  React.useEffect(() => {
    document.documentElement.dataset.translucency = String(translucency);
  }, [translucency]);
  const { component: Layout, stats: Stats } = d.layout;
  const monitors = hostMonitorPanels();
  if (d.isViewer && !d.isViewShare) return <ViewerControls />;
  if (!d.renderable.chrome) return null;
  if (Interface) {
    return (
      <>
        <Interface onFail={onFail} />
        {d.isViewer && <ViewerControls />}
        {(!d.isViewer || d.viewerGrants.input) && <StreamHelp />}
        {monitors && d.dialog === "displays" && !d.isViewer && !d.isViewShare && <monitors.Manager open onClose={d.closeDialog} />}
      </>
    );
  }
  return (
    <>
      <Layout />
      {d.isViewer && <ViewerControls />}
      {(!d.isViewer || d.viewerGrants.input) && <StreamHelp />}
      <ScreenPlacement />
      <VirtualKeyboardButton />
      {d.statsOpen && !d.isSecondaryDisplay && d.renderable.stats && <Stats />}
      {d.dialog === "apps" && <Apps isOpen onClose={d.closeDialog} />}
      {d.dialog === "files" && <FilesDialog open onOpenChange={(open) => { if (!open) d.closeDialog(); }} />}
      {monitors && d.dialog === "displays" && !d.isViewer && !d.isViewShare && <monitors.Manager open onClose={d.closeDialog} />}
    </>
  );
}

interface AppProps {
  /** Element the dashboard chrome is portaled into. */
  dashboardRoot: Element;
  /** What draws the dashboard in place of a layout, where the server chose the Rust interface. */
  interface?: InterfaceComponent;
  /** Whether the server chose that interface and it did not load. */
  missesInterface?: boolean;
}

/** Wraps the chrome in the providers every panel relies on. */
export default function App({ dashboardRoot, interface: Interface, missesInterface = false }: AppProps) {
  const monitors = hostMonitorPanels();
  const [failed, setFailed] = React.useState(missesInterface);
  const drawn = failed ? undefined : Interface;
  const onFail = React.useCallback(() => { setFailed(true); }, []);
  // Every panel listens to the core by now, its effects having run ahead of this one.
  React.useEffect(() => { delete window.__SELKIES_EARLY__; }, []);
  React.useEffect(() => {
    if (failed) toast.warning(t("notifications.interfaceNotLoaded"), { duration: 15_000 });
  }, [failed]);
  return (
    <ThemeProvider defaultTheme="system" storageKey="theme">
      <DesktopColorScheme />
      <HideOnBlur />
      <DashboardProvider>
        <SettingsProvider>
          <TooltipProvider>
            {ReactDOM.createPortal(<><Chrome interface={drawn} onFail={onFail} />{monitors && <monitors.Grid />}</>, dashboardRoot)}
            <Notices />
            <FileDialogPrompt />
            <Spoken interface={drawn} />
          </TooltipProvider>
        </SettingsProvider>
      </DashboardProvider>
    </ThemeProvider>
  );
}
