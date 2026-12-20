/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The session's media player, as the page knows it.
 *
 * The server tells a controller's page of the current player on the
 * `media_player` message, the same over both transports. It is read here once
 * and handed on twice: to the client's media keys (lib/media-keys.ts), and to
 * the dashboards as a `mediaPlayer` window message, whose `player` is a
 * `PlayerState`, or null without one, and whose `players` are those there are to
 * pick from, which there may be without a current one: the server goes to none
 * on its own that does not play. What a dashboard does to the player
 * comes back as a `mediaControl` window message (`{action, value}`), which
 * goes to the server as `media,<action>[,<value>]`.
 *
 * A track's artwork is an address on this server, named by its content, so the
 * browser asks for it as it does for the page's own images. The server reads it
 * only for a page that shows it: where a message says there is one not read yet,
 * the page answers `media,artwork` with `media_artwork` on, while a dashboard has
 * its panel open (`mediaPanelOpen`) or the page holds the client's media keys.
 * With the setting off it asks for none and shows none. Until a new track's is
 * there the last one stays, so a change of track does not flash the logo in
 * between.
 * @module
 */
import { MEDIA_ARTWORK_SPEC } from './conditional-settings.ts';
import { isRecord } from './narrow.ts';
import { createSettingToggle, type SettingToggle, type StoredPicks } from './setting-toggle.ts';

/** What repeats. */
export type Repeat = 'none' | 'track' | 'playlist';

/** A player there is to pick. */
export interface PlayerChoice {
  id: string;
  name: string;
}

/** The session's current player. */
export interface PlayerState {
  state: 'playing' | 'paused' | 'stopped';
  id: string;
  /** Whether it is the current one because a page picked it. */
  picked: boolean;
  title: string;
  artist: string;
  album: string;
  /** The address of the track's picture, or empty. */
  artwork: string;
  canNext: boolean;
  canPrevious: boolean;
  canSeek: boolean;
  /** Null where the player has none. */
  shuffle: boolean | null;
  repeat: Repeat | null;
  volume: number | null;
  /** Seconds; 0 where the player does not say. */
  length: number;
  /** Seconds into the track at `at`, running on at `rate` while it plays. */
  position: number;
  rate: number;
  /** `performance.now()` of `position`. */
  at: number;
}

/** What a page may ask of the player. */
const ACTIONS: readonly string[] = ['play', 'pause', 'stop', 'next', 'previous', 'seek', 'shuffle', 'repeat', 'volume', 'pick'];

/**
 * Where a player is in its track now.
 * @param player The player.
 * @returns Seconds, the track's length at most.
 */
export function trackPosition(player: PlayerState): number {
  const passed = player.state === 'playing' ? (performance.now() - player.at) / 1000 * player.rate : 0;
  return Math.min(player.position + passed, player.length || Infinity);
}

/**
 * Reads a `media_player` message.
 * @param message The message's payload.
 * @param previous The player before it, whose artwork stays while the new one's is read; null where it is not to be.
 * @returns The player, or null where the message names no state this page knows.
 */
function readPlayer(message: unknown, previous: PlayerState | null): PlayerState | null {
  if (!isRecord(message)) return null;
  const { state, shuffle, repeat, volume } = message;
  if (state !== 'playing' && state !== 'paused' && state !== 'stopped') return null;
  const text = (value: unknown): string => (typeof value === 'string' ? value : '');
  const amount = (value: unknown, otherwise: number): number => (typeof value === 'number' && value > 0 ? value : otherwise);
  const id = text(message.player);
  let artwork = '';
  if (typeof message.artwork === 'string' && /^[0-9a-f]{32}$/.test(message.artwork)) {
    artwork = new URL(`api/media/artwork/${message.artwork}`, document.baseURI).href;
  } else if (message.artwork === null && previous?.id === id) {
    artwork = previous.artwork;
  }
  return {
    state,
    id,
    picked: message.picked === true,
    title: text(message.title),
    artist: text(message.artist),
    album: text(message.album),
    artwork,
    canNext: message.can_next === true,
    canPrevious: message.can_previous === true,
    canSeek: message.can_seek === true && amount(message.length, 0) > 0,
    shuffle: typeof shuffle === 'boolean' ? shuffle : null,
    repeat: repeat === 'none' || repeat === 'track' || repeat === 'playlist' ? repeat : null,
    volume: typeof volume === 'number' ? volume : null,
    length: amount(message.length, 0),
    position: amount(message.position, 0),
    rate: amount(message.rate, 1),
    at: performance.now(),
  };
}

