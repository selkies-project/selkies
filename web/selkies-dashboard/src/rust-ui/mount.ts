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
import { translations } from '@/translations';
import { clientTranslations } from '@/translations-client';
import { isSecondaryDisplay } from '@/utils';
import { anewCanvas, mendLostCanvas } from '../../../selkies-web-core/lib/lost-canvas.ts';
import { oneOf } from '../../../selkies-web-core/lib/narrow.ts';
import { TOUCH_GAMEPAD_ID } from '../../../universal-touch-gamepad/universalTouchGamepad.ts';
import { CoreBridge, fetchPresetsJson, focusStream, resolveRustShell } from './core-bridge';
import { flattenDictionary } from './dictionary';
import { SpokenInterface } from './access';
import { coverCutouts } from './cutouts';
import { FieldInput } from './field';
import { CpuPicture, InterfacePicture, detectRealGpu } from './interface-picture';
import type { Session } from './session';
import { PageType } from './type';
import {
  CURSOR_DEFAULT,
  CURSOR_EW_RESIZE,
  CURSOR_GRAB,
  CURSOR_GRABBING,
  CURSOR_NS_RESIZE,
  CURSOR_TEXT,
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
  /** Takes the page's state as it is now. */
  update: (session: Session) => void;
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
  [CURSOR_DEFAULT]: 'default',
  [CURSOR_POINTER]: 'pointer',
  [CURSOR_GRAB]: 'grab',
  [CURSOR_GRABBING]: 'grabbing',
  [CURSOR_EW_RESIZE]: 'ew-resize',
  [CURSOR_NS_RESIZE]: 'ns-resize',
  [CURSOR_TEXT]: 'text',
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

/** What the page itself lays over the interface: its dialogs, their menus, and what dims the page behind them (`index.css`). */
const OVER = '[data-base-ui-portal], [data-slot="dialog-overlay"], [data-slot="dialog-content"]';

/** Whether the browser is one of iOS or iPadOS. */
const isIos = typeof CSS !== 'undefined' && typeof CSS.supports === 'function' && CSS.supports('-webkit-touch-callout', 'none');

/** The question whether a finger is the device's main pointer, as the dashboard's own style sheet asks it. */
const coarsePointer = typeof window.matchMedia === 'function' ? window.matchMedia('(pointer: coarse)') : null;

/**
 * Whether the controls are to have a finger's sizes. A touch does not decide it: a laptop with a
 * touch screen has a mouse as its main pointer, and its controls keep their size when it is touched.
 */
function fingerSized(): boolean {
  return isIos || coarsePointer?.matches === true;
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

/** Reads CSS safe-area inset custom properties (`--sat/--sar/--sab/--sal`) in CSS pixels. */
function readSafeInsets(): [number, number, number, number] {
  const style = getComputedStyle(document.documentElement);
  const px = (prop: string): number => {
    const val = Number.parseFloat(style.getPropertyValue(prop));
    return Number.isFinite(val) && val > 0 ? val : 0;
  };
  return [px('--sat'), px('--sar'), px('--sab'), px('--sal')];
}

/**
 * Measures the true visible viewport box, intersecting `window.innerWidth`/`innerHeight`,
 * `#app`'s live container rect (which tracks `--vh` accurately on Firefox Android when browser
 * toolbars are visible), and `window.visualViewport` (which tracks software keyboard shrink and
 * pinch zoom) so the overlay never overflows past the bottom edge in non-fullscreen mobile mode.
 */
function readVisualViewportBox(): {
  left: number;
  top: number;
  width: number;
  height: number;
} {
  let left = 0;
  let top = 0;
  const widths: number[] = [];
  const heights: number[] = [];

  if (Number.isFinite(window.innerWidth) && window.innerWidth > 0) {
    widths.push(window.innerWidth);
  }
  if (Number.isFinite(window.innerHeight) && window.innerHeight > 0) {
    heights.push(window.innerHeight);
  }
  if (document.documentElement.clientWidth > 0) {
    widths.push(document.documentElement.clientWidth);
  }
  if (document.documentElement.clientHeight > 0) {
    heights.push(document.documentElement.clientHeight);
  }

  const appEl = document.getElementById('app');
  if (appEl) {
    const ar = appEl.getBoundingClientRect();
    if (Number.isFinite(ar.width) && ar.width >= 60 && Number.isFinite(ar.height) && ar.height >= 60) {
      widths.push(ar.width);
      heights.push(ar.height);
      if (Number.isFinite(ar.left) && ar.left >= 0) left = ar.left;
      if (Number.isFinite(ar.top) && ar.top >= 0) top = ar.top;
    }
  }

  const vv = window.visualViewport;
  if (vv && Number.isFinite(vv.width) && vv.width > 0 && Number.isFinite(vv.height) && vv.height > 0) {
    widths.push(vv.width);
    heights.push(vv.height);
    if (Number.isFinite(vv.offsetLeft) && vv.offsetLeft > left) {
      left = vv.offsetLeft;
    }
    if (Number.isFinite(vv.offsetTop) && vv.offsetTop > top) {
      top = vv.offsetTop;
    }
  }

  const width = widths.length > 0 ? Math.max(1, Math.round(Math.min(...widths))) : 1;
  const height = heights.length > 0 ? Math.max(1, Math.round(Math.min(...heights))) : 1;
  return { left: Math.round(left), top: Math.round(top), width, height };
}

/**
 * Mounts the pure-Rust WebAssembly UI overlay into `dashboardRoot`.
 * @param dashboardRoot `#dashboard-root` container created by `main.tsx`.
 * @param onOpen Called when the interface opens, and when it shuts.
 * @returns Handle whose `dispose()` removes the overlay and all listeners.
 */
export async function mountRustUi(dashboardRoot: HTMLElement, onOpen: (open: boolean) => void): Promise<MountedRustUi> {
  const initialBox = readVisualViewportBox();
  let canvas = document.createElement('canvas');
  canvas.id = 'selkies-rust-ui-canvas';
  canvas.className = 'allow-native-input';
  canvas.tabIndex = -1;
  canvas.setAttribute('aria-label', 'Selkies UI Overlay');
  Object.assign(canvas.style, {
    position: 'fixed',
    left: `${initialBox.left}px`,
    top: `${initialBox.top}px`,
    width: `${initialBox.width}px`,
    height: `${initialBox.height}px`,
    zIndex: '2050',
    pointerEvents: 'none',
    touchAction: 'none',
    background: 'transparent',
    outline: 'none',
    display: 'block',
  });
  dashboardRoot.appendChild(canvas);

  let coreBridge: CoreBridge | null = null;
  /** Puts a new canvas in the place of one that is of no use any more, with the focus that one had. */
  const renewCanvas = (): void => {
    const old = canvas;
    const focused = document.activeElement === old;
    canvas = anewCanvas(old);
    old.replaceWith(canvas);
    if (focused) canvas.focus({ preventScroll: true });
  };
  /** What draws on the canvas: the graphics card where there is one, or the processor. */
  const makePicture = (): InterfacePicture | CpuPicture => {
    let made: InterfacePicture | CpuPicture | null = null;
    if (detectRealGpu()) {
      try {
        made = new InterfacePicture(canvas);
      } catch (err) {
        console.warn('WebGL 2 overlay init failed, falling back to 2D canvas:', err);
        // A canvas that was refused one kind of context gets no other, and may be painted as lost.
        renewCanvas();
      }
    }
    made ??= new CpuPicture(canvas);
    console.info(`[selkies-ui] renderer: ${made instanceof InterfacePicture ? 'webgl2' : 'canvas2d'}`);
    return made;
  };
  let picture = makePicture();

  const locale = resolveLocale(navigator.language || 'en');
  const strings = JSON.stringify(flattenDictionary(translations[locale] ?? {}, clientTranslations[locale] ?? {}));
  const type = new PageType();
  const [bridge, presetsJson] = await Promise.all([
    WasmUiBridge.load(type),
    fetchPresetsJson(),
    type.load(strings),
  ]);

  let disposed = false;

  const allowedShells = resolveAllowedShells();
  const initialShell = resolveRustShell(window.__SELKIES_UI_RUST_SHELL__, allowedShells);
  const initialTransport = resolveInitialTransport();
  const initialVp = readVisualViewportBox();
  const initialWidth = initialVp.width;
  const initialHeight = initialVp.height;
  const initialScale = window.devicePixelRatio || 1;
  const initialInsets = readSafeInsets();

  canvas.style.left = `${initialVp.left}px`;
  canvas.style.top = `${initialVp.top}px`;
  picture.resize(initialWidth, initialHeight, initialScale);

  bridge.init({
    shell: initialShell,
    allowed_shells: allowedShells,
    locale,
    strings,
    width: initialWidth,
    height: initialHeight,
    scale: initialScale,
    insets: initialInsets,
    touch: fingerSized(),
    dark: detectDarkMode(),
    presets_json: presetsJson,
    transport: initialTransport,
    is_secondary_display: isSecondaryDisplay,
    edge_swipe: isIos || /Android/.test(navigator.userAgent),
    pelorus: window.__SELKIES_PELORUS__ === true,
  });

  /** Converts viewport client coordinates into canvas-local logical CSS coordinates. */
  const canvasCoords = (clientX: number, clientY: number): [number, number] => {
    const rect = canvas.getBoundingClientRect();
    return [clientX - rect.left, clientY - rect.top];
  };

  const field = new FieldInput(bridge, () => canvas, (input) => { coreBridge?.dispatchInput(input); });

  const spoken = new SpokenInterface(bridge, () => canvas, (input) => { coreBridge?.dispatchInput(input); },
    (shows) => { coreBridge?.followDeviceLists(shows); });

  /**
   * Shows the pointer the interface asks for while it is over the interface, and gives the stream its
   * own back after. The canvas takes no events, so the pointer is the one of the stream's element
   * below, which the core sets inline and `!important`: none at all where it paints the remote one
   * itself. The core also sets it with the mouse at rest, as the remote pointer changes, so the
   * element is watched meanwhile and what the core set is kept as the one to give back. The core's
   * plain `default` and `auto` are not `!important`, which tells them from the interface's.
   */
  let shownCursor = '';
  let streamCursor: [value: string, priority: string] = ['', ''];
  const streamInput = (): HTMLElement | null => document.getElementById('overlayInput');
  const showsOurs = (style: CSSStyleDeclaration): boolean => shownCursor !== ''
    && style.getPropertyValue('cursor') === shownCursor && style.getPropertyPriority('cursor') === 'important';
  const showCursor = (style: CSSStyleDeclaration, next: string): void => {
    if (!showsOurs(style)) streamCursor = [style.getPropertyValue('cursor'), style.getPropertyPriority('cursor')];
    shownCursor = next;
    style.setProperty('cursor', next, 'important');
  };
  const cursorWatch = new MutationObserver(() => {
    const style = streamInput()?.style;
    if (style && shownCursor !== '' && !showsOurs(style)) showCursor(style, shownCursor);
  });
  const syncCursor = (hit: number): void => {
    const next = hit === HIT_PASS_THROUGH ? '' : hit === HIT_UI_CONTROL ? CURSOR_CSS[bridge.cursor()] : 'default';
    const input = streamInput();
    if (!input || next === shownCursor) return;
    if (next === '') {
      cursorWatch.disconnect();
      if (showsOurs(input.style)) input.style.setProperty('cursor', ...streamCursor);
      shownCursor = '';
      return;
    }
    if (shownCursor === '') cursorWatch.observe(input, { attributes: true, attributeFilter: ['style'] });
    showCursor(input.style, next);
  };

  let activePointerId: number | null = null;
  let hoverActive = false;

  const hasPhysicalGamepad = (): boolean => {
    if (typeof navigator.getGamepads !== 'function') return false;
    let pads: (Gamepad | null)[];
    try {
      pads = navigator.getGamepads();
    } catch {
      return false;
    }
    for (let i = 0; i < pads.length; i++) {
      const pad = pads[i];
      if (pad && pad.connected && pad.id !== TOUCH_GAMEPAD_ID) {
        return true;
      }
    }
    return false;
  };

  // The gamepads are read every frame while one is connected, which the browser says, and never otherwise.
  let padPollId: number | null = null;
  let physicalPadConnected = hasPhysicalGamepad();
  const prevPadButtons = new Map<number, boolean[]>();
  const prevComboActive = new Map<number, boolean>();
  /**
   * The pad that walks the interface: the one it was opened or led into with. The session has it at
   * rest meanwhile (`gamepadLent` in `web/selkies-web-core/lib/gamepad.ts`), and every other one as before.
   */
  let leadingPad: number | null = null;
  const lead = (pad: number | null): void => {
    if (pad === leadingPad) return;
    leadingPad = pad;
    window.postMessage({ type: 'gamepadLent', index: pad }, window.location.origin);
  };

  const dispatchPadButton = (buttonName: WasmPadButton): void => {
    if (!coreBridge) return;
    const accepted = coreBridge.dispatchInput({ kind: 'pad_press', button: buttonName });
    if (!accepted) {
      const fallbackKey = padButtonFallbackKey(buttonName);
      if (fallbackKey) {
        coreBridge.dispatchInput({ kind: 'key_press', key: fallbackKey.key, mods: fallbackKey.mods });
      }
    }
  };

  const pollGamepads = (): void => {
    padPollId = null;
    if (disposed || !coreBridge) {
      prevPadButtons.clear();
      prevComboActive.clear();
      return;
    }
    try {
      const captured = bridge.inputCaptured();
      if (!physicalPadConnected) {
        prevPadButtons.clear();
        prevComboActive.clear();
        return;
      }
      const pads = typeof navigator.getGamepads === 'function' ? navigator.getGamepads() : [];
      let anyPhysical = false;
      for (let p = 0; p < pads.length; p++) {
        const pad = pads[p];
        if (!pad || !pad.connected) {
          prevPadButtons.delete(p);
          prevComboActive.delete(p);
          if (leadingPad === p) lead(null);
          continue;
        }
        if (pad.id !== TOUCH_GAMEPAD_ID) {
          anyPhysical = true;
        }
        let prev = prevPadButtons.get(p);
        const chordNow =
          pad.buttons[4]?.pressed === true &&
          pad.buttons[5]?.pressed === true &&
          pad.buttons[9]?.pressed === true;
        if (!prev || prev.length !== pad.buttons.length) {
          prev = pad.buttons.map((b) => b.pressed);
          prevPadButtons.set(p, prev);
          prevComboActive.set(p, chordNow);
          continue;
        }

        const guideNow = pad.buttons[16]?.pressed === true;
        const guidePrev = prev[16] === true;
        const chordPrev = prevComboActive.get(p) === true;
        const toggleTriggered = (guideNow && !guidePrev) || (chordNow && !chordPrev);
        prevComboActive.set(p, chordNow);

        if (toggleTriggered) {
          // One that finds it open by other means is led into it, and shuts it from there.
          if (leadingPad === p || !bridge.isOpen()) dispatchPadButton('guide');
          else if (!bridge.inputCaptured()) coreBridge.toggle(true);
          lead(bridge.inputCaptured() ? p : null);
          for (let i = 0; i < pad.buttons.length; i++) {
            prev[i] = pad.buttons[i]?.pressed === true;
          }
          continue;
        }

        if (captured && leadingPad === p) {
          for (const [idx, buttonName] of STANDARD_PAD_MAP) {
            if (idx === 16) continue;
            const pressed = pad.buttons[idx]?.pressed === true;
            if (pressed && !prev[idx]) {
              dispatchPadButton(buttonName);
            }
            prev[idx] = pressed;
          }
          if (prev.length > 16) {
            prev[16] = guideNow;
          }
        } else {
          for (let i = 0; i < pad.buttons.length; i++) {
            prev[i] = pad.buttons[i]?.pressed === true;
          }
        }
      }
      physicalPadConnected = anyPhysical;
      if (!disposed && physicalPadConnected) {
        padPollId = requestAnimationFrame(pollGamepads);
      } else {
        prevPadButtons.clear();
        prevComboActive.clear();
      }
    } catch (err) {
      console.error('[selkies-ui] gamepad poll error:', err);
      prevPadButtons.clear();
      prevComboActive.clear();
    }
  };

  const syncGamepadPolling = (): void => {
    if (disposed) return;
    if (physicalPadConnected && padPollId === null) {
      padPollId = requestAnimationFrame(pollGamepads);
    } else if (!physicalPadConnected && padPollId !== null) {
      cancelAnimationFrame(padPollId);
      padPollId = null;
      prevPadButtons.clear();
      prevComboActive.clear();
    }
  };

  const onGamepadConnected = (event: GamepadEvent): void => {
    if (event.gamepad.id !== TOUCH_GAMEPAD_ID) {
      physicalPadConnected = true;
    } else {
      physicalPadConnected = hasPhysicalGamepad();
    }
    syncGamepadPolling();
  };

  const onGamepadDisconnected = (): void => {
    physicalPadConnected = hasPhysicalGamepad();
    syncGamepadPolling();
  };

  window.addEventListener('gamepadconnected', onGamepadConnected);
  window.addEventListener('gamepaddisconnected', onGamepadDisconnected);

  // Hold `touch-action: none` on the root document while the overlay is open so mobile
  // compositors (Firefox Android APZ / Chrome Android) never steal vertical drags over sheets,
  // Apps, or Files for browser pan or pull-to-refresh.
  let touchActionHeld = false;
  let prevHtmlTouchAction = '';
  let prevBodyTouchAction = '';
  const syncRootTouchAction = (open: boolean): void => {
    if (open && !touchActionHeld) {
      prevHtmlTouchAction = document.documentElement.style.touchAction;
      prevBodyTouchAction = document.body.style.touchAction;
      document.documentElement.style.touchAction = 'none';
      document.body.style.touchAction = 'none';
      touchActionHeld = true;
    } else if (!open && touchActionHeld) {
      document.documentElement.style.touchAction = prevHtmlTouchAction;
      document.body.style.touchAction = prevBodyTouchAction;
      touchActionHeld = false;
    }
  };

  /** Whether the interface is about to give the keyboard back, by a hotkey it has yet to hear of. */
  let givesBack = false;
  coreBridge = new CoreBridge({
    bridge,
    canvas: () => canvas,
    picture: () => picture,
    allowedShells,
    onSettled: () => {
      field.sync();
      spoken.sync();
    },
    onCaptureChange: (captured) => {
      givesBack = false;
      if (!captured) lead(null);
      onOpen(captured);
      syncGamepadPolling();
    },
    onOpenChange: syncRootTouchAction,
  });
  if (document.fullscreenElement) {
    coreBridge.notifyDisplayMode('fullscreen');
  }
  syncGamepadPolling();
  const unfollowType = type.follow(() => {
    bridge.lettersChanged();
    coreBridge?.scheduleFrame();
  });

  const syncViewport = (): void => {
    if (disposed) return;
    try {
      const box = readVisualViewportBox();
      const w = box.width;
      const h = box.height;
      const scale = window.devicePixelRatio || 1;
      const insets = readSafeInsets();
      canvas.style.left = `${box.left}px`;
      canvas.style.top = `${box.top}px`;
      picture.resize(w, h, scale);
      bridge.setInsets(insets[0], insets[1], insets[2], insets[3]);
      bridge.resize(w, h, scale, fingerSized());
      coreBridge?.scheduleFrame();
    } catch (err) {
      console.error('[selkies-ui] viewport sync error:', err);
    }
  };

  let fullscreenSyncTimer: ReturnType<typeof setTimeout> | null = null;
  const onFullscreenChange = (): void => {
    syncViewport();
    coreBridge?.notifyDisplayMode(document.fullscreenElement ? 'fullscreen' : 'windowed');
    if (fullscreenSyncTimer !== null) {
      clearTimeout(fullscreenSyncTimer);
    }
    fullscreenSyncTimer = setTimeout(() => {
      fullscreenSyncTimer = null;
      syncViewport();
    }, 150);
  };
  document.addEventListener('fullscreenchange', onFullscreenChange);

  const redraw = (): void => {
    bridge.invalidateGpu();
    syncViewport();
    coreBridge?.scheduleFrame();
  };
  let unwatchCanvas = (): void => {};
  /** Sees to the canvas where the browser takes its context back, and gives the focus back where something that shuts hands it to one whose interface is shut by now. */
  const watchCanvas = (): void => {
    canvas.addEventListener('focus', () => { if (!bridge.inputCaptured()) focusStream(); });
    unwatchCanvas = mendLostCanvas(canvas, () => picture.lost(), redraw, () => {
      picture.dispose();
      renewCanvas();
      picture = makePicture();
      watchCanvas();
      redraw();
    });
  };
  watchCanvas();

  const resizeObserver = new ResizeObserver(syncViewport);
  resizeObserver.observe(document.documentElement);
  const appContainer = document.getElementById('app');
  if (appContainer) {
    resizeObserver.observe(appContainer);
  }
  window.addEventListener('resize', syncViewport);
  window.addEventListener('orientationchange', syncViewport);
  window.visualViewport?.addEventListener('resize', syncViewport);
  window.visualViewport?.addEventListener('scroll', syncViewport);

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
  coarsePointer?.addEventListener('change', syncViewport);

  // Three-state synchronous capture-phase DOM input routing:
  // - HIT_PASS_THROUGH (0): untouched pass-through to selkies-web-core.
  // - HIT_UI_CONTROL (1) or active drag: intercept and forward to WASM with cursor hint.
  // - HIT_BACKDROP_DISMISS (2): intercept press/release so WASM dismisses the topmost overlay.
  let suppressMouseSequence = false;
  let suppressMouseTimer: ReturnType<typeof setTimeout> | null = null;

  const clearMouseSuppression = (): void => {
    suppressMouseSequence = false;
    if (suppressMouseTimer !== null) {
      clearTimeout(suppressMouseTimer);
      suppressMouseTimer = null;
    }
  };

  const armMouseSuppression = (): void => {
    suppressMouseSequence = true;
    if (suppressMouseTimer !== null) {
      clearTimeout(suppressMouseTimer);
    }
    suppressMouseTimer = setTimeout(() => {
      suppressMouseTimer = null;
      suppressMouseSequence = false;
    }, 500);
  };

  const shortenMouseSuppression = (): void => {
    if (suppressMouseTimer !== null) {
      clearTimeout(suppressMouseTimer);
    }
    suppressMouseTimer = setTimeout(() => {
      suppressMouseTimer = null;
      suppressMouseSequence = false;
    }, 50);
  };

  // Single-finger touch tap, direct 1:1 handle/scrollbar/slider drag, and kinetic velocity
  // drag-scroll recognizer driven primarily by `PointerEvent` (`pointerType === 'touch'`) with
  // `TouchEvent` blocking and fallback so Firefox Android, Chrome Android, and iOS Safari behave
  // identically.
  const TOUCH_SCROLL_SLOP_PX = 8;
  interface TouchGesture {
    id: number;
    source: 'pointer' | 'touch';
    startX: number;
    startY: number;
    lastX: number;
    lastY: number;
    /** How far from the finger its press counts. */
    offX: number;
    offY: number;
    captured: boolean;
    hitKind: number;
    sliderCandidate: boolean;
    mode: 'pending' | 'drag' | 'scroll';
  }
  let touchStart: TouchGesture | null = null;

  const beginTouchGesture = (id: number, source: 'pointer' | 'touch', fingerX: number, fingerY: number): boolean => {
    const [x, y] = bridge.fingerDown(fingerX, fingerY);
    const hit = bridge.hitTest(x, y);
    if (hit === HIT_PASS_THROUGH) {
      touchStart = null;
      bridge.fingerUp();
      return false;
    }

    armMouseSuppression();
    let mode: 'pending' | 'drag' | 'scroll' = 'pending';
    let sliderCandidate = false;
    if (hit === HIT_UI_CONTROL) {
      // Probe cursor hint at touch origin: activator, stats handle, and interactive scrollbar
      // enter immediate 1:1 drag; horizontal sliders disambiguate slide vs. vertical scroll.
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
      const cur = bridge.cursor();
      if (cur === CURSOR_GRAB || cur === CURSOR_GRABBING || cur === CURSOR_NS_RESIZE) {
        mode = 'drag';
        coreBridge?.dispatchInput({ kind: 'pointer_down', x, y, button: 'left' });
      } else {
        sliderCandidate = cur === CURSOR_EW_RESIZE;
        coreBridge?.dispatchInput({ kind: 'touch_down', x, y });
      }
    }

    touchStart = {
      id,
      source,
      startX: x,
      startY: y,
      lastX: x,
      lastY: y,
      offX: x - fingerX,
      offY: y - fingerY,
      captured: true,
      hitKind: hit,
      sliderCandidate,
      mode,
    };
    return true;
  };

  const moveTouchGesture = (fingerX: number, fingerY: number): void => {
    if (!touchStart?.captured) return;
    const [x, y] = [fingerX + touchStart.offX, fingerY + touchStart.offY];
    if (touchStart.mode === 'drag') {
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
    } else if (touchStart.mode === 'scroll') {
      const dx = touchStart.lastX - x;
      const dy = touchStart.lastY - y;
      coreBridge?.dispatchInput({ kind: 'scroll', x, y, dx, dy });
    } else if (touchStart.hitKind === HIT_UI_CONTROL) {
      const totalDx = x - touchStart.startX;
      const totalDy = y - touchStart.startY;
      const dist = Math.hypot(totalDx, totalDy);
      if (dist >= TOUCH_SCROLL_SLOP_PX) {
        if (touchStart.sliderCandidate && Math.abs(totalDx) >= Math.abs(totalDy)) {
          touchStart.mode = 'drag';
          coreBridge?.dispatchInput({
            kind: 'pointer_down',
            x: touchStart.startX,
            y: touchStart.startY,
            button: 'left',
          });
          coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
        } else {
          touchStart.mode = 'scroll';
          coreBridge?.dispatchInput({
            kind: 'scroll',
            x,
            y,
            dx: -totalDx,
            dy: -totalDy,
          });
        }
      }
    }
    touchStart.lastX = x;
    touchStart.lastY = y;
  };

  const endTouchGesture = (fingerX: number, fingerY: number, canceled: boolean): void => {
    const start = touchStart;
    touchStart = null;
    if (!start?.captured) return;
    const [x, y] = [fingerX + start.offX, fingerY + start.offY];

    if (start.mode === 'drag') {
      coreBridge?.dispatchInput({
        kind: 'pointer_up',
        x: canceled ? -1 : x,
        y: canceled ? -1 : y,
        button: 'left',
      });
    } else if (start.mode === 'scroll') {
      coreBridge?.dispatchInput({
        kind: 'scroll_end',
        x: canceled ? start.lastX : x,
        y: canceled ? start.lastY : y,
      });
    } else if (!canceled) {
      coreBridge?.dispatchInput({ kind: 'touch_tap', x, y });
      field.sync();
    }
    bridge.fingerUp();
    coreBridge?.scheduleFrame();
    shortenMouseSuppression();
  };

  /**
   * Whether a mouse or a pen has gone down on the stream. Until it is let go it is the session's
   * wherever it is, or a drag let go over the interface would stay held there.
   */
  let sessionHolds = false;

  /**
   * Whether an event of a pointer is the session's whatever it is over: what it holds, and all of
   * a locked pointer, whose place is the one it was locked at.
   */
  const isSessions = (event: MouseEvent): boolean => {
    if (activePointerId !== null || touchStart !== null) return false;
    if (document.pointerLockElement !== null) return true;
    if (event.buttons === 0 && /move$/.test(event.type)) sessionHolds = false;
    return sessionHolds;
  };

  /** Whether an event is the written field's own, which then nobody else gets. */
  const isFields = (event: Event): boolean => {
    if (event.target !== field.element || activePointerId !== null || touchStart !== null) return false;
    event.stopImmediatePropagation();
    return true;
  };

  /** Whether an event is on something of the page's own that lies over the interface, which has it to itself. */
  const isOver = ({ target }: Event): boolean =>
    activePointerId === null && touchStart === null && target instanceof Element && target.closest(OVER) !== null;

  /** Leaves the session a press on the stream, by whatever pointer, and the keyboard with it. */
  const letGo = (x: number, y: number): void => {
    if (bridge.pressedBeside()) coreBridge?.scheduleFrame();
    if (bridge.inputCaptured()) coreBridge?.dispatchInput({ kind: 'pointer_down', x, y, button: 'left' });
    if (document.activeElement === canvas) focusStream();
  };

  const onPointerDown = (event: PointerEvent): void => {
    if (event.pointerType !== 'touch') {
      // The first button to go down: none is held any more.
      sessionHolds = false;
      if (isSessions(event)) return;
    }
    if (isFields(event) || isOver(event)) return;
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    if (event.pointerType === 'touch') {
      if (touchStart !== null) {
        // Multi-touch arrived: finalize active single-finger gesture cleanly.
        endTouchGesture(touchStart.lastX, touchStart.lastY, true);
        if (bridge.hitTest(x, y) !== HIT_PASS_THROUGH) {
          event.stopImmediatePropagation();
        }
        return;
      }
      if (beginTouchGesture(event.pointerId, 'pointer', x, y)) {
        event.stopImmediatePropagation();
      } else {
        letGo(x, y);
      }
      return;
    }
    const ownsDrag = activePointerId === event.pointerId;
    const hit = bridge.hitTest(x, y);

    if (hit === HIT_PASS_THROUGH && !ownsDrag) {
      syncCursor(HIT_PASS_THROUGH);
      sessionHolds = true;
      letGo(x, y);
      return;
    }

    activePointerId = event.pointerId;
    armMouseSuppression();
    event.stopImmediatePropagation();
    event.preventDefault();
    coreBridge?.dispatchInput({
      kind: 'pointer_down',
      x,
      y,
      button: mouseButtonOf(event.button),
    });
    // A press beside a list closes it, and the interface is told next that the pointer is over the stream.
    hoverActive = true;
    syncCursor(hit === HIT_BACKDROP_DISMISS ? hit : HIT_UI_CONTROL);
  };

  const onPointerMove = (event: PointerEvent): void => {
    if (event.pointerType !== 'touch' && isSessions(event)) return;
    if (isFields(event)) return;
    if (isOver(event)) {
      syncCursor(HIT_PASS_THROUGH);
      return;
    }
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    if (event.pointerType === 'touch') {
      if (touchStart?.source === 'pointer' && touchStart.id === event.pointerId) {
        event.stopImmediatePropagation();
        moveTouchGesture(x, y);
      } else if (touchStart?.captured || bridge.hitTest(x, y) !== HIT_PASS_THROUGH) {
        event.stopImmediatePropagation();
      }
      return;
    }
    const ownsDrag = activePointerId === event.pointerId;
    const hit = bridge.hitTest(x, y);

    if (ownsDrag || hit === HIT_UI_CONTROL) {
      event.stopImmediatePropagation();
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
      hoverActive = true;
      syncCursor(HIT_UI_CONTROL);
      return;
    }

    if (hit === HIT_BACKDROP_DISMISS) {
      event.stopImmediatePropagation();
    }

    syncCursor(hit);
    if (hoverActive) {
      hoverActive = false;
      coreBridge?.dispatchInput({ kind: 'pointer_move', x, y });
    }
  };

  const onPointerRawUpdate = (event: Event): void => {
    if (!(event instanceof PointerEvent)) return;
    if (event.pointerType !== 'touch' && isSessions(event)) return;
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    if (activePointerId !== null || touchStart !== null || bridge.hitTest(x, y) !== HIT_PASS_THROUGH) {
      event.stopImmediatePropagation();
    }
  };

  const onPointerUp = (event: PointerEvent): void => {
    if (event.pointerType !== 'touch' && isSessions(event)) return;
    if (isFields(event) || isOver(event)) return;
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    if (event.pointerType === 'touch') {
      if (touchStart?.source === 'pointer' && touchStart.id === event.pointerId) {
        event.stopImmediatePropagation();
        endTouchGesture(x, y, false);
      } else if (touchStart?.captured || bridge.hitTest(x, y) !== HIT_PASS_THROUGH) {
        event.stopImmediatePropagation();
      }
      return;
    }
    const ownsDrag = activePointerId === event.pointerId;
    if (ownsDrag) activePointerId = null;
    const hit = bridge.hitTest(x, y);

    if (!ownsDrag && hit === HIT_PASS_THROUGH) {
      syncCursor(HIT_PASS_THROUGH);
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
    syncCursor(bridge.hitTest(x, y));
  };

  const onPointerCancel = (event: PointerEvent): void => {
    if (event.pointerType !== 'touch' && isSessions(event)) {
      sessionHolds = false;
      return;
    }
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    if (event.pointerType === 'touch') {
      if (touchStart?.source === 'pointer' && touchStart.id === event.pointerId) {
        event.stopImmediatePropagation();
        endTouchGesture(x, y, true);
      }
      return;
    }
    const ownsDrag = activePointerId === event.pointerId;
    if (ownsDrag) activePointerId = null;
    const hit = bridge.hitTest(x, y);
    if (!ownsDrag && hit === HIT_PASS_THROUGH) {
      syncCursor(HIT_PASS_THROUGH);
      return;
    }
    event.stopImmediatePropagation();
    event.preventDefault();
    coreBridge?.dispatchInput({
      kind: 'pointer_up',
      // Nowhere, so that nothing is pressed.
      x: -1,
      y: -1,
      button: mouseButtonOf(event.button),
    });
    syncCursor(HIT_PASS_THROUGH);
  };

  const onMouseEvent = (event: MouseEvent): void => {
    if (event.isTrusted && !suppressMouseSequence && isSessions(event)) {
      // The release comes to the session as this event, after the pointer's own.
      if (event.type === 'mouseup' && event.buttons === 0) sessionHolds = false;
      return;
    }
    if (isFields(event) || isOver(event) || spoken.takes(event)) return;
    // The page's own click, on a link it saves a file by or an input it asks for one with, which is nowhere on the screen.
    if (!event.isTrusted) return;
    const [x, y] = canvasCoords(event.clientX, event.clientY);
    const overUi =
      activePointerId !== null ||
      suppressMouseSequence ||
      bridge.hitTest(x, y) !== HIT_PASS_THROUGH;
    if (overUi) {
      event.stopImmediatePropagation();
      event.preventDefault();
    }
    if (event.type === 'click') {
      clearMouseSuppression();
    } else if (event.type === 'mouseup' && suppressMouseSequence) {
      shortenMouseSuppression();
    }
  };

  const onWheel = (event: WheelEvent): void => {
    if (isSessions(event) || isOver(event)) return;
    const [x, y] = canvasCoords(event.clientX, event.clientY);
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

  const onTouchStart = (event: TouchEvent): void => {
    if (isFields(event) || isOver(event)) return;
    // If PointerEvent already claimed this touch, only suppress browser pan/core forwarding.
    if (touchStart?.source === 'pointer') {
      if (event.touches.length !== 1) {
        endTouchGesture(touchStart.lastX, touchStart.lastY, true);
      }
      event.stopImmediatePropagation();
      event.preventDefault();
      return;
    }
    if (event.touches.length !== 1) {
      if (touchStart?.captured) {
        event.stopImmediatePropagation();
        event.preventDefault();
        endTouchGesture(touchStart.lastX, touchStart.lastY, true);
      }
      return;
    }
    const t = event.touches[0];
    const [x, y] = canvasCoords(t.clientX, t.clientY);
    if (beginTouchGesture(t.identifier, 'touch', x, y)) {
      event.stopImmediatePropagation();
      event.preventDefault();
    }
  };

  const onTouchMove = (event: TouchEvent): void => {
    if (isFields(event) || isOver(event)) return;
    if (!touchStart?.captured) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    if (touchStart.source !== 'touch') return;
    for (let i = 0; i < event.changedTouches.length; i++) {
      const candidate = event.changedTouches[i];
      if (candidate.identifier === touchStart.id) {
        const [x, y] = canvasCoords(candidate.clientX, candidate.clientY);
        moveTouchGesture(x, y);
        return;
      }
    }
  };

  const onTouchEnd = (event: TouchEvent): void => {
    if (isFields(event) || isOver(event)) return;
    if (touchStart?.source === 'pointer') {
      event.stopImmediatePropagation();
      // Preserve trusted user activation on touchend when summoning the mobile soft keyboard.
      if (!bridge.wantsTextInput()) {
        event.preventDefault();
      } else {
        field.sync();
      }
      return;
    }
    if (!touchStart) {
      if (bridge.wantsTextInput()) {
        field.sync();
      }
      return;
    }
    for (let i = 0; i < event.changedTouches.length; i++) {
      const candidate = event.changedTouches[i];
      if (candidate.identifier === touchStart.id) {
        const [x, y] = canvasCoords(candidate.clientX, candidate.clientY);
        event.stopImmediatePropagation();
        endTouchGesture(x, y, false);
        if (!bridge.wantsTextInput()) {
          event.preventDefault();
        }
        return;
      }
    }
  };

  const onTouchCancel = (event: TouchEvent): void => {
    if (touchStart?.source === 'pointer') {
      event.stopImmediatePropagation();
      return;
    }
    if (touchStart?.captured) {
      event.stopImmediatePropagation();
      endTouchGesture(touchStart.lastX, touchStart.lastY, true);
    }
  };

  const onKeyDown = (event: KeyboardEvent): void => {
    // A soft key is the page's own event, and for the session.
    if (!event.isTrusted || isOver(event)) return;
    const mods = {
      ctrl: event.ctrlKey,
      shift: event.shiftKey,
      alt: event.altKey,
      meta: event.metaKey,
    };
    const key = keyCodeOf(event);
    const isMenuToggleChord =
      mods.ctrl &&
      mods.shift &&
      key !== null &&
      typeof key !== 'string' &&
      (key.char === 'm' || key.char === 'M');
    if (isMenuToggleChord && event.defaultPrevented) {
      // selkies-web-core already intercepted Ctrl+Shift+M and posted
      // `{ type: 'toggleDashboard' }`; avoid double-toggling the overlay.
      // A key typed before that is heard is the session's already, if the
      // interface is to give the keyboard back, which it does whenever it has it.
      if (bridge.inputCaptured() && !event.repeat) {
        givesBack = true;
        focusStream();
      }
      return;
    }

    // While the interface is shut, Ctrl+Shift+P is the session's, whose editors open their own palette with it.
    const captured = bridge.inputCaptured() && !givesBack;
    const isGlobalChord =
      isMenuToggleChord ||
      (captured &&
        mods.ctrl &&
        mods.shift &&
        key !== null &&
        typeof key !== 'string' &&
        (key.char === 'p' || key.char === 'P'));

    // A field takes its keys itself; the session must not have them as well.
    if (event.target === field.element) {
      if (!isGlobalChord) {
        field.key(event);
        event.stopImmediatePropagation();
        return;
      }
    }
    if (!isGlobalChord && !captured) return;

    const isPrintableText =
      !isGlobalChord &&
      captured &&
      !mods.ctrl &&
      !mods.alt &&
      !mods.meta &&
      !event.isComposing &&
      Array.from(event.key).length === 1;

    if (isPrintableText) {
      event.stopImmediatePropagation();
      event.preventDefault();
      coreBridge?.dispatchInput({ kind: 'text_input', text: event.key });
      return;
    }

    if (!key) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    if (isMenuToggleChord) coreBridge?.toggle(mods.alt || mods.meta);
    else coreBridge?.dispatchInput({ kind: 'key_press', key, mods });
  };

  // Of a button let go over another window the page is told nothing.
  const onBlur = (): void => { sessionHolds = false; };
  window.addEventListener('blur', onBlur);
  window.addEventListener('pointerdown', onPointerDown, { capture: true });
  window.addEventListener('pointermove', onPointerMove, { capture: true });
  window.addEventListener('pointerrawupdate', onPointerRawUpdate, { capture: true });
  window.addEventListener('pointerup', onPointerUp, { capture: true });
  window.addEventListener('pointercancel', onPointerCancel, { capture: true });
  window.addEventListener('mousedown', onMouseEvent, { capture: true });
  window.addEventListener('mousemove', onMouseEvent, { capture: true });
  window.addEventListener('mouseup', onMouseEvent, { capture: true });
  window.addEventListener('click', onMouseEvent, { capture: true });
  window.addEventListener('dblclick', onMouseEvent, { capture: true });
  window.addEventListener('contextmenu', onMouseEvent, { capture: true });
  window.addEventListener('wheel', onWheel, { capture: true, passive: false });
  window.addEventListener('touchstart', onTouchStart, { capture: true, passive: false });
  window.addEventListener('touchmove', onTouchMove, { capture: true, passive: false });
  window.addEventListener('touchend', onTouchEnd, { capture: true, passive: false });
  window.addEventListener('touchcancel', onTouchCancel, { capture: true });
  window.addEventListener('keydown', onKeyDown, { capture: true });
  // The window's change of size that follows hands the interface the insets.
  const uncoverCutouts = coverCutouts(document);

  return {
    update: (session) => { coreBridge?.update(session); },
    dispose(): void {
      disposed = true;
      lead(null);
      syncCursor(HIT_PASS_THROUGH);
      syncRootTouchAction(false);
      clearMouseSuppression();
      if (fullscreenSyncTimer !== null) {
        clearTimeout(fullscreenSyncTimer);
        fullscreenSyncTimer = null;
      }
      if (padPollId !== null) {
        cancelAnimationFrame(padPollId);
        padPollId = null;
      }
      prevPadButtons.clear();
      prevComboActive.clear();
      resizeObserver.disconnect();
      document.removeEventListener('fullscreenchange', onFullscreenChange);
      window.removeEventListener('resize', syncViewport);
      window.removeEventListener('orientationchange', syncViewport);
      window.visualViewport?.removeEventListener('resize', syncViewport);
      window.visualViewport?.removeEventListener('scroll', syncViewport);
      coarsePointer?.removeEventListener('change', syncViewport);
      window.removeEventListener('gamepadconnected', onGamepadConnected);
      window.removeEventListener('gamepaddisconnected', onGamepadDisconnected);
      dprMql?.removeEventListener('change', onDprChange);
      window.removeEventListener('blur', onBlur);
      window.removeEventListener('pointerdown', onPointerDown, { capture: true });
      window.removeEventListener('pointermove', onPointerMove, { capture: true });
      window.removeEventListener('pointerrawupdate', onPointerRawUpdate, { capture: true });
      window.removeEventListener('pointerup', onPointerUp, { capture: true });
      window.removeEventListener('pointercancel', onPointerCancel, { capture: true });
      window.removeEventListener('mousedown', onMouseEvent, { capture: true });
      window.removeEventListener('mousemove', onMouseEvent, { capture: true });
      window.removeEventListener('mouseup', onMouseEvent, { capture: true });
      window.removeEventListener('click', onMouseEvent, { capture: true });
      window.removeEventListener('dblclick', onMouseEvent, { capture: true });
      window.removeEventListener('contextmenu', onMouseEvent, { capture: true });
      window.removeEventListener('wheel', onWheel, { capture: true });
      window.removeEventListener('touchstart', onTouchStart, { capture: true });
      window.removeEventListener('touchmove', onTouchMove, { capture: true });
      window.removeEventListener('touchend', onTouchEnd, { capture: true });
      window.removeEventListener('touchcancel', onTouchCancel, { capture: true });
      window.removeEventListener('keydown', onKeyDown, { capture: true });
      coreBridge?.dispose();
      unwatchCanvas();
      picture.dispose();
      field.dispose();
      spoken.dispose();
      unfollowType();
      uncoverCutouts();
      canvas.remove();
    },
  };
}
