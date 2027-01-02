/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What an agent at work on the desktop asks the user, as the core hands it on
 * (`lib/agents.ts`): kept for the page, whose layouts come and go while it
 * waits.
 * @module
 */
import * as React from "react";
import { onCoreMessage } from "@/utils";
import { agentsOf, type AgentQuestion } from "../../../selkies-web-core/lib/agents.ts";

let asked: AgentQuestion | null = null;
const listeners = new Set<() => void>();

onCoreMessage((message) => {
  if (message.type !== "agents") return;
  const { question } = agentsOf(message);
  if (question?.id === asked?.id) return;
  asked = question;
  listeners.forEach((changed) => { changed(); });
});

const subscribe = (changed: () => void): (() => void) => {
  listeners.add(changed);
  return () => { listeners.delete(changed); };
};

/** Follows the question there is, null while there is none. */
export const useAgentQuestion = (): AgentQuestion | null => React.useSyncExternalStore(subscribe, () => asked);

/**
 * Answers the question there is, which stays until the server says that it is
 * answered.
 * @param yes Whether the answer is a yes, or that it is done.
 */
export function answerAgent(yes: boolean): void {
  if (asked) window.postMessage({ type: "agentControl", action: yes ? "yes" : "no", id: asked.id }, window.location.origin);
}

/**
 * The words that go with a question, all of them Selkies' own.
 * @param question The question.
 * @returns The keys of its title, which takes the agent's `name`, and of its two buttons.
 */
export const questionWords = ({ kind }: AgentQuestion): { title: string; yes: string; no: string } => ({
  title: kind === "help" ? "pelorus.agentAsksHelp" : "pelorus.agentAsks",
  yes: kind === "help" ? "pelorus.agentDone" : "pelorus.agentYes",
  no: "pelorus.agentNo",
});
