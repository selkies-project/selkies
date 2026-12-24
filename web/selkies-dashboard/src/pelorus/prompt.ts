/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The prompt box of a conversation, for the page and the panel alike.
 * @module
 */
import * as React from "react";
import type { Conversation } from "@/pelorus/conversation";

/**
 * What is typed and not yet sent. The conversation keeps it, so it is there
 * again when a tab is returned to or the panel opened again.
 * @param conversation The conversation the box writes to.
 * @returns The text, and its setter.
 */
export function useDraft(conversation: Conversation): [string, (text: string) => void] {
  const [text, setText] = React.useState(conversation.readDraft);
  const write = (next: string) => {
    conversation.keepDraft(next);
    setText(next);
  };
  return [text, write];
}

/**
 * Whether a key pressed in the box sends it: Enter without Shift, but not the
 * Enter that commits an input method's text. Safari ends the composition
 * before that key, so `isComposing` is already false there and the key code
 * of a key the input method took, 229, tells it apart.
 * @param event The key pressed.
 */
export const isSendKey = (event: KeyboardEvent): boolean =>
  event.key === "Enter" && !event.shiftKey && !event.isComposing && event.keyCode !== 229;
