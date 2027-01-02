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
 * draws them that is done here, and as the toaster does it: the time of one
 * runs only while the page is seen.
 * @module
 */
import * as React from 'react';
import { toast, useSonner, type ToastT } from 'sonner';
import { t } from '@/i18n';
import { answerAgent, questionWords } from '@/state/agent-question';
import type { AgentQuestion } from '../../../selkies-web-core/lib/agents.ts';
import type { WasmPageNotice } from './wasm-bridge';

/** Whether the page is seen. */
const subscribeSeen = (changed: () => void): (() => void) => {
  document.addEventListener('visibilitychange', changed);
  return () => { document.removeEventListener('visibilitychange', changed); };
};
const isSeen = (): boolean => !document.hidden;

/** How long a toast that names no time stays, in milliseconds, as the toaster has it. */
const USUAL_MS = 4000;

const LEVELS: Readonly<Record<string, WasmPageNotice['level']>> = { success: 'success', warning: 'warn', error: 'error' };

/** The page's notices, and what can be done with one by its id. */
export interface PageNotices {
  list: WasmPageNotice[];
  use: (id: string) => void;
  other: (id: string) => void;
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

/** A button of a toast, where it is one of words. */
type Labelled = { label: React.ReactNode; onClick?: unknown };
const buttonOf = (node: ToastT['action']): Labelled | null => (node && typeof node === 'object' && 'label' in node ? node : null);

/**
 * Presses a button of a toast as the toaster does.
 * @returns Whether the toast is to stay, as its button may say.
 */
function pressed(button: Labelled | null): boolean {
  if (typeof button?.onClick !== 'function') return false;
  const event = new MouseEvent('click', { cancelable: true });
  Reflect.apply(button.onClick, undefined, [event]);
  return event.defaultPrevented;
}

/** One toast in words, with what its buttons do, each of which says whether the toast stays. */
function read(one: ToastT): WasmPageNotice & { run: () => boolean; runOther: () => boolean } {
  const title = shown(one.title);
  const link = linkOf(title);
  const words = link ? textOf(title).replace(link.name, '').trim() : textOf(title);
  const [action, other] = [buttonOf(one.action), buttonOf(one.cancel)];
  return {
    id: String(one.id),
    level: LEVELS[one.type ?? ''] ?? 'info',
    message: [words, textOf(shown(one.description))].filter(Boolean).join(': '),
    quote: '',
    note: '',
    action: link?.name ?? (action ? textOf(action.label) : ''),
    other: other ? textOf(other.label) : '',
    closable: one.dismissible !== false && one.type !== 'loading',
    run: () => {
      if (!link) return pressed(action);
      window.open(link.href, '_blank', 'noopener');
      return false;
    },
    // One that stands is taken away by what raised it alone.
    runOther: () => pressed(other) || one.duration === Infinity,
  };
}

/**
 * Follows the page's toasts.
 * @param drawn Whether the interface draws them, and has to end them.
 * @returns The notices, the newest last.
 */
export function usePageNotices(drawn: boolean): PageNotices {
  const { toasts } = useSonner();
  const ends = React.useRef(new Map<ToastT['id'], { of: ToastT; timer: number; left: number; since: number }>());
  const seen = React.useSyncExternalStore(subscribeSeen, isSeen);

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
      held.set(one.id, { of: one, timer: 0, left: lasts, since: 0 });
    }
    const now = performance.now();
    for (const [id, end] of held) {
      if (seen === (end.timer !== 0)) continue;
      if (seen) {
        end.since = now;
        end.timer = window.setTimeout(() => { toast.dismiss(id); }, end.left);
      } else {
        window.clearTimeout(end.timer);
        end.timer = 0;
        end.left = Math.max(0, end.left - (now - end.since));
      }
    }
  }, [toasts, drawn, seen]);
  React.useEffect(() => {
    const held = ends.current;
    return () => { held.forEach(({ timer }) => { window.clearTimeout(timer); }); };
  }, []);

  const words = React.useMemo(() => toasts.map(read).reverse(), [toasts]);
  return {
    list: words.map(({ id, level, message, quote, note, action, other, closable }) => ({ id, level, message, quote, note, action, other, closable })),
    use: (id) => {
      if (!words.find((one) => one.id === id)?.run()) dismiss(toasts, id);
    },
    other: (id) => {
      if (!words.find((one) => one.id === id)?.runOther()) dismiss(toasts, id);
    },
    close: (id) => { dismiss(toasts, id); },
  };
}

/** What an agent's question is known by (`AGENT_QUESTION` in `crates/selkies-ui/src/state.rs`). */
const AGENT_QUESTION = 'agent-question';

/**
 * Puts an agent's question among the notices.
 * @param notices The page's notices.
 * @param question The question, or null where there is none.
 * @returns The notices with it.
 */
export function withQuestion(notices: PageNotices, question: AgentQuestion | null): PageNotices {
  if (!question) return notices;
  const words = questionWords(question);
  const notice: WasmPageNotice = {
    id: AGENT_QUESTION, level: 'info', message: t(words.title, { name: question.name }), quote: question.text,
    note: t('pelorus.agentWrote'), action: t(words.yes), other: t(words.no), closable: false,
  };
  return {
    list: [...notices.list, notice],
    use: (id) => { if (id === AGENT_QUESTION) answerAgent(true); else notices.use(id); },
    other: (id) => { if (id === AGENT_QUESTION) answerAgent(false); else notices.other(id); },
    close: notices.close,
  };
}

/** Ends a toast by its id in words, which may be a number to the toaster. */
function dismiss(toasts: ToastT[], id: string): void {
  const one = toasts.find((held) => String(held.id) === id);
  if (one) toast.dismiss(one.id);
}
