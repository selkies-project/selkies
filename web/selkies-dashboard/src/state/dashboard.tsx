/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The state every layout reads and every panel shares, held once above the
 * layout so a layout switch loses nothing and the Ctrl+Shift chords keep
 * working while a layout has its chrome folded.
 *
 * State follows the core's echoes rather than local toggles: a
 * `pipelineControl` or `gamepadControl` request is posted to `window`, and
 * `pipelineStatusUpdate` / `sidebarButtonStatusUpdate` flip the state once
 * whichever core is active has applied the change. The provider also listens
 * for `clientRoleUpdate` (viewers get no control UI, only the floating
 * buttons for what they hold), `viewerGrants` (the gamepad slot and the input
 * a viewer holds, `lib/viewer-grants.ts`), `serverSettings` (the payload
 * every visibility flag derives from), `trackpadModeUpdate`,
 * `gamingModeUpdate`, `keysReleased` (the core let go of every held key, the
 * soft keys' modifiers among them), and the core-owned hotkey message `toggleTouchGamepad`;
 * `toggleDashboard` (Ctrl+Shift+M) is each layout's own, since what folds
 * differs. The touch overlay is driven with `TOUCH_GAMEPAD_SETUP` and
 * `TOUCH_GAMEPAD_VISIBILITY`; the soft keys dispatch synthetic
 * `KeyboardEvent`s on `window`, which the core's input handler consumes like
 * real ones, under `setSynth`; another display opens as a new window on the
 * `#displayN-<direction>` fragment, N the lowest number `displaysUpdate` does not name (`#display2-duplicate` mirrors the primary
 * on Windows), placed with the Window Management API where the browser offers it.
 * @module
 */
import * as React from "react";
import { cleanSessionPageURL, sessionPageURL } from "../../../selkies-web-core/lib/page-url.ts";
import { showVirtualKeyboard as raiseVirtualKeyboard } from "../../../selkies-web-core/lib/virtual-keyboard.ts";
import { PALETTE_CHORDS, PALETTE_KEYS, TOUCH_SCROLL_KEY, TRACKPAD_SPEEDS, TRACKPAD_SPEED_KEY, USER_CHORDS_KEY, chordEvents,
  formatChord, parseChord, readUserChords, writeUserChords, type ChordEvent } from "../../../selkies-web-core/lib/touch-controls.ts";
import { computeRenderableSettings, displayLimit, displaysOf, getLastDisplays, getLastServerSettings, getPrefixedKey, getPrintJobs, hardwareKeyboard, hostDisplayCount,
  displayId as initialDisplayId, isMobileClient, isSecondaryDisplay, isViewerUrlMode, isViewOnlyShare, onCoreMessage, serverSettingsOf,
  storedBool, type Renderable, type ServerSettings, storeItem } from "@/utils";
import { freeDisplayId, getStorageAppName, isDisplayId, ownTabId } from "../../../selkies-web-core/lib/util.ts";
import { dropKept, keepForReload, keptForReload } from "../../../selkies-web-core/lib/page-storage.ts";
import { LAYOUTS, layoutById, resolveLayout, storeLayout, type LayoutSpec } from "@/layouts";
import { errorName, stringOr } from "../../../selkies-web-core/lib/narrow.ts";
import { NO_GRANTS, isViewerGrants, type ViewerGrants } from "../../../selkies-web-core/lib/viewer-grants.ts";

declare global {
  /** One screen of the Window Management API, with its place on the desktop. */
  interface ScreenDetailed extends Screen {
    left: number;
    top: number;
    availLeft: number;
    availTop: number;
  }

  interface Window {
    /** The Window Management API's screens, which Chromium grants on a permission. */
    getScreenDetails(): Promise<{ currentScreen: ScreenDetailed; screens: ScreenDetailed[] }>;
  }
}

export { PALETTE_CHORDS, PALETTE_KEYS, TRACKPAD_SPEEDS };

/** The element universalTouchGamepad draws its overlay into. */
export const TOUCH_GAMEPAD_HOST_DIV_ID = "touch-gamepad-host";
/** Where the logo and the branding link to. */
export const PROJECT_URL = "https://github.com/selkies-project/selkies";

/** The page's attached-keyboard verdict, listening from load. */
export const keyboardWatch = hardwareKeyboard();

/** Whether a hardware keyboard is attached, which keeps the system's on-screen one down. */
export function useKeyboardAttached(): boolean {
  return React.useSyncExternalStore(keyboardWatch.subscribe, keyboardWatch.attached);
}

/** The soft modifier keys and whether each is held. */
export interface HeldKeys { Control: boolean; Alt: boolean; Meta: boolean }

/** A screen per side a second display can be placed on; `null` for a side with no screen measured. */
export type Placements = Partial<Record<"up" | "down" | "left" | "right", ScreenDetailed | null>> | null;

/** What `useDashboard` hands every layout and panel. */
export interface DashboardState {
  /** The last `serverSettings` payload, null before the stream connects. */
  serverSettings: ServerSettings | null;
  /** Every visibility flag derived from it. */
  renderable: Renderable;
  /** `ui_title`. */
  uiTitle: string;
  /** `ui_show_logo`. */
  uiShowLogo: boolean;
  /** The server demoted this page to a viewer, or its URL names one. */
  isViewer: boolean;
  /** The URL is a `?view=1` share link: the dashboard keeps display switching but no manager. */
  isViewShare: boolean;
  /** What this page holds as a viewer: a gamepad slot, the keyboard and pointer. */
  viewerGrants: ViewerGrants;
  /** This page is the `#display2` window. */
  isSecondaryDisplay: boolean;
  /** A mobile user agent, or a touch seen this session. */
  isTouch: boolean;
  /** Gaming mode holds the pointer and keyboard. */
  isGamingMode: boolean;
  /** The layout on screen. */
  layout: LayoutSpec;
  /** The layouts the server lets this page pick from; one hides the toggle. */
  layoutChoices: LayoutSpec[];
  /** Switches the layout and stores the pick. */
  setLayout: (id: string) => void;
  video: boolean;
  audio: boolean;
  microphone: boolean;
  webcam: boolean;
  gamepad: boolean;
  midi: boolean;
  toggleVideo: () => void;
  toggleAudio: () => void;
  toggleMicrophone: () => void;
  toggleWebcam: () => void;
  toggleGamepad: () => void;
  toggleMidi: () => void;
  /** The on-screen touch gamepad is shown. */
  touchGamepad: boolean;
  toggleTouchGamepad: () => void;
  trackpad: boolean;
  toggleTrackpad: () => void;
  trackpadSpeed: number;
  setTrackpadSpeed: (value: number) => void;
  /** A one-finger drag in direct touch scrolls rather than drags. */
  touchScroll: boolean;
  toggleTouchScroll: () => void;
  /**
   * The floating on-screen keyboard button is wanted: on unless turned off,
   * and while a hardware keyboard is in use only where the user turned it on.
   */
  keyboardButton: boolean;
  toggleKeyboardButton: () => void;
  /** Pops the system's on-screen keyboard through the core's assist input; called from the tap's own handler. */
  showVirtualKeyboard: () => void;
  /** The stats overlay is on screen, kept across reloads. */
  statsOpen: boolean;
  setStatsOpen: (open: boolean) => void;
  /** Documents printed so far, which the printing panel and its entry follow. */
  printJobCount: number;
  heldKeys: HeldKeys;
  holdKey: (key: keyof HeldKeys, code: string) => void;
  pressKey: (key: string, code: string) => void;
  playChord: (chord: string) => void;
  userChords: string[];
  /** Adds the chord, false where it does not parse. */
  addChord: (text: string) => boolean;
  removeChord: (name: string) => void;
  /** The sides a second display can go, while the arrows ask; null otherwise. */
  placements: Placements;
  /** Whether the session takes another display, which hides the controls that add one where it does not. */
  canAddScreen: boolean;
  /** Adds a display, placing it unasked where one adjacent screen is measured. */
  addScreen: () => Promise<void>;
  /** Adds a duplicate (mirrored) second display window. */
  duplicateScreen: () => void;
  /** The display this page streams now (`primary` or `displayN`). */
  displayId: string;
  /** Switches this window's stream to another remote display in place. */
  switchDisplay: (displayId: string) => void;
  /** All remote displays are tiled live in a grid over the stream. */
  gridView: boolean;
  /** Shows or hides the all-displays grid overview. */
  toggleGridView: () => void;
  /** Opens the second display's window on `direction`, on `screen` when measured. */
  launchWindow: (direction: string, screen?: ScreenDetailed | null) => boolean;
  /** Opens `displayId` in a new window with a clean URL and that display preselected. */
  openDisplayWindow: (displayId: string) => boolean;
  dismissPlacements: () => void;
  /** Leaves fullscreen when in it, else asks the core for it. */
  toggleFullscreen: () => void;
  /** Leaves fullscreen when in it, else asks the core for gaming mode. */
  toggleGamingMode: () => void;
  /** Tells the core whether the chrome holds input focus. */
  reportChromeOpen: (open: boolean) => void;
  /** The dialog open over the stream, which every layout hosts the same way. */
  dialog: "apps" | "files" | "displays" | null;
  openDialog: (name: "apps" | "files" | "displays") => void;
  closeDialog: () => void;
}

const DashboardContext = React.createContext<DashboardState | null>(null);

/** The shared state; throws outside the provider. */
export function useDashboard(): DashboardState {
  const state = React.useContext(DashboardContext);
  if (!state) throw new Error("useDashboard needs a DashboardProvider");
  return state;
}

const post = (message: object) => window.postMessage(message, window.location.origin);

/**
 * Leaves fullscreen when in it, otherwise asks the core to enter it. Entering
 * is the core's, which owns what each mode locks (plain fullscreen locks
 * neither the pointer nor the keyboard, gaming mode locks both); exiting is
 * the browser's own call through whichever prefixed API exists.
 */
function leaveOrRequest(request: "requestFullscreen" | "requestGamingMode"): void {
  if (!document.fullscreenElement) {
    post({ type: request });
    return;
  }
  const doc: Document & { mozCancelFullScreen?: () => Promise<void>; webkitExitFullscreen?: () => Promise<void>; msExitFullscreen?: () => Promise<void> } = document;
  const exit = doc.exitFullscreen || doc.mozCancelFullScreen || doc.webkitExitFullscreen || doc.msExitFullscreen;
  if (exit) Promise.resolve(exit.call(document)).catch((err: unknown) => console.error("Error exiting fullscreen:", err));
}

/** Dispatches a synthetic KeyboardEvent on `window` for the core's input handler. */
function sendKeyEvent(type: string, key: string, code: string, state: Partial<HeldKeys> & { Shift?: boolean }): void {
  window.dispatchEvent(new KeyboardEvent(type, {
    key, code,
    ctrlKey: !!state.Control, altKey: !!state.Alt, metaKey: !!state.Meta, shiftKey: !!state.Shift,
    bubbles: true, cancelable: true,
  }));
}

/** Marks a page that goes to the primary display to open the grid there. */
const GRID_ASKED_KEY = `${getStorageAppName()}_grid_asked`;
/** Whether this load is that page. */
const gridAsked = !isSecondaryDisplay && keptForReload("sessionStorage", GRID_ASKED_KEY) !== null;
dropKept("sessionStorage", GRID_ASKED_KEY);

/** Every side, with no screen to place the window on: what the arrows offer when nothing can be measured. */
const ANY_SIDE: Placements = { up: null, down: null, left: null, right: null };

/** How long a display whose window was opened counts as there, ahead of the server naming it. */
const DISPLAY_OPENING_MS = 5000;

/** Holds the shared state and feeds it to the layout and the panels. */
export function DashboardProvider({ children }: { children: React.ReactNode }) {
  const [serverSettings, setServerSettings] = React.useState<ServerSettings | null>(getLastServerSettings);
  const renderable = React.useMemo(() => computeRenderableSettings(serverSettings), [serverSettings]);
  const [isViewer, setIsViewer] = React.useState<boolean>(isViewerUrlMode);
  const [currentDisplayId, setCurrentDisplayId] = React.useState<string>(initialDisplayId);
  const [secondaryDisplay, setSecondaryDisplay] = React.useState<boolean>(isSecondaryDisplay);
  const [displays, setDisplays] = React.useState<readonly string[]>(getLastDisplays);
  /** When each display's window was opened, for one whose page the server has not named yet, and on which of the user's screens. */
  const openedDisplays = React.useRef(new Map<string, { at: number; screen: ScreenDetailed | null }>());
  const windowsHost = renderable.secondScreenDuplicate;
  const canAddScreen = renderable.secondScreen && (windowsHost || freeDisplayId(displays, displayLimit(serverSettings)) !== null);
  const [gridView, setGridView] = React.useState(gridAsked);
  // Asked for on another display's page; kept for the page's next load too, which is how the WebRTC client goes to the primary.
  const pendingGridView = React.useRef(false);
  // The grid goes with what it shows: the other displays, or this page's control of them.
  if (gridView && serverSettings && (isViewer || !renderable.secondScreen || hostDisplayCount(serverSettings) < 2)) setGridView(false);
  const [hasDetectedTouch, setHasDetectedTouch] = React.useState(false);
  const [isGamingMode, setIsGamingMode] = React.useState(false);
  const [video, setVideo] = React.useState(true);
  const [audio, setAudio] = React.useState(true);
  const [microphone, setMicrophone] = React.useState(false);
  const [webcam, setWebcam] = React.useState(false);
  const [gamepad, setGamepad] = React.useState(true);
  const [midi, setMidi] = React.useState(false);
  const [touchGamepad, setTouchGamepad] = React.useState(false);
  const touchGamepadSetup = React.useRef(false);
  const [trackpad, setTrackpad] = React.useState(false);
  const [trackpadSpeed, setTrackpadSpeedState] = React.useState<number>(() => {
    const stored = Number.parseFloat(localStorage.getItem(getPrefixedKey(TRACKPAD_SPEED_KEY)) ?? "");
    return TRACKPAD_SPEEDS.includes(stored) ? stored : 1;
  });
  const [touchScroll, setTouchScroll] = React.useState(() => storedBool(TOUCH_SCROLL_KEY, false));
  const [keyboardButton, setKeyboardButton] = React.useState(true);
  // Turned on by the user, which outranks a hardware keyboard's verdict.
  const [keyboardButtonPinned, setKeyboardButtonPinned] = React.useState(false);
  const keyboardAttached = useKeyboardAttached();
  const keyboardButtonShown = keyboardButton && (keyboardButtonPinned || !keyboardAttached);
  const [viewerGrants, setViewerGrants] = React.useState<ViewerGrants>(() => {
    const mirrored = window.selkiesViewerGrants;
    return isViewerGrants(mirrored) ? mirrored : NO_GRANTS;
  });
  const [statsOpen, setStatsOpenState] = React.useState(() => localStorage.getItem(getPrefixedKey("stats_strip")) === "true");
  const [printJobCount, setPrintJobCount] = React.useState(() => getPrintJobs().length);
  const [heldKeys, setHeldKeys] = React.useState<HeldKeys>({ Control: false, Alt: false, Meta: false });
  const [userChords, setUserChords] = React.useState<string[]>(() => readUserChords(localStorage, getPrefixedKey(USER_CHORDS_KEY)));
  const [placements, setPlacements] = React.useState<Placements>(null);
  const [layoutPick, setLayoutPick] = React.useState<string | null>(null);
  const [dialog, setDialog] = React.useState<"apps" | "files" | "displays" | null>(null);

  // The layout the server allows and names: the status probe before the
  // stream connects, the settings payload after.
  const layoutSetting = serverSettings?.ui_layout;
  const layoutAllowed: string[] | null = layoutSetting?.allowed ?? window.__SELKIES_UI_LAYOUT_ALLOWED__ ?? null;
  const layoutChoices = React.useMemo(
    () => (layoutAllowed ? LAYOUTS.filter((layout) => layoutAllowed.includes(layout.id)) : LAYOUTS),
    [layoutAllowed]);
  const layout = React.useMemo(() => {
    const serverValue = layoutSetting?.value ?? window.__SELKIES_UI_LAYOUT__ ?? null;
    if (layoutPick && layoutChoices.some((choice) => choice.id === layoutPick)) return layoutById(layoutPick);
    return resolveLayout(stringOr(serverValue) ?? null, layoutAllowed);
  }, [layoutSetting, layoutPick, layoutChoices, layoutAllowed]);
  const setLayout = React.useCallback((id: string) => {
    storeLayout(id);
    setLayoutPick(id);
  }, []);
  // Named on the document for what sits outside the layout: the dialogs
  // portaled to the body take the sidebar's palette while it is the layout.
  React.useEffect(() => {
    document.documentElement.dataset.layout = layout.id;
  }, [layout]);

  /** Hides the touch overlay (once set up); a no-op while it is not showing. */
  const hideTouchGamepad = React.useCallback(() => {
    setTouchGamepad((active) => {
      if (active && touchGamepadSetup.current) {
        post({ type: "TOUCH_GAMEPAD_VISIBILITY", payload: { visible: false, targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID } });
      }
      return false;
    });
  }, []);

  // A viewer whose slot is taken away loses the overlay with it, and every page does on a host without gamepads:
  // its presses would go nowhere.
  React.useEffect(() => {
    if ((isViewer && !viewerGrants.pad) || !renderable.hostGamepads) hideTouchGamepad();
  }, [isViewer, viewerGrants.pad, renderable.hostGamepads, hideTouchGamepad]);

  const toggleTouchGamepad = React.useCallback(() => {
    if (!renderable.hostGamepads) return;
    setTouchGamepad((active) => {
      const next = !active;
      if (next && !touchGamepadSetup.current) {
        post({ type: "TOUCH_GAMEPAD_SETUP", payload: { targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID, visible: true } });
        touchGamepadSetup.current = true;
      } else if (touchGamepadSetup.current) {
        post({ type: "TOUCH_GAMEPAD_VISIBILITY", payload: { visible: next, targetDivId: TOUCH_GAMEPAD_HOST_DIV_ID } });
      }
      return next;
    });
  }, [renderable.hostGamepads]);

  React.useEffect(() => {
    const offMessages = onCoreMessage((message) => {
      switch (message.type) {
        case "serverSettings":
          setServerSettings(serverSettingsOf(message.payload));
          break;
        case "displaysUpdate":
          setDisplays(displaysOf(message.displays));
          break;
        case "clientRoleUpdate":
          setIsViewer(message.role === "viewer");
          break;
        case "viewerGrants":
          if (isViewerGrants(message)) setViewerGrants({ pad: message.pad, input: message.input });
          break;
        case "pipelineStatusUpdate":
        case "sidebarButtonStatusUpdate":
          if (message.video !== undefined) setVideo(message.video === true);
          if (message.audio !== undefined) setAudio(message.audio === true);
          if (message.microphone !== undefined) setMicrophone(message.microphone === true);
          if (message.webcam !== undefined) setWebcam(message.webcam === true);
          if (message.midi !== undefined) setMidi(message.midi === true);
          if (message.gamepad !== undefined) {
            setGamepad(message.gamepad === true);
            // Gamepad input off takes the touch overlay down with it: its presses would go nowhere.
            if (message.gamepad === false) hideTouchGamepad();
          }
          break;
        case "gamepadControl":
          if (typeof message.enabled === "boolean") setGamepad(message.enabled);
          break;
        case "toggleTouchGamepad":
          toggleTouchGamepad();
          break;
        case "trackpadModeUpdate":
          if (typeof message.enabled === "boolean") setTrackpad(message.enabled);
          break;
        case "gamingModeUpdate":
          setIsGamingMode(!!message.active);
          break;
        case "displayChanged":
          if (typeof message.displayId === "string" && isDisplayId(message.displayId)) {
            dropKept("sessionStorage", GRID_ASKED_KEY);
            setCurrentDisplayId(message.displayId);
            const targetSecondary = message.displayId !== "primary";
            setSecondaryDisplay(targetSecondary);
            if (targetSecondary) {
              pendingGridView.current = false;
              setGridView(false);
            } else if (pendingGridView.current) {
              pendingGridView.current = false;
              setGridView(true);
            }
          }
          break;
        case "keysReleased":
          setHeldKeys((held) => {
            if (!Object.values(held).some(Boolean)) return held;
            post({ type: "setSynth", value: false });
            return { Control: false, Alt: false, Meta: false };
          });
          break;
      }
    });
    const countPrintJobs = () => setPrintJobCount(getPrintJobs().length);
    window.addEventListener("printJobsChanged", countPrintJobs);
    return () => {
      offMessages();
      window.removeEventListener("printJobsChanged", countPrintJobs);
    };
  }, [hideTouchGamepad, toggleTouchGamepad]);

  React.useEffect(() => {
    const root = document.documentElement;
    if (gridView) root.dataset.displayGrid = "true";
    else delete root.dataset.displayGrid;
    return () => { delete root.dataset.displayGrid; };
  }, [gridView]);

  // The first touch enables the touch-specific controls for the session. In
  // the capture phase: in trackpad mode the stream's own handler stops the
  // touch from bubbling, and the first touch is usually on the stream.
  React.useEffect(() => {
    if (isMobileClient) return undefined;
    const detectTouch = () => setHasDetectedTouch(true);
    window.addEventListener("touchstart", detectTouch, { passive: true, capture: true, once: true });
    return () => window.removeEventListener("touchstart", detectTouch, { capture: true });
  }, []);

  React.useEffect(() => {
    storeItem(getPrefixedKey("stats_strip"), String(statsOpen));
  }, [statsOpen]);

  const toggleGamepad = React.useCallback(() => {
    setGamepad((enabled) => {
      post({ type: "gamepadControl", enabled: !enabled });
      if (enabled) hideTouchGamepad();
      return !enabled;
    });
  }, [hideTouchGamepad]);

  const toggleTrackpad = React.useCallback(() => {
    setTrackpad((active) => {
      post({ type: active ? "touchinput:touch" : "touchinput:trackpad" });
      return !active;
    });
  }, []);

  /** The trackpad's speed is client-only; the core persists trackpad_speed itself. */
  const setTrackpadSpeed = React.useCallback((value: number) => {
    setTrackpadSpeedState(value);
    post({ type: "setTrackpadSpeed", value });
  }, []);

  /** One-finger scrolling is client-only; the core persists touch_scroll itself. */
  const toggleTouchScroll = React.useCallback(() => {
    setTouchScroll((active) => {
      post({ type: "setTouchScroll", value: !active });
      return !active;
    });
  }, []);

  /** Turns the button off where it shows, else on and pinned against a hardware keyboard's verdict. */
  const toggleKeyboardButton = React.useCallback(() => {
    const next = !keyboardButtonShown;
    setKeyboardButton(next);
    setKeyboardButtonPinned(next);
  }, [keyboardButtonShown]);

  /**
   * Pops the on-screen keyboard by focusing the core's keyboard-assist input
   * (lib/virtual-keyboard.ts), which the next touch of the stream releases.
   * The focus is made here, within the button's own click: iOS WebKit raises
   * the keyboard only for a focus made while the page handles the user's tap,
   * which the task of a message to the core is not. A viewer types only while
   * it holds input. Asking clears the attached-keyboard verdict, so the
   * floating button comes back.
   */
  const showVirtualKeyboard = React.useCallback(() => {
    if (isViewer && !viewerGrants.input) return;
    keyboardWatch.reset();
    if (!raiseVirtualKeyboard(document.getElementById("overlayInput"))) {
      console.error("Could not find #keyboard-input-assist element to focus.");
    }
  }, [isViewer, viewerGrants.input]);

  /** Toggles a held modifier soft key; the core's synthetic-key mode is raised while any is held. */
  const holdKey = React.useCallback((key: keyof HeldKeys, code: string) => {
    setHeldKeys((held) => {
      const wasHeld = held[key];
      const heldCount = Object.values(held).filter(Boolean).length;
      if (!wasHeld && heldCount === 0) post({ type: "setSynth", value: true });
      else if (wasHeld && heldCount === 1) post({ type: "setSynth", value: false });
      const next = { ...held, [key]: !wasHeld };
      sendKeyEvent(wasHeld ? "keyup" : "keydown", key, code, next);
      return next;
    });
  }, []);

  /** Presses a soft key once, with the held modifiers applied. */
  const pressKey = React.useCallback((key: string, code: string) => {
    sendKeyEvent("keydown", key, code, heldKeys);
    setTimeout(() => sendKeyEvent("keyup", key, code, heldKeys), 50);
  }, [heldKeys]);

  /**
   * Plays a palette chord (`lib/touch-controls.ts`) as the soft keys do, with
   * synthetic mode on for its length unless a soft modifier already has it:
   * its modifiers and key pressed, then after 50 ms released in reverse. A
   * modifier held on a soft key stays held.
   */
  const playChord = React.useCallback((text: string) => {
    const chord = parseChord(text);
    if (!chord) return;
    const holding = Object.values(heldKeys).some(Boolean);
    if (!holding) post({ type: "setSynth", value: true });
    const events = chordEvents(chord, heldKeys);
    const firstUp = events.findIndex((e: ChordEvent) => e.type === "keyup");
    events.slice(0, firstUp).forEach((e: ChordEvent) => sendKeyEvent(e.type, e.key, e.code, e.state));
    setTimeout(() => {
      events.slice(firstUp).forEach((e: ChordEvent) => sendKeyEvent(e.type, e.key, e.code, e.state));
      if (!holding) post({ type: "setSynth", value: false });
    }, 50);
  }, [heldKeys]);

  /** Adds the chord typed into the palette to the user's own, kept per origin. */
  const addChord = React.useCallback((text: string) => {
    const chord = parseChord(text);
    if (!chord) return false;
    const name = formatChord(chord);
    setUserChords((chords) => {
      const next = chords.includes(name) ? chords : [...chords, name];
      writeUserChords(localStorage, getPrefixedKey(USER_CHORDS_KEY), next);
      return next;
    });
    return true;
  }, []);

  const removeChord = React.useCallback((name: string) => {
    setUserChords((chords) => {
      const next = chords.filter((c) => c !== name);
      writeUserChords(localStorage, getPrefixedKey(USER_CHORDS_KEY), next);
      return next;
    });
  }, []);

  /**
   * Opens another display in a new window, the lowest number neither the
   * session nor a window just opened has, sized to `screen` when the
   * Window Management API supplied one. Not `noopener` in the features: that
   * makes window.open return null even when it opened, leaving a refusal
   * indistinguishable from success, so the opener is severed on the handle.
   * A refusal from an async continuation, whose click activation is spent,
   * leaves the arrows up: an arrow click is a fresh one.
   */
  const launchWindow = React.useCallback((direction: string, screen: ScreenDetailed | null = null) => {
    const now = Date.now();
    const opening = [...openedDisplays.current].filter(([, { at }]) => now - at < DISPLAY_OPENING_MS).map(([id]) => id);
    const free = direction === "duplicate" ? null : freeDisplayId([...displays, ...opening], displayLimit(serverSettings));
    if (free === null && !windowsHost) return false;
    const added = free ?? "display2";
    const url = sessionPageURL(`${added}-${direction}`);
    let features = "resizable=yes,scrollbars=yes";
    if (screen) {
      features += `,left=${screen.availLeft},top=${screen.availTop},width=${screen.availWidth},height=${screen.availHeight}`;
    }
    const opened = window.open(url, "_blank", features);
    if (!opened) {
      console.warn("The display's window was blocked; leaving the placement arrows up.");
      return false;
    }
    openedDisplays.current.set(added, { at: now, screen });
    ownTabId(opened);
    try { opened.opener = null; } catch { /* already navigated away */ }
    setPlacements(null);
    return true;
  }, [displays, serverSettings, windowsHost]);

  /** Opens the second display in duplicate mode (mirrors the primary desktop). */
  const duplicateScreen = React.useCallback(() => {
    launchWindow("duplicate");
  }, [launchWindow]);

  /** Opens one display in a new window, selecting it for that tab and keeping the URL clean where the browser has storage for it. */
  const openDisplayWindow = React.useCallback((displayId: string) => {
    if (!isDisplayId(displayId)) return false;
    const opened = window.open("about:blank", "_blank", "resizable=yes,scrollbars=yes");
    if (!opened) {
      console.warn("Display window was blocked by the browser.");
      return false;
    }
    ownTabId(opened);
    const url = new URL(cleanSessionPageURL());
    try {
      opened.sessionStorage.setItem(`${getStorageAppName()}_selected_display`, displayId);
    } catch {
      // No storage to select it through: the address names it.
      url.searchParams.set("display", displayId);
    }
    try { opened.opener = null; } catch { /* already navigated away */ }
    try {
      opened.location.replace(url.href);
    } catch {
      opened.location.href = url.href;
    }
    return true;
  }, []);

  /** Switches this window's stream to another remote display in place, keeping
   * the URL and the browser window, via the core's `switchDisplay` command. */
  const switchDisplay = React.useCallback((displayId: string) => {
    if (!isDisplayId(displayId)) return;
    const secondary = displayId !== "primary";
    if (secondary && !renderable.secondScreen) return;
    // Out of the grid, which the primary's page shows, a press on the primary leads as well.
    if (displayId === currentDisplayId && !gridView) return;
    if (isViewOnlyShare) {
      const url = new URL(window.location.href);
      if (secondary) url.searchParams.set("display", displayId.replace(/^display/, ""));
      else url.searchParams.delete("display");
      window.location.assign(url.href);
      return;
    }
    if (gridView) {
      pendingGridView.current = false;
      setGridView(false);
      if (secondary) setTimeout(() => post({ type: "switchDisplay", displayId }), 80);
      return;
    }
    post({ type: "switchDisplay", displayId });
  }, [currentDisplayId, gridView, renderable.secondScreen]);

  /** Opens the all-displays grid from the primary page, switching back to it
   * first when this page is showing the second display. */
  const toggleGridView = React.useCallback(() => {
    if (isViewer || !renderable.secondScreen) return;
    if (gridView) {
      pendingGridView.current = false;
      setGridView(false);
      return;
    }
    if (secondaryDisplay) {
      pendingGridView.current = true;
      keepForReload("sessionStorage", GRID_ASKED_KEY, "true");
      post({ type: "switchDisplay", displayId: "primary" });
      return;
    }
    setGridView(true);
  }, [gridView, isViewer, renderable.secondScreen, secondaryDisplay]);

  /**
   * Adds a display. With the Window Management API a single adjacent
   * screen that no display's window was opened on yet is used directly;
   * anything else offers the placement arrows. Asking
   * beats guessing: the API answers nothing without the window-management
   * permission, and a display silently opened to the right of a monitor that
   * sits above or left of this one is what the arrows exist to avoid.
   */
  const addScreen = React.useCallback(async () => {
    if (!("getScreenDetails" in window)) {
      setPlacements(ANY_SIDE);
      return;
    }
    try {
      const details = await window.getScreenDetails();
      const current = details.currentScreen;
      const now = Date.now();
      const taken = [...openedDisplays.current].filter(([id, { at }]) => displays.includes(id) || now - at < DISPLAY_OPENING_MS)
        .map(([, { screen }]) => screen);
      const others = details.screens.filter((s: ScreenDetailed) => s !== current
        && !taken.some((screen) => screen?.left === s.left && screen.top === s.top));
      if (others.length === 0) {
        setPlacements(ANY_SIDE);
        return;
      }
      const found: Record<string, ScreenDetailed> = {};
      for (const s of others) {
        if (!found.right && s.left >= current.left + current.width) found.right = s;
        if (!found.left && s.left + s.width <= current.left) found.left = s;
        if (!found.down && s.top >= current.top + current.height) found.down = s;
        if (!found.up && s.top + s.height <= current.top) found.up = s;
      }
      const sides = Object.keys(found);
      if (sides.length === 1) {
        if (!launchWindow(sides[0], found[sides[0]])) setPlacements(found as Placements);
      } else {
        setPlacements(sides.length > 1 ? (found as Placements) : ANY_SIDE);
      }
    } catch (err) {
      // A refused permission is an ordinary outcome: the arrows still ask.
      if (errorName(err) !== "NotAllowedError") console.error("Error with Window Management API:", err);
      setPlacements(ANY_SIDE);
    }
  }, [displays, launchWindow]);

  const state: DashboardState = {
    serverSettings,
    renderable,
    uiTitle: String(serverSettings?.ui_title?.value ?? "Selkies"),
    uiShowLogo: serverSettings?.ui_show_logo?.value !== false,
    isViewer,
    isViewShare: isViewOnlyShare,
    viewerGrants,
    displayId: currentDisplayId,
    isSecondaryDisplay: secondaryDisplay,
    isTouch: isMobileClient || hasDetectedTouch,
    isGamingMode,
    layout,
    layoutChoices,
    setLayout,
    video, audio, microphone, webcam, gamepad, midi,
    toggleVideo: () => post({ type: "pipelineControl", pipeline: "video", enabled: !video }),
    toggleAudio: () => post({ type: "pipelineControl", pipeline: "audio", enabled: !audio }),
    toggleMicrophone: () => post({ type: "pipelineControl", pipeline: "microphone", enabled: !microphone }),
    toggleWebcam: () => post({ type: "pipelineControl", pipeline: "webcam", enabled: !webcam }),
    toggleGamepad,
    toggleMidi: () => post({ type: "setMidi", value: !midi }),
    touchGamepad,
    toggleTouchGamepad,
    trackpad,
    toggleTrackpad,
    trackpadSpeed,
    setTrackpadSpeed,
    touchScroll,
    toggleTouchScroll,
    keyboardButton: keyboardButtonShown,
    toggleKeyboardButton,
    showVirtualKeyboard,
    statsOpen,
    setStatsOpen: setStatsOpenState,
    printJobCount,
    heldKeys, holdKey, pressKey, playChord, userChords, addChord, removeChord,
    placements, canAddScreen, addScreen, duplicateScreen, switchDisplay, gridView, toggleGridView, launchWindow, openDisplayWindow,
    dismissPlacements: () => setPlacements(null),
    toggleFullscreen: () => leaveOrRequest("requestFullscreen"),
    toggleGamingMode: () => leaveOrRequest("requestGamingMode"),
    reportChromeOpen: (open: boolean) => post({ type: "sidebarVisibilityChanged", isOpen: open }),
    dialog,
    openDialog: setDialog,
    closeDialog: () => setDialog(null),
  };

  return <DashboardContext.Provider value={state}>{children}</DashboardContext.Provider>;
}
