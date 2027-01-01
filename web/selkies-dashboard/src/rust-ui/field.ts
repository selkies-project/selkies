/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The element a field of the Rust interface is written in.
 *
 * The interface draws its fields, and while one is written in, a real input
 * lies over it: so every input method, the on-screen keyboard, spelling, copy
 * and paste, the caret, and the selection are the browser's own. The whole
 * text and its selection go to the interface after every change, and Enter,
 * Escape, Tab, and the arrows up and down as keys.
 * @module
 */
import { focusStream } from './core-bridge';
import type { WasmField, WasmUiBridge, WasmUiInput } from './wasm-bridge';

/** The keys that are the interface's while a field is written in. */
const KEYS = {
  Enter: 'enter', Escape: 'escape', Tab: 'tab', ArrowUp: 'arrow_up', ArrowDown: 'arrow_down',
} as const;

/** The room over the text of a box, in pixels. */
const BOX_TOP = 7;

const isKey = (key: string): key is keyof typeof KEYS => key in KEYS;

/** Lies over the field that is written in. */
export class FieldInput {
  /** The input of a field of one line, and the box of one of several. */
  private readonly line = document.createElement('input');
  private readonly box = document.createElement('textarea');
  /** The one that is written in, or was last. */
  element: HTMLInputElement | HTMLTextAreaElement = this.line;
  private readonly bridge: WasmUiBridge;
  private readonly canvas: () => HTMLCanvasElement;
  private readonly send: (input: WasmUiInput) => void;
  private readonly encoder = new TextEncoder();
  private field: WasmField | null = null;
  private composing = false;

  /**
   * Makes the inputs, hidden until a field is written in.
   * @param bridge The interface.
   * @param canvas What it is drawn on now.
   * @param send Hands it an input.
   */
  constructor(bridge: WasmUiBridge, canvas: () => HTMLCanvasElement, send: (input: WasmUiInput) => void) {
    this.bridge = bridge;
    this.canvas = canvas;
    this.send = send;
    for (const element of [this.line, this.box]) {
      element.className = 'allow-native-input';
      element.autocomplete = 'off';
      element.autocapitalize = 'off';
      element.spellcheck = false;
      Object.assign(element.style, {
        position: 'fixed', display: 'none', margin: '0', padding: '0', border: '0', outline: 'none',
        background: 'transparent', zIndex: '2051', boxSizing: 'border-box',
      });
      canvas().after(element);
      element.addEventListener('input', () => { this.tell(); });
      element.addEventListener('select', () => { this.tell(); });
      element.addEventListener('compositionstart', () => { this.composing = true; });
      element.addEventListener('compositionend', () => { this.composing = false; this.tell(); });
    }
    // The text is where the interface draws it (`paint.rs`).
    Object.assign(this.box.style, { resize: 'none', overflow: 'auto', paddingTop: `${BOX_TOP}px` });
  }

  /** Takes the elements away. */
  dispose(): void {
    this.line.remove();
    this.box.remove();
  }

  /** Puts the input over the field that is written in, or away where none is. */
  sync(): void {
    const next = this.bridge.field();
    const wanted = next && next.lines > 1 ? this.box : this.line;
    if (next && wanted !== this.element) {
      this.element.style.display = 'none';
      this.element = wanted;
    }
    const { element } = this;
    if (!next) {
      if (this.field === null) return;
      this.field = null;
      const had = document.activeElement === element;
      element.style.display = 'none';
      if (!had) return;
      if (this.bridge.inputCaptured()) this.canvas().focus({ preventScroll: true });
      else focusStream();
      return;
    }
    const other = next.id !== this.field?.id;
    this.field = next;
    const box = this.canvas().getBoundingClientRect();
    const [x, y, w, h] = next.rect;
    Object.assign(element.style, {
      display: 'block', left: `${box.left + x}px`, top: `${box.top + y}px`, width: `${w}px`, height: `${h}px`,
      // iOS zooms the page into an input whose text is smaller than 16 px.
      font: `${next.touch ? Math.max(16, next.size) : next.size}px${next.lines > 1 ? '/1.4' : ''} system-ui, sans-serif`,
      color: next.ink, caretColor: next.ink,
    });
    // An address is read from the left wherever it stands.
    element.dir = 'auto';
    element.style.textAlign = next.right_to_left ? 'right' : '';
    element.setAttribute('aria-label', next.name);
    element.placeholder = '';
    element.readOnly = next.fixed;
    if (other && element instanceof HTMLInputElement) element.type = next.secret ? 'password' : 'text';
    if (!this.composing && element.value !== next.text) element.value = next.text;
    if (document.activeElement !== element) {
      element.focus({ preventScroll: true });
      if (other) element.setSelectionRange(element.value.length, element.value.length);
    }
  }

  /** Hands the interface the text as it stands. */
  private tell(): void {
    const { field, element } = this;
    if (!field || this.composing) return;
    const text = element.value;
    const bytes = (end: number | null): number => this.encoder.encode(text.slice(0, end ?? text.length)).length;
    const [from, to] = [bytes(element.selectionStart), bytes(element.selectionEnd)];
    const back = element.selectionDirection === 'backward';
    this.send({ kind: 'edit_field', id: field.id, text, caret: back ? from : to, anchor: back ? to : from });
  }

  /**
   * Hands the interface the keys that are its own; the others are the input's.
   * @param event The key.
   */
  key(event: KeyboardEvent): void {
    if (event.isComposing || this.composing || !isKey(event.key)) return;
    // Safari ends the composition ahead of the Enter that did it: the code of a key the input method took tells it apart.
    if (event.keyCode === 229) return;
    // Lines are walked and broken in the box itself.
    if (this.element === this.box && event.key !== 'Escape' && event.key !== 'Tab') return;
    event.preventDefault();
    const { ctrlKey: ctrl, shiftKey: shift, altKey: alt, metaKey: meta } = event;
    this.send({ kind: 'key_press', key: KEYS[event.key], mods: { ctrl, shift, alt, meta } });
  }
}
