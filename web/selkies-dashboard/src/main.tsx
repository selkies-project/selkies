/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Entry point of the dashboard.
 *
 * Publishes what the server's status says as `window.__SELKIES_STREAMING_MODE__`,
 * `window.__SELKIES_MODES__`, `window.__SELKIES_DUAL_MODE__`, `window.__SELKIES_UI_LAYOUT__`,
 * `window.__SELKIES_UI_LAYOUT_ALLOWED__`, `window.__SELKIES_UI_RUST__`,
 * `window.__SELKIES_UI_RUST_SHELL__`, `window.__SELKIES_UI_RUST_SHELL_ALLOWED__`, and `window.__SELKIES_PELORUS__`
 * (whether the server serves Pelorus, which decides whether its panel is
 * offered), waits for the runtime-served core script to have started, then
 * mounts the dashboard, the full `App` under `#root` with the Rust interface as
 * its layout where the server chose it, for
 * the primary display and for any page holding a session token, whose role
 * and grants the server's verdict decides; without a token, only the floating
 * gamepad button for the `#player2` to `#player4` hashes, and nothing for
 * `#shared`, which holds no slot. The touch gamepad is bundled straight from the
 * universal-touch-gamepad addon, so a fresh checkout builds without a
 * vendored copy.
 * @module
 */
import '../../selkies-web-core/lib/page-storage.ts';
import React from 'react';
import ReactDOM from 'react-dom/client';
import App from './App';
import PlayerGamepadButton from './panels/player-gamepad-button';
import './index.css';
import { queryViewOnly, urlFragmentKeyword } from '../../selkies-web-core/lib/page-url.ts';
import { getSessionToken } from '../../selkies-web-core/lib/session-token.ts';
import "../../universal-touch-gamepad/universalTouchGamepad.ts";
import { fields, stringOr } from '../../selkies-web-core/lib/narrow.ts';

declare global {
  interface Window {
    __SELKIES_STREAMING_MODE__?: string;
    /** The streaming modes the server offers. */
    __SELKIES_MODES__?: string[];
    __SELKIES_DUAL_MODE__?: boolean;
    __SELKIES_UI_LAYOUT__?: string;
    __SELKIES_UI_LAYOUT_ALLOWED__?: string[];
    __SELKIES_UI_RUST__?: boolean;
    __SELKIES_UI_RUST_SHELL__?: string;
    __SELKIES_UI_RUST_SHELL_ALLOWED__?: string[];
    __SELKIES_PELORUS__?: boolean;
    __SELKIES_STATUS__?: Promise<unknown>;
    __SELKIES_CORE_STARTED__?: boolean;
    __SELKIES_EARLY__?: Map<string, unknown>;
    selkiesCoreInitialize?: () => void;
  }
}

/**
 * Publishes what the server said of itself (`window.__SELKIES_STATUS__`, asked
 * for by the page): the active streaming mode, the modes there are, whether it
 * permits switching them, so the dashboard can show the choice before
 * `serverSettings` arrive over the stream, and which layout it names and
 * allows, so the first paint is the right one and a locked layout shows no
 * toggle.
 */
async function publishStatus(): Promise<void> {
  const data = fields(await window.__SELKIES_STATUS__);
  const mode = stringOr(data.current_mode);
  if (mode) window.__SELKIES_STREAMING_MODE__ = mode;
  if (Array.isArray(data.available_modes)) {
    window.__SELKIES_MODES__ = data.available_modes.filter((m): m is string => typeof m === 'string');
  }
  if (data.enable_dual_mode !== undefined) window.__SELKIES_DUAL_MODE__ = !!data.enable_dual_mode;
  if (typeof data.ui_layout === 'string') window.__SELKIES_UI_LAYOUT__ = data.ui_layout;
  if (Array.isArray(data.ui_layout_allowed)) {
    window.__SELKIES_UI_LAYOUT_ALLOWED__ = data.ui_layout_allowed.filter((l): l is string => typeof l === 'string');
  }
  if (typeof data.ui_rust === 'boolean') window.__SELKIES_UI_RUST__ = data.ui_rust;
  if (typeof data.ui_rust_shell === 'string') window.__SELKIES_UI_RUST_SHELL__ = data.ui_rust_shell;
  if (Array.isArray(data.ui_rust_shell_allowed)) {
    window.__SELKIES_UI_RUST_SHELL_ALLOWED__ = data.ui_rust_shell_allowed.filter((s): s is string => typeof s === 'string');
  }
  window.__SELKIES_PELORUS__ = data.pelorus === true;
}

