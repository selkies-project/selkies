/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session's media player as the core posts it (`mediaPlayer`), kept from
 * the page's load on so a panel that opens later finds it, and what a panel
 * does to it (`mediaControl`).
 * @module
 */
import * as React from "react";
import { onCoreMessage } from "@/utils";
import { arePlayerChoices, isPlayerState, type PlayerChoice, type PlayerState } from "../../../selkies-web-core/lib/media-player.ts";

let player: PlayerState | null = null;
let players: PlayerChoice[] = [];
const listeners = new Set<() => void>();

if (typeof window !== "undefined") {
  onCoreMessage((message) => {
    if (message.type !== "mediaPlayer") return;
    player = isPlayerState(message.player) ? message.player : null;
    players = arePlayerChoices(message.players) ? message.players : [];
    listeners.forEach((listener) => listener());
  });
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

/** The session's current player, or null without one. */
export function useMediaPlayer(): PlayerState | null {
  return React.useSyncExternalStore(subscribe, () => player);
}

/** The players there are to pick from, which may be without a current one. */
export function usePlayerChoices(): PlayerChoice[] {
  return React.useSyncExternalStore(subscribe, () => players);
}

/** Has the core do `action` on the player, with the value it takes, if any. */
export function controlMedia(action: string, value?: string | number | boolean): void {
  window.postMessage({ type: "mediaControl", action, value }, window.location.origin);
}
