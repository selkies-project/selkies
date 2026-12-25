/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The system's on-screen keyboard, raised for the session: a hidden text
 * field (`#keyboard-input-assist`) takes the focus, and the input handler
 * relays what is typed into it. Both cores keep one such field and answer a
 * `showVirtualKeyboard` message with `showVirtualKeyboard` below; the
 * dashboard calls it from its button's own click, since iOS WebKit
 * raises the keyboard only for a focus made while the page handles the
 * user's tap, and a message is handled in a task of its own after it.
 *
 * Focus alone raises the keyboard on a phone, but not everywhere: Chromium on
 * Windows leaves the touch keyboard down for a field focused by script from a
 * tap elsewhere, and always while a keyboard is attached (a Surface with its
 * cover on). Where the engine has the VirtualKeyboard API the field is set to
 * the manual policy and the keyboard asked for outright, which the user's tap
 * allows; with the manual policy the engine no longer hides it on blur, so
 * the field does. Android is left to the focus, which raises its keyboard
 * there, while on some devices (a Galaxy Z Fold with Samsung Keyboard) a
 * manual-policy field stays without one whatever `show()` asks.
 * @module
 */
import { elementByTag } from './narrow.ts';

/** The hidden field's id, which the input handler and the dashboards know it by. */
export const ASSIST_ID = 'keyboard-input-assist';

/**
 * The page's hidden field, added to the body the first time it is asked for.
 * @returns The field.
 */
export function keyboardAssist(): HTMLInputElement {
  let field = elementByTag(ASSIST_ID, 'input');
  if (field) return field;
  field = document.createElement('input');
  field.type = 'search';
  field.id = ASSIST_ID;
  // Focused by script alone: Tab would stop at a field nobody sees.
  field.tabIndex = -1;
  Object.assign(field.style, {
    position: 'absolute', left: '-9999px', top: '-9999px', width: '1px', height: '1px',
    opacity: '0', border: '0', padding: '0', caretColor: 'transparent',
  });
  field.setAttribute('aria-hidden', 'true');
  field.setAttribute('autocomplete', 'off');
  field.setAttribute('autocorrect', 'off');
  field.setAttribute('autocapitalize', 'off');
  field.setAttribute('spellcheck', 'false');
  document.body.appendChild(field);
  return field;
}

/**
 * Raises the on-screen keyboard; the next touch of `overlay` (the stream)
 * lowers it again.
 * @param overlay The stream's input overlay.
 * @returns Whether the keyboard was asked for.
 */
export function showVirtualKeyboard(overlay: Element | null): boolean {
  const field = elementByTag(ASSIST_ID, 'input');
  if (!field) return false;
  const vk: { show?: () => void; hide?: () => void } | undefined =
    typeof navigator !== 'undefined' ? (navigator as Navigator & { virtualKeyboard?: { show?: () => void; hide?: () => void } }).virtualKeyboard : undefined;
  const manual: boolean = !!vk && typeof vk.show === 'function' && !/Android/i.test(navigator.userAgent);
  field.removeAttribute('aria-hidden');
  field.value = '';
  if (manual && vk) field.setAttribute('virtualkeyboardpolicy', 'manual');
  field.focus({ preventScroll: true });
  if (manual && vk) {
    try {
      vk.show?.();
    } catch (e) {
      console.warn('The on-screen keyboard was not shown:', e);
    }
  }
  field.addEventListener('blur', () => {
    field.setAttribute('aria-hidden', 'true');
    if (manual && vk && typeof vk.hide === 'function') {
      try { (vk.hide as () => void)(); } catch (e) { /* already down */ }
    }
  }, { once: true });
  if (overlay) {
    overlay.addEventListener('touchstart', () => {
      if (document.activeElement === field) field.blur();
    }, { once: true, passive: true });
  }
  return true;
}