/**
 * Waits for the core to have started. It arrives as a separate runtime script,
 * is never bundled here, and starts by itself on the server's status, or here
 * on a page that asked for none; a page that has loaded without it goes on.
 */
async function coreStarted(): Promise<void> {
  while (!window.__SELKIES_CORE_STARTED__) {
    if (document.readyState === 'complete' && typeof window.selkiesCoreInitialize !== 'function') {
      console.error('selkies-core.js did not load; cannot initialize streaming');
      return;
    }
    if (!window.__SELKIES_STATUS__ && typeof window.selkiesCoreInitialize === 'function') {
      window.selkiesCoreInitialize();
      return;
    }
    await new Promise((resolve) => { setTimeout(resolve, 10); });
  }
}

const currentHash = urlFragmentKeyword();
const noDashboardModes = ['#shared', '#player2', '#player3', '#player4'];
const sharedDisplayHash = /^#display(?:[1-9]\d+|[2-9])-shared$/.test(currentHash);
const viewOnlyQuery = queryViewOnly();
const playerClientModes = ['#player2', '#player3', '#player4'];
/** A display cell in the grid overview embeds this page without its own chrome. */
const embeddedCell = new URLSearchParams(window.location.search).get('embed') === '1';
if (embeddedCell) document.documentElement.dataset.embed = '1';

void (async () => {
  await publishStatus();
  await coreStarted();

  const dashboard = !embeddedCell
    && (getSessionToken() !== '' || viewOnlyQuery || (!noDashboardModes.includes(currentHash) && !sharedDisplayHash));
  const player = !embeddedCell && !dashboard && playerClientModes.includes(currentHash);
  // Nothing on a page with neither asks for what the core said before.
  if (!dashboard && !player) delete window.__SELKIES_EARLY__;
  if (embeddedCell) return;
  if (dashboard) {
    const dashboardRoot = document.createElement('div');
    dashboardRoot.id = 'dashboard-root';
    // Keystrokes on dashboard controls (slider arrows, menu navigation) drive
    // the UI, not the game: the input core skips events whose target sits
    // under an allow-native-input ancestor.
    dashboardRoot.classList.add('allow-native-input');
    document.body.appendChild(dashboardRoot);
    const mount = document.getElementById('root');
    if (!mount) {
      console.error("CRITICAL: Dashboard mount point #root not found. Primary dashboard will not render.");
      return;
    }
    const wanted = window.__SELKIES_UI_RUST__ === true;
    // Loaded here alone, as every other page would carry its 150 kB; without it the usual dashboard stands in.
    const rust = wanted ? await import('./rust-ui/interface').catch((err: unknown) => {
      console.error('The Rust interface did not load:', err);
      return null;
    }) : null;
    // Its canvas and its module are made once, which the double effects of strict mode would undo.
    const app = <App dashboardRoot={dashboardRoot} interface={rust?.default} missesInterface={wanted && !rust} />;
    ReactDOM.createRoot(mount).render(rust ? app : <React.StrictMode>{app}</React.StrictMode>);
  } else if (player) {
    const playerRoot = document.createElement('div');
    playerRoot.id = 'player-ui-root';
    document.body.appendChild(playerRoot);
    ReactDOM.createRoot(playerRoot).render(<React.StrictMode><PlayerGamepadButton /></React.StrictMode>);
  }
})();
