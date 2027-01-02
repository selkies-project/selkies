/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * An agent's question to the user, over the stream whatever the layout. What
 * the agent wrote stands apart as a quotation, as plain words, under a title
 * that says whose they are. It is no dialog: it takes neither the focus nor a
 * key, so whoever types into the session types on, and a press on it leaves
 * the focus where it is. Its buttons are reached by Tab where the user is out
 * of the stream, and then take their keys themselves.
 * @module
 */
import { Button } from "@/components/ui/button";
import { t } from "@/i18n";
import { answerAgent, questionWords, useAgentQuestion } from "@/state/agent-question";

/** Renders the question there is; the region around it is there all along, or a screen reader would not say it. */
export function AgentQuestion() {
  const question = useAgentQuestion();
  const words = question && questionWords(question);
  return (
    <section aria-live="polite" aria-label={t("pelorus.agents")} className="allow-native-input fixed top-14 left-1/2 z-[2100] w-[min(26rem,calc(100vw-1rem))] -translate-x-1/2">
      {question && words && (
        <div key={question.id} data-agent-question className="flex flex-col gap-2 rounded-lg border bg-popover p-4 text-sm text-popover-foreground shadow-lg"
          onMouseDown={(event) => { event.preventDefault(); }}>
          <p className="font-semibold break-words">{t(words.title, { name: question.name })}</p>
          <blockquote dir="auto" className="max-h-[40vh] overflow-y-auto rounded border-s-4 bg-muted px-3 py-2 break-words">{question.text}</blockquote>
          <p className="text-xs text-muted-foreground">{t("pelorus.agentWrote")}</p>
          <div className="flex justify-end gap-2">
            <Button variant="outline" onClick={() => { answerAgent(false); }}>{t(words.no)}</Button>
            <Button variant="outline" onClick={() => { answerAgent(true); }}>{t(words.yes)}</Button>
          </div>
        </div>
      )}
    </section>
  );
}
