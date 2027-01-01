/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The Rust interface as elements, for screen readers and voice control.
 *
 * The interface is drawn on a canvas, of which they see nothing. So each of its
 * controls and texts has an element here, unseen, in its place and with its
 * role, name, and state, and what is done with one goes to the interface by the
 * control's id. The pointer passes through them, and the focus follows the
 * interface's own while it is moved by key.
 * @module
 */
import { focusStream } from './core-bridge';
import type { WasmSaid, WasmUiBridge, WasmUiInput } from './wasm-bridge';

/** The element each role is, with the ARIA role it is given where the element has not got it. */
const ELEMENTS: Readonly<Record<string, readonly [keyof HTMLElementTagNameMap, string]>> = {
  region: ['div', 'region'],
  dialog: ['div', 'dialog'],
  group: ['div', 'group'],
  heading: ['div', 'heading'],
  text: ['div', ''],
  alert: ['div', ''],
  image: ['div', 'img'],
  button: ['button', ''],
  toggle: ['button', ''],
  switch: ['button', 'switch'],
  slider: ['input', ''],
  choice: ['div', 'radiogroup'],
  pick: ['button', 'radio'],
  select: ['button', ''],
  tab: ['button', ''],
  field: ['button', ''],
};

/** The roles whose state is not `aria-checked`, by the attribute it is. */
const STATES: Readonly<Record<string, string>> = { button: 'aria-expanded', toggle: 'aria-pressed', tab: 'aria-current' };

/** What the interface is opened by: the one element Tab finds, for who is not in the stream, which takes every key. */
const HANDLE = 'activator';

/** What a slider's track is divided in. */
const STEPS = 100;

/** How long the elements wait for another change before they follow, in milliseconds. */
const REST = 100;

/** Sets an attribute, or takes it away where it is empty. */
function put(element: Element, name: string, value: string): void {
  if (!value) element.removeAttribute(name);
  else if (element.getAttribute(name) !== value) element.setAttribute(name, value);
}

/** Keeps the elements. */
export class SpokenInterface {
  private readonly bridge: WasmUiBridge;
  private readonly canvas: () => HTMLCanvasElement;
  private readonly send: (input: WasmUiInput) => void;
  private readonly followed: (shows: (id: string) => boolean) => void;
  private readonly root: HTMLDivElement;
  /** What is said at once. It is there all along: a screen reader does not say what a region holds as it comes up. */
  private readonly live: HTMLDivElement;
  /** Shows where the focus is while the handle has it, which the interface draws only for a control it has the keyboard for. */
  private readonly ring: HTMLDivElement;
  /** The notices it holds the words of. */
  private told: string[] = [];
  private readonly elements = new Map<string, HTMLElement>();
  private timer: number | null = null;

  /**
   * Makes the elements' root, empty until the interface has something to say.
   * @param bridge The interface.
   * @param canvas What it is drawn on now.
   * @param send Hands it an input.
   * @param followed Told as the elements have followed, with whether one of an id is there.
   */
  constructor(bridge: WasmUiBridge, canvas: () => HTMLCanvasElement, send: (input: WasmUiInput) => void,
    followed: (shows: (id: string) => boolean) => void) {
    this.bridge = bridge;
    this.canvas = canvas;
    this.send = send;
    this.followed = followed;
    this.root = document.createElement('div');
    this.root.className = 'selkies-ui-words';
    Object.assign(this.root.style, {
      position: 'fixed', inset: '0', overflow: 'clip', opacity: '0', pointerEvents: 'none', zIndex: '2049',
    });
    canvas().setAttribute('aria-hidden', 'true');
    this.live = document.createElement('div');
    this.live.setAttribute('role', 'status');
    Object.assign(this.live.style, { position: 'fixed', width: '1px', height: '1px', overflow: 'clip', opacity: '0', pointerEvents: 'none' });
    this.ring = document.createElement('div');
    this.ring.hidden = true;
    Object.assign(this.ring.style, {
      position: 'fixed', borderRadius: '6px', outline: '2px solid var(--ring)', outlineOffset: '1px', boxShadow: '0 0 0 1px var(--background)',
      pointerEvents: 'none', zIndex: '2051',
    });
    canvas().before(this.root, this.live, this.ring);
    this.root.addEventListener('focusin', () => { this.ringed(); });
    this.root.addEventListener('focusout', () => { this.ring.hidden = true; });
    this.root.addEventListener('focusin', (event) => { this.focused(event.target); });
    this.root.addEventListener('input', (event) => { this.slid(event.target); });
  }

  /** Takes the elements away. */
  dispose(): void {
    if (this.timer !== null) window.clearTimeout(this.timer);
    this.root.remove();
    this.live.remove();
    this.ring.remove();
  }

  /** Puts the ring round the handle while it is reached by key. */
  private ringed(): void {
    const handle = this.elements.get(HANDLE);
    this.ring.hidden = !handle || handle !== document.activeElement || !handle.matches(':focus-visible') || this.bridge.inputCaptured();
    if (!handle || this.ring.hidden) return;
    const { left, top, width, height } = handle.style;
    Object.assign(this.ring.style, { left, top, width, height });
  }

  /** Has the elements follow the interface, once it has settled. */
  sync(): void {
    this.timer ??= window.setTimeout(() => {
      this.timer = null;
      this.follow();
    }, REST);
  }

  /**
   * Whether a click is one of a screen reader on an element here, which this then does.
   * @param event The event.
   * @returns Whether it is, and is nobody else's.
   */
  takes(event: MouseEvent): boolean {
    const { target } = event;
    if (!(target instanceof HTMLElement) || !this.root.contains(target)) return false;
    event.stopImmediatePropagation();
    const { id } = target.dataset;
    if (event.type === 'click' && id && target.getAttribute('aria-disabled') !== 'true') this.send({ kind: 'use', id });
    return true;
  }

