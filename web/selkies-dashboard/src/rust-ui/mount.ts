/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Browser host bootstrap for the opt-in pure-Rust WebAssembly UI overlay.
 *
 * Creates the full-viewport transparent overlay `<canvas>` inside
 * `#dashboard-root` (with `pointer-events: none` at all times for true desktop
 * pass-through), probes WebGL 2 hardware capability (`InterfacePicture` vs.
 * `CpuPicture`), loads `selkies_ui_wasm.wasm` through `WasmUiBridge`, wires
 * `ResizeObserver`, `devicePixelRatio`, three-state hit-tested pointer/wheel/touch
 * routing, host cursor hints, keyboard, and dashboard-only gamepad polling, and
 * starts `CoreBridge`.
 * @module
 */
import { resolveLocale } from '@/i18n';
import { isMobileClient, isSecondaryDisplay } from '@/utils';
import { oneOf } from '../../../selkies-web-core/lib/narrow.ts';
import { CoreBridge, fetchPresetsJson, resolveRustShell } from './core-bridge';
import { CpuPicture, InterfacePicture, detectRealGpu } from './interface-picture';
import {
  CURSOR_DEFAULT,
  CURSOR_EW_RESIZE,
  CURSOR_GRAB,
  CURSOR_GRABBING,
  CURSOR_POINTER,
  HIT_BACKDROP_DISMISS,
  HIT_PASS_THROUGH,
  HIT_UI_CONTROL,
  RUST_SHELL_IDS,
  WasmUiBridge,
  type CursorKind,
  type RustShellId,
  type WasmKeyCode,
  type WasmMouseButton,
  type WasmPadButton,
  type WasmTransportKind,
} from './wasm-bridge';

/** Teardown handle returned by `mountRustUi`. */
export interface MountedRustUi {
  /** Stops all listeners, timers, observers, and releases GPU resources. */
  dispose: () => void;
}

/** Standard Gamepad API button index to `PadButton` mapping. */
const STANDARD_PAD_MAP: ReadonlyArray<readonly [number, WasmPadButton]> = [
  [0, 'south'],
  [1, 'east'],
  [2, 'west'],
  [3, 'north'],
  [4, 'l1'],
  [5, 'r1'],
  [6, 'l2'],
  [7, 'r2'],
  [8, 'select'],
  [9, 'start'],
  [12, 'up'],
  [13, 'down'],
  [14, 'left'],
  [15, 'right'],
  [16, 'guide'],
];

const CURSOR_CSS: Readonly<Record<CursorKind, string>> = {
  [CURSOR_DEFAULT]: '',
  [CURSOR_POINTER]: 'pointer',
  [CURSOR_GRAB]: 'grab',
  [CURSOR_GRABBING]: 'grabbing',
  [CURSOR_EW_RESIZE]: 'ew-resize',
};

const KEY_NAME_MAP: Readonly<Record<string, WasmKeyCode>> = {
  ArrowUp: 'arrow_up',
  ArrowDown: 'arrow_down',
  ArrowLeft: 'arrow_left',
  ArrowRight: 'arrow_right',
  Enter: 'enter',
  Escape: 'escape',
  Tab: 'tab',
  ' ': 'space',
  Backspace: 'backspace',
  Delete: 'delete',
  Home: 'home',
  End: 'end',
  PageUp: 'page_up',
  PageDown: 'page_down',
  F1: 'f1',
  F2: 'f2',
  F3: 'f3',
  F4: 'f4',
  F5: 'f5',
  F6: 'f6',
  F7: 'f7',
  F8: 'f8',
  F9: 'f9',
  F10: 'f10',
  F11: 'f11',
  F12: 'f12',
  '/': 'slash',
  '`': 'backquote',
};

/** Maps a DOM `MouseEvent.button` integer to a `WasmMouseButton`. */
function mouseButtonOf(button: number): WasmMouseButton {
  if (button === 2) return 'right';
  if (button === 1) return 'middle';
  return 'left';
}

/** Maps a DOM `KeyboardEvent.key` string to a normalized `WasmKeyCode`, or null when unmapped. */
function keyCodeOf(event: KeyboardEvent): WasmKeyCode | null {
  const mapped = KEY_NAME_MAP[event.key];
  if (mapped) return mapped;
  const chars = Array.from(event.key);
  if (chars.length === 1) return { char: chars[0] };
  return null;
}