/**
 * Reads the players a `media_player` message offers.
 * @param message The message's payload.
 * @returns The players.
 */
function readChoices(message: unknown): PlayerChoice[] {
  const listed: unknown[] = isRecord(message) && Array.isArray(message.players) ? message.players : [];
  return listed.flatMap((item) => (isRecord(item) && typeof item.id === 'string'
    ? [{ id: item.id, name: typeof item.name === 'string' && item.name ? item.name : item.id }] : []));
}

/** A core's side of the session's player, with the `media_artwork` setting. */
export interface MediaPlayer extends Omit<SettingToggle, 'on'> {
  /** Takes one `media_player` message's payload. */
  receive(message: unknown): void;
  /** Takes a dashboard's `mediaControl` or `mediaPanelOpen`; false for any other message. */
  control(message: { type?: string; action?: unknown; value?: unknown; open?: unknown }): boolean;
  /** Asks for the track's picture where it is to be shown now, the media keys having come on. */
  ask(): void;
  /** Forgets the player, the session being out of reach; it names its player again once it is back. */
  disconnected(): void;
}

/**
 * The session's player of one page.
 * @param io The core's side.
 * @param io.send Sends one input message to the server.
 * @param io.readStored Reads a stored setting.
 * @param io.store Persists a pick.
 * @param io.changed Takes each change of the player, null for none.
 * @param io.keysOn Whether the page holds the media keys, whose system controls show the picture.
 * @returns The player.
 */
export function createMediaPlayer(io: StoredPicks & {
  send: (message: string) => void;
  changed: (player: PlayerState | null) => void;
  keysOn: () => boolean;
}): MediaPlayer {
  /** The player as the server told it, its picture with it whatever the setting. */
  let told: PlayerState | null = null;
  let players: PlayerChoice[] = [];
  /** Whether the track has a picture the server has yet to read. */
  let unread = false;
  /** Whether a dashboard has its panel on screen. */
  let panelOpen = false;
  /** Whether anything here shows the picture. */
  const shows = (): boolean => setting.on() && (panelOpen || io.keysOn());
  const setting = createSettingToggle(MEDIA_ARTWORK_SPEC, 'setMediaArtwork', io, () => {
    if (!told) return;
    show();
    ask();
  });
  /** Hands the player on. */
  function show(): void {
    const player = told && { ...told, artwork: setting.on() ? told.artwork : '' };
    io.changed(player);
    window.postMessage({ type: 'mediaPlayer', player, players }, window.location.origin);
  }
  /** Has the server read the picture, where this page is to show it. */
  function ask(): void {
    if (unread && shows()) io.send('media,artwork');
  }
  const take = (next: PlayerState | null, offered: PlayerChoice[]): void => {
    if (!next && !told && players.length === 0 && offered.length === 0) return;
    told = next;
    players = offered;
    show();
  };
  return {
    pick: setting.pick,
    push: setting.push,
    resolve: setting.resolve,
    receive: (message) => {
      take(readPlayer(message, shows() ? told : null), readChoices(message));
      unread = told !== null && isRecord(message) && message.artwork === null;
      ask();
    },
    ask,
    control: ({ type, action, value, open }) => {
      if (type === 'mediaPanelOpen') {
        panelOpen = open === true;
        ask();
        return true;
      }
      if (type !== 'mediaControl') return false;
      if (typeof action !== 'string' || !ACTIONS.includes(action)) {
        console.warn('Unknown media action:', action);
      } else if (value === undefined) {
        io.send(`media,${action}`);
      } else if (typeof value === 'boolean') {
        io.send(`media,${action},${value ? 1 : 0}`);
      } else if (typeof value === 'number' || (typeof value === 'string' && !value.includes(','))) {
        io.send(`media,${action},${value}`);
      }
      return true;
    },
    disconnected: () => { take(null, []); },
  };
}

/**
 * Whether a window message's `players` are those a core posted.
 * @param value The message's `players`.
 * @returns Whether they are.
 */
export function arePlayerChoices(value: unknown): value is PlayerChoice[] {
  return Array.isArray(value) && value.every((item) => isRecord(item) && typeof item.id === 'string' && typeof item.name === 'string');
}

/**
 * Whether a window message's `player` is one a core posted.
 * @param value The message's `player`.
 * @returns Whether it is a player.
 */
export function isPlayerState(value: unknown): value is PlayerState {
  return isRecord(value) && typeof value.state === 'string' && typeof value.id === 'string'
    && typeof value.title === 'string' && typeof value.length === 'number' && typeof value.at === 'number';
}
