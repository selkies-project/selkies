/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The buttons a bar layout offers, described as data. A button is a
 * `ToolSpec`: its name, mark, state, class, and what a press does, which a
 * layout draws wherever it places it. `useMainTools` lists the bar's main
 * group (the settings button, a button for each panel that floats, the stats,
 * fullscreen, and the edge layout's figures strip), `useGamingTool` gaming
 * mode, `useLayoutTool` and `useTranslucencyTool` the layout toggle and the
 * translucency knob for a layout that places them as buttons, and
 * `useTouchTools` a touch client's buttons and the soft keys'
 * (`useToolboxHasItems` says whether the toolbox menu, which is not a spec,
 * has an entry); each lists only what the session allows and this page can
 * use, in the order the bar draws them. The toolbar draws them as groups
 * (`panels/toolbox.tsx`) and the edge layout fans them out one by one. The
 * controls they wrap, which exist and what they are called, are the shared
 * list in `layouts/actions.ts`.
 * @module
 */
import * as React from "react";
import { Activity, Blend, Command, ExternalLink, LayoutGrid, Monitor, Settings2 } from "lucide-react";
import { cn } from "@/lib/utils";
import { nextTranslucency, useActions, useBarPrefs, type Action, type BarState } from "@/layouts/actions";
import { PANELS, shownFloats, usePanelContext } from "@/panels/catalog";
import { useDashboard } from "@/state/dashboard";
import { t } from "@/i18n";

/** One button as data: what a layout needs to draw it wherever it places it. */
export interface ToolSpec {
  /** Identifies the button among its layout's. */
  key: string;
  /** Its accessible name, and its tooltip. */
  label: string;
  /** What the tooltip says where that says more than the name. */
  tip?: string;
  /** Fills the button and marks it pressed. */
  active?: boolean;
  /** The class the suites and the core find the button by. */
  className?: string;
  icon: React.ReactNode;
  /** What a press does. */
  run: () => void;
  /** Dropdown entries shown when pressed instead of running `run`. */
  menu?: Array<{
    key: string;
    label: string;
    run: () => void;
    separatorBefore?: boolean;
    /** An icon-only action beside the entry, such as opening the display in a new window. */
    iconAction?: { label: string; icon: React.ReactNode; run: () => void };
  }>;
}

/** One remote display the screen switcher offers. */
export interface DisplayChoice {
  id: string;
  /** The button's accessible name and tooltip. */
  label: string;
  /** The badge number drawn on its monitor mark. */
  number: number;
}

/**
 * The remote displays a page may switch between in place: every display output
 * the host reports, in display order.
 * @returns The choices in display order, or none where the switcher does not apply.
 */
export function useDisplayChoices(): DisplayChoice[] {
  const d = useDashboard();
  const reported = Number(d.serverSettings?.display_count?.value);
  const count = Number.isFinite(reported) && reported >= 1 ? Math.min(8, Math.trunc(reported)) : 2;
  if (!d.renderable.secondScreen || !d.renderable.secondScreenDuplicate || (d.isViewer && !d.isViewShare) || count < 2) return [];
  return Array.from({ length: count }, (_, index): DisplayChoice => {
    const number = index + 1;
    return {
      id: number === 1 ? "primary" : `display${number}`,
      label: t('sections.screen.displayButton', { n: number }),
      number,
    };
  });
}

/**
 * The screen switcher as one bar tool: a dropdown of every display the host
 * offers, with a footer entry for the all-displays grid.
 * @returns The switcher tool, or none where the switcher does not apply.
 */
export function useDisplayTools(): ToolSpec[] {
  const d = useDashboard();
  const choices = useDisplayChoices();
  if (choices.length === 0) return [];
  const current = choices.find((choice) => choice.id === d.displayId) ?? choices[0];
  const shareView = d.isViewer || d.isViewShare;
  const menu: NonNullable<ToolSpec["menu"]> = choices.map((choice) => ({
    key: `display-${choice.number}`,
    label: choice.label,
    run: () => d.switchDisplay(choice.id),
    ...(shareView ? {} : {
      iconAction: {
        label: t('sections.screen.displayOpenWindowTitle', { n: choice.number }),
        icon: <ExternalLink className="size-4" />,
        run: () => d.openDisplayWindow(choice.id),
      },
    }),
  }));
  if (!shareView) {
    menu.push({
      key: "display-grid",
      label: t('sections.screen.displayGridMenu'),
      run: d.toggleGridView,
      separatorBefore: true,
    });
    if (d.renderable.secondScreenDuplicate) {
      menu.push({
        key: "display-manager",
        label: t('sections.screen.displayManagerMenu'),
        run: () => d.openDialog("displays"),
      });
    }
  }
  const title = t('sections.screen.displaySwitcherTitle');
  return [{
    key: "display-switcher",
    label: d.gridView ? t('sections.screen.displayGridButton') : current.label,
    tip: d.gridView ? t('sections.screen.displayGridTitle') : title,
    active: d.gridView,
    className: "display-switch display-switcher-button",
    icon: d.gridView
      ? <LayoutGrid className="size-4" />
      : (
        <span className="relative inline-flex items-center justify-center">
          <Monitor className="size-4" />
          <span className="absolute -right-1.5 -bottom-1 rounded bg-background px-0.5 text-[9px] leading-tight font-bold text-foreground shadow-sm">{current.number}</span>
        </span>
      ),
    run: () => d.switchDisplay(current.id),
    menu,
  }];
}

/**
 * One of the shared controls (`layouts/actions.ts`) as a spec.
 * @param action The control.
 */
function actionSpec(action: Action): ToolSpec {
  return { key: action.className, label: action.label, tip: action.title, active: action.active, className: action.className, icon: <action.icon className="size-4" />, run: action.run };
}

/**
 * The buttons of the bar's main group.
 * @param bar The bar's state.
 * @returns The buttons the session allows, in the order the bar draws them.
 */
export function useMainTools(bar: BarState): ToolSpec[] {
  const ctx = usePanelContext();
  const d = useDashboard();
  const actions = useActions();
  const { barStrip, toggleBarStrip } = useBarPrefs();
  const displayTools = useDisplayTools();
  const shareView = d.isViewer || d.isViewShare;
  const specs: ToolSpec[] = [
    ...(shareView ? [] : [{ key: "settings", label: t('topMenu.settings'), active: bar.settingsOpen, className: "settings-button", icon: <Settings2 className="size-4" />, run: bar.toggleSettings }]),
    ...displayTools,
    ...shownFloats(ctx).map(({ id, title, icon: Icon }): ToolSpec => (
      { key: id, label: t(title), active: !!bar.floating[id], icon: Icon && <Icon className="size-4" />, run: () => bar.toggleFloating(id) })),
  ];
  if (!shareView && d.renderable.secondScreen && d.renderable.secondScreenDuplicate) {
    specs.push({
      key: "display-manager",
      label: t('sections.screen.displayManagerButton'),
      className: "display-manager-button",
      icon: <Settings2 className="size-4" />,
      run: () => d.openDialog("displays"),
    });
  }
  if (actions.stats) specs.push(actionSpec(actions.stats));
  if (actions.fullscreen) specs.push(actionSpec(actions.fullscreen));
  if (d.layout.id === "edge" && !shareView) {
    specs.push({ key: "figures-strip", label: t('topMenu.figuresStrip'), active: barStrip, className: "figures-strip-button", icon: <Activity className="size-4" />, run: toggleBarStrip });
  }
  return specs;
}

/**
 * The translucency knob, as a spec, for a layout that places it as a button
 * of its own rather than beside the menu's appearance toggles: each press
 * steps the panels one level more see-through, and from the strongest back to
 * solid.
 * @returns The button.
 */
export function useTranslucencyTool(): ToolSpec {
  const { translucency, setTranslucency } = useBarPrefs();
  // The level reads on the button's own fill: plain at solid, graded washes for light and medium, full at strong.
  const grade = translucency === 1 ? "bg-primary/35 hover:bg-primary/55" : translucency === 2 ? "bg-primary/60 hover:bg-primary/85" : translucency === 3 ? "bg-primary hover:bg-primary" : "";
  return {
    key: "translucency", label: t('topMenu.translucentPanels'), tip: `${t('topMenu.translucentPanels')}: ${translucency + 1}/4`, active: translucency > 0,
    className: cn("translucency-button", grade), icon: <Blend className="size-4" />, run: () => setTranslucency(nextTranslucency(translucency)),
  };
}

/**
 * The gaming-mode button, as a spec.
 * @returns The button, or null where the server turned gaming mode off.
 */
export function useGamingTool(): ToolSpec | null {
  const { gamingMode } = useActions();
  return gamingMode ? actionSpec(gamingMode) : null;
}

/**
 * Whether the toolbox menu has anything to list: a stream switch, a panel of
 * the catalog, or adding a second screen. A layout draws the menu's button
 * only then, as the toolbar always has; the footer's toggles and links are
 * not reason enough to show it.
 * @returns True where the menu has an entry.
 */
export function useToolboxHasItems(): boolean {
  const d = useDashboard();
  const ctx = usePanelContext();
  const { streams } = useActions();
  if (d.isViewer || d.isViewShare) return false;
  const panels = PANELS.some((panel) => panel.kind === "panel" && !panel.floats && panel.shown(ctx, "menu"));
  // The gamepad's input switch is the floating gamepads panel's, not the menu's.
  return streams.some((stream) => !stream.input) || panels || (!d.isSecondaryDisplay && d.renderable.secondScreen);
}

/**
 * The layout toggle, as a spec: it steps to the next layout the server
 * allows, as the menu's footer toggle does, and names the layout it is on and
 * the one it goes to.
 * @returns The button, or null while the server allows only one layout.
 */
export function useLayoutTool(): ToolSpec | null {
  const { layout, layoutChoices, setLayout } = useDashboard();
  if (layoutChoices.length < 2) return null;
  const index = layoutChoices.findIndex((choice) => choice.id === layout.id);
  const next = layoutChoices[(index + 1) % layoutChoices.length];
  const label = `${t('layout.title')}: ${t(layout.labelKey)}`;
  const Icon = layout.icon;
  return { key: "layout", label, tip: `${label} → ${t(next.labelKey)}`, className: "layout-fan-button", icon: <Icon className="size-4" />, run: () => setLayout(next.id) };
}

/**
 * A touch client's buttons: the touch gamepad, the trackpad, one-finger
 * scrolling, the system keyboard, and the soft keys' panel.
 * @param bar The bar's state.
 * @returns The buttons, none on a client without touch.
 */
export function useTouchTools(bar: BarState): ToolSpec[] {
  const actions = useActions();
  const specs = [actions.touchGamepad, actions.trackpad, actions.touchScroll, actions.keyboardButton]
    .filter((action): action is Action => action !== null)
    .map(actionSpec);
  if (actions.softKeys) {
    specs.push({ key: "soft-keys", label: t('keyPalette.title'), active: bar.softKeysOpen, className: "soft-keys-button", icon: <Command className="size-4" />, run: bar.toggleSoftKeys });
  }
  return specs;
}
