/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session's media player as the core posts it (`mediaPlayer`), kept from
 * the page's load on so a panel that opens later finds it, what a panel does to
 * it (`mediaControl`), and whether one is on screen (`mediaPanelOpen`).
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

/**
 * Tells the core a panel is on screen, for which it has the track's artwork
 * read. It is told again with each change of the player, since a core that
 * started after the panel opened has not heard of it.
 * @param active Whether the panel is on screen.
 */
export function useMediaPanelOpen(active: boolean): void {
  const shown = useMediaPlayer();
  React.useEffect(() => { if (active) postPanelOpen(true); }, [active, shown]);
  React.useEffect(() => (active ? () => postPanelOpen(false) : undefined), [active]);
}

function postPanelOpen(open: boolean): void {
  window.postMessage({ type: "mediaPanelOpen", open }, window.location.origin);
}

/** Has the core do `action` on the player, with the value it takes, if any. */
export function controlMedia(action: string, value?: string | number | boolean): void {
  window.postMessage({ type: "mediaControl", action, value }, window.location.origin);
}
