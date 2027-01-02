/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The agents at work on the session's desktop, as the server tells its
 * controllers' pages (`agents`), handed to the dashboards as the `agents`
 * window message. What a dashboard asks of them (`agentControl`: `pause`,
 * `resume`, or `stop`) goes to the server as `agent,<control>`. A page that
 * lost the server says nobody is at work, and is told anew as it joins.
 *
 * An agent's question to the user comes along (`question`), one at a time, and
 * the answer (`agentControl` with `yes` or `no` and the question's `id`) goes
 * as `agent,<answer>,<id>`. It comes up unasked where the user may be about to
 * press something else, so an answer counts only once the question has been
 * there for `READ_MS`. Its text is the agent's: a dashboard shows it as plain
 * words, quoted, and gives none of its buttons the focus.
 * @module
 */
import { fields, oneOf } from './narrow.ts';

/** What the agents do: `waiting` is for a person who uses the desktop. */
export type AgentsState = 'none' | 'working' | 'waiting' | 'paused' | 'stopped';

const STATES: readonly AgentsState[] = ['none', 'working', 'waiting', 'paused', 'stopped'];
const CONTROLS: readonly string[] = ['pause', 'resume', 'stop'];
const ANSWERS: readonly string[] = ['yes', 'no'];

/** How long a question is there before a press can be meant for it. */
const READ_MS = 1000;

/** What an agent asks: a yes or a no, or that the user does something and says that it is done. */
export type QuestionKind = 'confirm' | 'help';

const KINDS: readonly QuestionKind[] = ['confirm', 'help'];

/** A question of an agent's that waits for the user. */
export interface AgentQuestion {
  /** What an answer names it by. */
  id: string;
  /** The agent's name, as the person who let it in wrote it. */
  name: string;
  kind: QuestionKind;
  /** The agent's own words, which may be anything. */
  text: string;
}

/** Who is at work, and how. */
export interface Agents {
  state: AgentsState;
  /** The agents' names, as the person who let them in wrote them. */
  names: string[];
  /** What one of them asks the user, null where none does. */
  question: AgentQuestion | null;
}

/** Reads the question of an announcement, null where it has none that is whole. */
function questionOf(value: unknown): AgentQuestion | null {
  const { id, name, kind, text } = fields(value);
  const known = oneOf(kind, KINDS);
  if (typeof id !== 'string' || typeof name !== 'string' || typeof text !== 'string' || !known) return null;
  return { id, name, kind: known, text };
}

/**
 * Reads the server's `agents` announcement, or the window message made of it.
 * @param message The message.
 * @returns Who is at work; nobody where it names no state.
 */
export function agentsOf(message: unknown): Agents {
  const { state, names, question } = fields(message);
  return {
    state: oneOf(state, STATES) ?? 'none',
    names: Array.isArray(names) ? names.filter((name): name is string => typeof name === 'string') : [],
    question: questionOf(question),
  };
}

/** A core's side of the agents. */
export interface AgentsLink {
  /** Takes one announcement's payload. */
  receive(message: unknown): void;
  /** Takes a dashboard's `agentControl`; false for any other message. */
  control(message: { type?: string; action?: unknown; id?: unknown }): boolean;
  /** The session is out of reach. */
  disconnected(): void;
}

/**
 * The agents of one page's session.
 * @param send Sends one input message to the server.
 * @returns The core's side.
 */
export function createAgents(send: (message: string) => void): AgentsLink {
  let shown = false;
  /** The question there is, and since when. */
  let asked = { id: '', since: 0 };
  const receive = (message: unknown): void => {
    const agents = agentsOf(message);
    if (agents.state === 'none' && !shown) return;
    shown = agents.state !== 'none';
    const id = agents.question?.id ?? '';
    if (id !== asked.id) asked = { id, since: performance.now() };
    window.postMessage({ type: 'agents', ...agents }, window.location.origin);
  };
  return {
    receive,
    control: ({ type, action, id }) => {
      if (type !== 'agentControl') return false;
      if (typeof action !== 'string') return true;
      if (CONTROLS.includes(action)) send(`agent,${action}`);
      const read = asked.id !== '' && id === asked.id && performance.now() - asked.since >= READ_MS;
      if (ANSWERS.includes(action) && read) send(`agent,${action},${asked.id}`);
      return true;
    },
    disconnected: () => { receive(null); },
  };
}