/** Detects whether the user or browser currently prefers dark appearance. */
function detectDarkMode(): boolean {
  try {
    const stored = localStorage.getItem('theme');
    if (stored === 'dark') return true;
    if (stored === 'light') return false;
  } catch {
    // Storage unavailable.
  }
  return typeof window.matchMedia === 'function' && window.matchMedia('(prefers-color-scheme: dark)').matches;
}

/** Detects whether the device primarily uses coarse touch pointers. */
function detectTouch(): boolean {
  if (isMobileClient) return true;
  return typeof window.matchMedia === 'function' && window.matchMedia('(pointer: coarse)').matches;
}

/** Filters server-advertised allowed shells into validated `RustShellId` values. */
function resolveAllowedShells(): RustShellId[] {
  const raw = window.__SELKIES_UI_RUST_SHELL_ALLOWED__;
  if (!Array.isArray(raw) || raw.length === 0) return [...RUST_SHELL_IDS];
  const valid: RustShellId[] = [];
  for (const item of raw) {
    const shell = oneOf(item, RUST_SHELL_IDS);
    if (shell && !valid.includes(shell)) valid.push(shell);
  }
  return valid.length > 0 ? valid : [...RUST_SHELL_IDS];
}

/** Resolves the initial transport name from the `/api/status` probe. */
function resolveInitialTransport(): WasmTransportKind {
  return window.__SELKIES_STREAMING_MODE__ === 'webrtc' ? 'webrtc' : 'websockets';
}

/**
 * Fallback keyboard mapping for console gamepad buttons when a WASM build
 * parses `UiInput` directly without a custom `pad_press` DTO.
 */
function padButtonFallbackKey(
  button: WasmPadButton,
): { key: WasmKeyCode; mods: { ctrl: boolean; shift: boolean; alt: boolean; meta: boolean } } | null {
  const none = { ctrl: false, shift: false, alt: false, meta: false };
  switch (button) {
    case 'up':
      return { key: 'arrow_up', mods: none };
    case 'down':
      return { key: 'arrow_down', mods: none };
    case 'left':
      return { key: 'arrow_left', mods: none };
    case 'right':
      return { key: 'arrow_right', mods: none };
    case 'south':
      return { key: 'enter', mods: none };
    case 'east':
      return { key: 'escape', mods: none };
    case 'guide':
      return { key: { char: 'm' }, mods: { ctrl: true, shift: true, alt: false, meta: false } };
    default:
      return null;
  }
}

/**
 * Mounts the pure-Rust WebAssembly UI overlay into `dashboardRoot`.
 * @param dashboardRoot `#dashboard-root` container created by `main.tsx`.
 * @returns Handle whose `dispose()` removes the overlay and all listeners.
 */
