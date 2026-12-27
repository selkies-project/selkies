/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The page's notices for the Rust interface to draw.
 *
 * Whatever part of the page has something to say raises a toast, and this
 * hands the list on as words, with what its button does. The toaster that
 * would draw them also ends each when its time is over, so where the interface
 * draws them that is done here.
 * @module
 */
import * as React from 'react';
import { toast, useSonner, type ToastT } from 'sonner';
import type { WasmPageNotice } from './wasm-bridge';

/** How long a toast that names no time stays, in milliseconds, as the toaster has it. */
const USUAL_MS = 4000;

const LEVELS: Readonly<Record<string, WasmPageNotice['level']>> = { success: 'success', warning: 'warn', error: 'error' };

/** The page's notices, and what can be done with one by its id. */
export interface PageNotices {
  list: WasmPageNotice[];
  use: (id: string) => void;
  close: (id: string) => void;
}

/** What an element of a toast may carry that is of use here. */
interface Carried { children?: React.ReactNode; href?: unknown; render?: unknown }

/** The words of what a toast shows. */
function textOf(node: React.ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(textOf).filter(Boolean).join(' ');
  return React.isValidElement<Carried>(node) ? textOf(node.props.children) : '';
}

/** The link in what a toast shows, which is then its button. */
function linkOf(node: React.ReactNode): { name: string; href: string } | null {
  if (Array.isArray(node)) return node.reduce<ReturnType<typeof linkOf>>((found, one: React.ReactNode) => found ?? linkOf(one), null);
  if (!React.isValidElement<Carried>(node)) return null;
  const { render, children } = node.props;
  if (React.isValidElement<Carried>(render) && typeof render.props.href === 'string') return { name: textOf(children), href: render.props.href };
  return linkOf(children);
}

const shown = (node: ToastT['title']): React.ReactNode => (typeof node === 'function' ? node() : node);

/** One toast in words, with what its button does. */
function read(one: ToastT): WasmPageNotice & { run: () => void } {
  const title = shown(one.title);
  const link = linkOf(title);
  const words = link ? textOf(title).replace(link.name, '').trim() : textOf(title);
  const action = one.action && typeof one.action === 'object' && 'label' in one.action ? one.action : null;
  const press: unknown = action?.onClick;
  return {
    id: String(one.id),
    level: LEVELS[one.type ?? ''] ?? 'info',
    message: [words, textOf(shown(one.description))].filter(Boolean).join(': '),
    action: link?.name ?? (action ? textOf(action.label) : ''),
    closable: one.dismissible !== false && one.type !== 'loading',
    run: () => {
      if (link) window.open(link.href, '_blank', 'noopener');
      // It was not pressed with an event of React's to hand on, and none of the page's reads one.
      else if (typeof press === 'function') Reflect.apply(press, undefined, []);
    },
  };
}

/**
 * Follows the page's toasts.
 * @param drawn Whether the interface draws them, and has to end them.
 * @returns The notices, the newest last.
 */
export function usePageNotices(drawn: boolean): PageNotices {
  const { toasts } = useSonner();
  const ends = React.useRef(new Map<ToastT['id'], { of: ToastT; timer: number }>());

  React.useEffect(() => {
    if (!drawn) return;
    const held = ends.current;
    for (const [id, { of, timer }] of held) {
      if (toasts.includes(of)) continue;
      window.clearTimeout(timer);
      held.delete(id);
    }
    for (const one of toasts) {
      const lasts = one.type === 'loading' ? Infinity : one.duration ?? USUAL_MS;
      if (held.has(one.id) || lasts === Infinity) continue;
      held.set(one.id, { of: one, timer: window.setTimeout(() => { toast.dismiss(one.id); }, lasts) });
    }
  }, [toasts, drawn]);
  React.useEffect(() => {
    const held = ends.current;
    return () => { held.forEach(({ timer }) => { window.clearTimeout(timer); }); };
  }, []);

  const words = React.useMemo(() => toasts.map(read).reverse(), [toasts]);
  return {
    list: words.map(({ id, level, message, action, closable }) => ({ id, level, message, action, closable })),
    use: (id) => {
      words.find((one) => one.id === id)?.run();
      dismiss(toasts, id);
    },
    close: (id) => { dismiss(toasts, id); },
  };
}

/** Ends a toast by its id in words, which may be a number to the toaster. */
function dismiss(toasts: ToastT[], id: string): void {
  const one = toasts.find((held) => String(held.id) === id);
  if (one) toast.dismiss(one.id);
}