  private focused(target: EventTarget | null): void {
    const id = target instanceof HTMLElement ? target.dataset.id : undefined;
    // The interface's own focus moved here with it already.
    if (id && id !== this.focus) this.send({ kind: 'focus_on', id });
  }

  private slid(target: EventTarget | null): void {
    if (!(target instanceof HTMLInputElement) || !target.dataset.id) return;
    this.send({ kind: 'slide_to', id: target.dataset.id, at: Number(target.value) / STEPS });
  }

  /** The control the interface says has the focus. */
  private focus: string | null = null;

  private follow(): void {
    const words = this.bridge.words();
    if (!words) return;
    const left = new Set(this.elements.keys());
    // A notice is said as it comes, not at every percent of what it tells of.
    const alerts = words.said.filter((node) => node.role === 'alert');
    const news = alerts.filter((node) => !left.has(node.id));
    if (news.length > 0) {
      this.told = news.map((node) => node.id);
      this.live.textContent = news.map((node) => node.name).join('. ');
    } else if (this.told.length > 0 && !alerts.some((node) => this.told.includes(node.id))) {
      // A screen reader that goes through the page finds no notice that is gone.
      this.told = [];
      this.live.textContent = '';
    }
    const open: { depth: number; element: HTMLElement; next: ChildNode | null }[] = [
      { depth: -1, element: this.root, next: this.root.firstChild },
    ];
    for (const node of words.said) {
      while (open.length > 1 && open[open.length - 1].depth >= node.depth) open.pop();
      const parent = open[open.length - 1];
      const element = this.element(node);
      left.delete(node.id);
      // An element in its place is left there: one that is moved loses the focus.
      if (parent.next === element) parent.next = element.nextSibling;
      else parent.element.insertBefore(element, parent.next);
      this.describe(element, node, parent.element);
      // Only what holds others may: nothing can be in a button.
      if (element instanceof HTMLDivElement) open.push({ depth: node.depth, element, next: element.firstElementChild });
    }
    const held = this.root.contains(document.activeElement);
    for (const id of left) {
      this.elements.get(id)?.remove();
      this.elements.delete(id);
    }
    // One that goes with the focus, as a notice does by its button, leaves it on the page, where nothing is composed.
    if (held && document.activeElement === document.body && !this.bridge.inputCaptured()) focusStream();
    this.focus = words.focus;
    this.takeFocus();
    this.ringed();
    this.followed((id) => this.elements.has(id));
  }

  /** Puts the page's focus where the interface's is, or gives it back. */
  private takeFocus(): void {
    const active = document.activeElement;
    const here = this.root.contains(active);
    if (!this.bridge.inputCaptured()) {
      // The handle is reached by key from the page, and keeps what it has.
      if (here && active !== this.elements.get(HANDLE)) focusStream();
      return;
    }
    const element = this.focus === null ? undefined : this.elements.get(this.focus);
    // A field that is written in has the focus itself.
    if (this.bridge.wantsTextInput() || !element || element === active) return;
    if (here || active === this.canvas() || active === document.body) element.focus({ preventScroll: true });
  }

  /** The element of a node, a new one where it is another kind of thing than before. */
  private element(node: WasmSaid): HTMLElement {
    const [tag, role] = ELEMENTS[node.role] ?? ELEMENTS.text;
    const known = this.elements.get(node.id);
    if (known?.dataset.role === node.role) return known;
    known?.remove();
    const element = document.createElement(tag);
    element.dataset.id = node.id;
    element.dataset.role = node.role;
    element.style.position = 'fixed';
    put(element, 'role', role);
    if (element instanceof HTMLButtonElement) element.type = 'button';
    if (element instanceof HTMLInputElement) Object.assign(element, { type: 'range', min: '0', max: String(STEPS) });
    if (node.role === 'heading') element.setAttribute('aria-level', '3');
    if (node.role === 'dialog') element.setAttribute('aria-modal', 'true');
    if (node.role === 'select') element.setAttribute('aria-haspopup', 'true');
    element.tabIndex = -1;
    this.elements.set(node.id, element);
    return element;
  }

  private describe(element: HTMLElement, node: WasmSaid, parent: HTMLElement): void {
    const { role, name, value, hint } = node;
    const box = this.canvas().getBoundingClientRect();
    const [x, y, width, height] = node.rect;
    Object.assign(element.style, {
      left: `${box.left + x}px`, top: `${box.top + y}px`, width: `${width}px`, height: `${height}px`,
    });
    const words = [name, value].filter(Boolean).join(': ');
    if (role === 'slider' && element instanceof HTMLInputElement) {
      put(element, 'aria-label', name);
      put(element, 'aria-valuetext', value);
      element.value = String(Math.round((node.at ?? 0) * STEPS));
    } else if (role === 'text' || role === 'heading' || role === 'alert') {
      // Its words are a text of its own before what is in it.
      const first = element.firstChild;
      if (first instanceof Text) { if (first.data !== words) first.data = words; } else element.prepend(words);
    } else {
      put(element, 'aria-label', words);
    }
    // A card's own name is said once, by the part it is the first of.
    if (role === 'group' && parent.getAttribute('aria-label') === words) element.removeAttribute('aria-label');
    put(element, 'aria-description', hint);
    put(element, 'aria-disabled', node.disabled ? 'true' : '');
    if (node.id === HANDLE) element.tabIndex = this.bridge.inputCaptured() ? -1 : 0;
    if (node.on !== null) element.setAttribute(STATES[role] ?? 'aria-checked', String(node.on));
  }
}
