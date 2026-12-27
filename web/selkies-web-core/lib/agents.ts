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
 * @module
 */
import { fields, oneOf } from './narrow.ts';

/** What the agents do: `waiting` is for a person who uses the desktop. */
export type AgentsState = 'none' | 'working' | 'waiting' | 'paused' | 'stopped';

const STATES: readonly AgentsState[] = ['none', 'working', 'waiting', 'paused', 'stopped'];
const CONTROLS: readonly string[] = ['pause', 'resume', 'stop'];

/** Who is at work, and how. */
export interface Agents {
  state: AgentsState;
  /** The agents' names, as the person who let them in wrote them. */
  names: string[];
}

/**
 * Reads the server's `agents` announcement, or the window message made of it.
 * @param message The message.
 * @returns Who is at work; nobody where it names no state.
 */
export function agentsOf(message: unknown): Agents {
  const { state, names } = fields(message);
  return {
    state: oneOf(state, STATES) ?? 'none',
    names: Array.isArray(names) ? names.filter((name): name is string => typeof name === 'string') : [],
  };
}

/** A core's side of the agents. */
export interface AgentsLink {
  /** Takes one announcement's payload. */
  receive(message: unknown): void;
  /** Takes a dashboard's `agentControl`; false for any other message. */
  control(message: { type?: string; action?: unknown }): boolean;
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
  const receive = (message: unknown): void => {
    const agents = agentsOf(message);
    if (agents.state === 'none' && !shown) return;
    shown = agents.state !== 'none';
    window.postMessage({ type: 'agents', ...agents }, window.location.origin);
  };
  return {
    receive,
    control: ({ type, action }) => {
      if (type !== 'agentControl') return false;
      if (typeof action === 'string' && CONTROLS.includes(action)) send(`agent,${action}`);
      return true;
    },
    disconnected: () => { receive(null); },
  };
}