export async function mountRustUi(dashboardRoot: HTMLElement): Promise<MountedRustUi> {
  const canvas = document.createElement('canvas');
  canvas.id = 'selkies-rust-ui-canvas';
  canvas.className = 'allow-native-input';
  canvas.tabIndex = -1;
  canvas.setAttribute('aria-label', 'Selkies UI Overlay');
  Object.assign(canvas.style, {
    position: 'fixed',
    inset: '0',
    width: '100vw',
    height: '100vh',
    zIndex: '2050',
    pointerEvents: 'none',
    touchAction: 'none',
    background: 'transparent',
    outline: 'none',
    display: 'block',
  });
  dashboardRoot.appendChild(canvas);

  let coreBridge: CoreBridge | null = null;
  let gpuPicture: InterfacePicture | null = null;
  let cpuPicture: CpuPicture | null = null;
  let onGpuRestored: () => void = () => {};

  if (detectRealGpu()) {
    try {
      gpuPicture = new InterfacePicture(canvas, () => {
        onGpuRestored();
      });
    } catch (err) {
      console.warn('WebGL 2 overlay init failed, falling back to 2D canvas:', err);
      gpuPicture = null;
    }
  }
  if (!gpuPicture) {
    cpuPicture = new CpuPicture(canvas);
  }
  console.info(`[selkies-ui] renderer: ${gpuPicture ? 'webgl2' : 'canvas2d'}`);

  const [bridge, presetsJson] = await Promise.all([
    WasmUiBridge.load(),
    fetchPresetsJson(),
  ]);

  let touchActive = detectTouch();
  let darkActive = detectDarkMode();

  const allowedShells = resolveAllowedShells();
  const initialShell = resolveRustShell(window.__SELKIES_UI_RUST_SHELL__, allowedShells);
  const initialTransport = resolveInitialTransport();
  const initialWidth = Math.max(1, Math.round(window.innerWidth));
  const initialHeight = Math.max(1, Math.round(window.innerHeight));
  const initialScale = Math.max(1, window.devicePixelRatio || 1);

  if (gpuPicture) {
    gpuPicture.resize(initialWidth, initialHeight, initialScale);
  } else if (cpuPicture) {
    cpuPicture.resize(initialWidth, initialHeight);
  }

  bridge.init({
    shell: initialShell,
    allowed_shells: allowedShells,
    locale: resolveLocale(navigator.language || 'en'),
    width: initialWidth,
    height: initialHeight,
    scale: initialScale,
    touch: touchActive,
    dark: darkActive,
    presets_json: presetsJson,
    transport: initialTransport,
    is_secondary_display: isSecondaryDisplay,
    pelorus: window.__SELKIES_PELORUS__ === true,
  });

  // Gamepad polling runs ONLY while the dashboard captures input (zero idle CPU).
  let padPollId: number | null = null;
  const prevPadButtons = new Map<number, boolean[]>();

  const pollGamepads = (): void => {
    if (!coreBridge || !bridge.inputCaptured()) {
      padPollId = null;
      prevPadButtons.clear();
      return;
    }
    const pads = typeof navigator.getGamepads === 'function' ? navigator.getGamepads() : [];
    for (let p = 0; p < pads.length; p++) {
      const pad = pads[p];
      if (!pad || !pad.connected) {
        prevPadButtons.delete(p);
        continue;
      }
      let prev = prevPadButtons.get(p);
      if (!prev || prev.length !== pad.buttons.length) {
        prev = pad.buttons.map((b) => b.pressed);
        prevPadButtons.set(p, prev);
        continue;
      }
      for (const [idx, buttonName] of STANDARD_PAD_MAP) {
        const pressed = pad.buttons[idx]?.pressed === true;
        if (pressed && !prev[idx]) {
          const accepted = coreBridge.dispatchInput({ kind: 'pad_press', button: buttonName });
          if (!accepted) {
            const fallbackKey = padButtonFallbackKey(buttonName);
            if (fallbackKey) {
              coreBridge.dispatchInput({ kind: 'key_press', key: fallbackKey.key, mods: fallbackKey.mods });
            }
          }
        }
        prev[idx] = pressed;
      }
    }
    if (bridge.inputCaptured()) {
      padPollId = requestAnimationFrame(pollGamepads);
    } else {
      padPollId = null;
      prevPadButtons.clear();
    }
  };

  const setGamepadPolling = (active: boolean): void => {
    if (active && padPollId === null) {
      prevPadButtons.clear();
      padPollId = requestAnimationFrame(pollGamepads);
    } else if (!active && padPollId !== null) {
      cancelAnimationFrame(padPollId);
      padPollId = null;
      prevPadButtons.clear();
    }
  };

  coreBridge = new CoreBridge({
    bridge,
    dashboardRoot,
    canvas,
    gpuPicture,
    cpuPicture,
    allowedShells,
    initialTransport,
    initialPresetsJson: presetsJson,
    onCaptureChange: setGamepadPolling,
  });

  const syncViewport = (): void => {
    const w = Math.max(1, Math.round(window.innerWidth));
    const h = Math.max(1, Math.round(window.innerHeight));
    const scale = Math.max(1, window.devicePixelRatio || 1);
    if (gpuPicture) {
      gpuPicture.resize(w, h, scale);
    } else if (cpuPicture) {
      cpuPicture.resize(w, h);
    }
    bridge.resize(w, h, scale, touchActive, darkActive);
    coreBridge?.scheduleFrame();
  };

  onGpuRestored = (): void => {
    bridge.invalidateGpu();
    syncViewport();
    coreBridge?.scheduleFrame();
  };

  const resizeObserver = new ResizeObserver(syncViewport);
  resizeObserver.observe(document.documentElement);
  window.addEventListener('resize', syncViewport);

  // Track devicePixelRatio transitions across monitors.
  let dprMql: MediaQueryList | null = null;
  const watchDpr = (): void => {
    if (dprMql) dprMql.removeEventListener('change', onDprChange);
    if (typeof window.matchMedia !== 'function') return;
    dprMql = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
    dprMql.addEventListener('change', onDprChange, { once: true });
  };
  const onDprChange = (): void => {
    syncViewport();
    watchDpr();
  };
  watchDpr();

  // Track OS dark-mode changes when no explicit theme override is stored.
  const darkMql =
    typeof window.matchMedia === 'function' ? window.matchMedia('(prefers-color-scheme: dark)') : null;
  const onDarkChange = (): void => {
    const nextDark = detectDarkMode();
    if (nextDark === darkActive) return;
    darkActive = nextDark;
    syncViewport();
    coreBridge?.notifyTheme(darkActive);
  };
  darkMql?.addEventListener('change', onDarkChange);

  // Manage body cursor override strictly while hovering or dragging overlay controls.
  let appliedCursor = '';
  const syncCursor = (active: boolean): void => {
    const next = active ? CURSOR_CSS[bridge.cursor()] : '';
    if (next !== appliedCursor) {
      appliedCursor = next;
      document.body.style.cursor = next;
    }
  };

  // Three-state synchronous capture-phase DOM input routing:
  // - HIT_PASS_THROUGH (0): untouched pass-through to selkies-web-core.
  // - HIT_UI_CONTROL (1) or active drag: intercept and forward to WASM with cursor hint.
  // - HIT_BACKDROP_DISMISS (2): intercept press/release so WASM dismisses the topmost overlay.
  let activePointerId: number | null = null;
  let hoverActive = false;

  const onPointerDown = (event: PointerEvent): void => {
    if (event.pointerType === 'touch') {
      if (!touchActive) {
        touchActive = true;
        syncViewport();
      }
      return;
    }
    const x = event.clientX;
    const y = event.clientY;
    const ownsDrag = activePointerId === event.pointerId;
    const hit = bridge.hitTest(x, y);

    if (hit === HIT_PASS_THROUGH && !ownsDrag) {
      syncCursor(false);
      if (document.activeElement === canvas) {
        canvas.blur();
      }
      if (bridge.inputCaptured()) {
        // Release keyboard capture back to the remote desktop without blocking this click.
        coreBridge?.dispatchInput({
          kind: 'pointer_down',
          x,
          y,
          button: mouseButtonOf(event.button),
        });
      }
      return;
    }

    activePointerId = event.pointerId;
    event.stopImmediatePropagation();
    event.preventDefault();
    coreBridge?.dispatchInput({
      kind: 'pointer_down',
      x,
      y,
      button: mouseButtonOf(event.button),
    });
    if (hit === HIT_BACKDROP_DISMISS) {
      hoverActive = false;
      syncCursor(false);
    } else {
      hoverActive = true;
      syncCursor(true);
    }
  };

  const onPointerMove = (event: PointerEvent): void => {
    if (event.pointerType === 'touch') return;
    const x = event.clientX;
    const y = event.clientY;
    const ownsDrag = activePointerId === event.pointerId;
    const hit = bridge.hitTest(x, y);

    if (ownsDrag || hit === HIT_UI_CONTROL) {
      if (ownsDrag) {
        event.stopImmediatePropagation();
      }
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
      hoverActive = true;
      syncCursor(true);
      return;
    }

    syncCursor(false);
    if (hoverActive) {
      hoverActive = false;
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
    }
  };

  const onPointerUp = (event: PointerEvent): void => {
    if (event.pointerType === 'touch') return;
    const x = event.clientX;
    const y = event.clientY;
    const ownsDrag = activePointerId === event.pointerId;
    if (ownsDrag) activePointerId = null;
    const hit = bridge.hitTest(x, y);

    if (!ownsDrag && hit === HIT_PASS_THROUGH) {
      syncCursor(false);
      return;
    }

    event.stopImmediatePropagation();
    event.preventDefault();
    coreBridge?.dispatchInput({
      kind: 'pointer_up',
      x,
      y,
      button: mouseButtonOf(event.button),
    });
    syncCursor(bridge.hitTest(x, y) === HIT_UI_CONTROL);
  };

  const onPointerCancel = (event: PointerEvent): void => {
    if (activePointerId === event.pointerId) {
      activePointerId = null;
      syncCursor(false);
    }
  };

  const onWheel = (event: WheelEvent): void => {
    const x = event.clientX;
    const y = event.clientY;
    const hit = bridge.hitTest(x, y);
    if (hit === HIT_PASS_THROUGH && activePointerId === null) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    if (hit === HIT_UI_CONTROL) {
      coreBridge?.dispatchInput({
        kind: 'scroll',
        x,
        y,
        dx: event.deltaX,
        dy: event.deltaY,
      });
    }
  };

  // Single-finger touch tap and swipe recognizer for mobile/tablet overlays.
  let touchStart: { id: number; x: number; y: number; captured: boolean } | null = null;

  const onTouchStart = (event: TouchEvent): void => {
    if (!touchActive) {
      touchActive = true;
      syncViewport();
    }
    if (event.touches.length !== 1) {
      touchStart = null;
      return;
    }
    const t = event.touches[0];
    const x = t.clientX;
    const y = t.clientY;
    const hit = bridge.hitTest(x, y);
    const captured = hit !== HIT_PASS_THROUGH;
    const edgeSwipeCandidate = !captured && y <= 64;
    if (!captured && !edgeSwipeCandidate) {
      touchStart = null;
      return;
    }
    touchStart = { id: t.identifier, x, y, captured };
    if (captured) {
      event.stopImmediatePropagation();
      event.preventDefault();
    }
  };

  const onTouchEnd = (event: TouchEvent): void => {
    if (!touchStart) return;
    let ended: Touch | null = null;
    for (let i = 0; i < event.changedTouches.length; i++) {
      const candidate = event.changedTouches[i];
      if (candidate.identifier === touchStart.id) {
        ended = candidate;
        break;
      }
    }
    if (!ended) return;

    const start = touchStart;
    touchStart = null;
    const dx = ended.clientX - start.x;
    const dy = ended.clientY - start.y;
    const dist = Math.hypot(dx, dy);

    if (dist >= 40) {
      if (start.captured || (start.y <= 64 && dy > 40)) {
        event.stopImmediatePropagation();
        event.preventDefault();
        coreBridge?.dispatchInput({
          kind: 'touch_swipe',
          from: [start.x, start.y],
          to: [ended.clientX, ended.clientY],
        });
      }
    } else if (start.captured) {
      event.stopImmediatePropagation();
      event.preventDefault();
      coreBridge?.dispatchInput({
        kind: 'touch_tap',
        x: ended.clientX,
        y: ended.clientY,
      });
    }
  };

  const onTouchCancel = (): void => {
    touchStart = null;
  };

  const onKeyDown = (event: KeyboardEvent): void => {
    const key = keyCodeOf(event);
    if (!key) return;
    const mods = {
      ctrl: event.ctrlKey,
      shift: event.shiftKey,
      alt: event.altKey,
      meta: event.metaKey,
    };
    const isMenuToggleChord =
      mods.ctrl &&
      mods.shift &&
      typeof key !== 'string' &&
      (key.char === 'm' || key.char === 'M');
    if (isMenuToggleChord && event.defaultPrevented) {
      // selkies-web-core already intercepted Ctrl+Shift+M and posted
      // `{ type: 'toggleDashboard' }`; avoid double-toggling the overlay.
      return;
    }

    const isGlobalChord =
      isMenuToggleChord ||
      (mods.ctrl && mods.shift && typeof key !== 'string' && (key.char === 'p' || key.char === 'P'));

    if (!isGlobalChord && !bridge.inputCaptured()) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    coreBridge?.dispatchInput({ kind: 'key_press', key, mods });
  };

  window.addEventListener('pointerdown', onPointerDown, { capture: true });
  window.addEventListener('pointermove', onPointerMove, { capture: true });
  window.addEventListener('pointerup', onPointerUp, { capture: true });
  window.addEventListener('pointercancel', onPointerCancel, { capture: true });
  window.addEventListener('wheel', onWheel, { capture: true, passive: false });
  window.addEventListener('touchstart', onTouchStart, { capture: true, passive: false });
  window.addEventListener('touchend', onTouchEnd, { capture: true, passive: false });
  window.addEventListener('touchcancel', onTouchCancel, { capture: true });
  window.addEventListener('keydown', onKeyDown, { capture: true });

  return {
    dispose(): void {
      syncCursor(false);
      setGamepadPolling(false);
      resizeObserver.disconnect();
      window.removeEventListener('resize', syncViewport);
      dprMql?.removeEventListener('change', onDprChange);
      darkMql?.removeEventListener('change', onDarkChange);
      window.removeEventListener('pointerdown', onPointerDown, { capture: true });
      window.removeEventListener('pointermove', onPointerMove, { capture: true });
      window.removeEventListener('pointerup', onPointerUp, { capture: true });
      window.removeEventListener('pointercancel', onPointerCancel, { capture: true });
      window.removeEventListener('wheel', onWheel, { capture: true });
      window.removeEventListener('touchstart', onTouchStart, { capture: true });
      window.removeEventListener('touchend', onTouchEnd, { capture: true });
      window.removeEventListener('touchcancel', onTouchCancel, { capture: true });
      window.removeEventListener('keydown', onKeyDown, { capture: true });
      coreBridge?.dispose();
      gpuPicture?.dispose();
      cpuPicture?.dispose();
      canvas.remove();
    },
  };
}
