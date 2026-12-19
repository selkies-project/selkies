/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The client machine's media keys, handed to the session's media player.
 *
 * An operating system gives its media keys to the application that plays
 * media, and a browser to the page in it that does, whichever window has the
 * focus. With `media_keys` on, this page takes that place for the session's
 * current player (lib/media-player.ts): the Media Session API shows it, and a
 * key pressed there goes to the server as `media,<action>`, a seek in the
 * system's media controls as `media,seek,<seconds>`.
 *
 * A browser counts a page as playing by its media elements. The stream's own
 * sound does not serve: played out of an AudioContext, Firefox sees no media
 * and Chromium none that pauses, and Chromium gives a MediaStream's element no
 * media keys at all. So an `<audio>` element of this module's own, the anchor,
 * loops a file and is played and paused as the player is. It cannot be silent,
 * since Firefox takes an element for media only once samples past a threshold
 * of about 12 in 32768 come out of it; it holds a 10 Hz tone a little above
 * that, below what is heard by pitch and by level. The file is longer than the
 * few seconds under which browsers take a sound for a notification's.
 *
 * WebKit sets the place in the track a page shows to the element's own whenever
 * that jumps, so at each turn of the loop the system's controls would go back to
 * 0:00. There the anchor plays a stream without an end (`endlessStream`), for which
 * WebKit gives the keys as for a file, silent or not. The AudioContext it comes from
 * never runs: one that does is the page's current media to WebKit, which has no
 * seeking in it, and takes the seek bar from the system's controls. That is for
 * Apple's WebKit: the one on Linux does not start a stream until sound comes out of
 * it, and is given the file.
 *
 * Without a player to control, or with the setting off, the page is to be no
 * media player at all. Stopping the anchor is not enough: Firefox keeps a page
 * whose element stopped as a paused player, which goes on taking the keys. So
 * the anchor and its media session are a hidden frame's, which is made for a
 * player and removed with it.
 *
 * A track without artwork shows the Selkies logo on black, served with the
 * client.
 *
 * A player that is paused when the page meets it needs the keys as well, to be
 * started by one, and a browser registers only what has played: the anchor
 * plays for `PRIME_MS` first. Where the browser refuses to play before the
 * user has acted on the page, the anchor waits for the next click or key.
 *
 * Firefox can go on showing the first track a page's media session names,
 * whatever it names after, until that session goes (seen in 162 on macOS; which
 * versions do is not known, and a page cannot tell). So there a change of track
 * takes the frame down and makes a new one, once the track has stood for
 * `TRACK_MS`, since its artwork follows it.
 * @module
 */
import { MEDIA_KEYS_SPEC } from './conditional-settings.ts';
import { trackPosition, type PlayerState } from './media-player.ts';
import { errorMessage, errorName } from './narrow.ts';
import { createSettingToggle, type SettingToggle, type StoredPicks } from './setting-toggle.ts';
import { isSkiaWebKit } from './util.ts';

/** A key as the `media,` message names it. */
type MediaKey = 'play' | 'pause' | 'stop' | 'next' | 'previous';

/** The Media Session action of each key. */
const ACTIONS: ReadonlyArray<readonly [MediaSessionAction, MediaKey]> = [
  ['play', 'play'], ['pause', 'pause'], ['stop', 'stop'], ['nexttrack', 'next'], ['previoustrack', 'previous'],
];

/** The artwork of a track without its own, beside the page. */
const LOGO = 'media-artwork.png';

/** How long the anchor plays before its first pause; Firefox registers it within about half of this. */
export const PRIME_MS = 1000;
/** How long a track stands before Firefox is given a new frame for it. */
export const TRACK_MS = 800;
/** How long Firefox is without one in between, so the system takes its entry away. */
export const REOPEN_MS = 300;
/** How long a key's effect is shown before the session's own state is, where the player did not follow. */
export const CONFIRM_MS = 1500;

/** The anchor's samples a second, the fewest every engine plays. */
const TONE_RATE = 8000;
/** The anchor's length; whole periods of the tone, so it loops without a click. */
const TONE_SECONDS = 10;
const TONE_HZ = 10;
/** The tone's peak of 32768, about -64 dBFS. */
const TONE_PEAK = 20;

/** What ends a browser's refusal to play. */
const GESTURES = ['pointerdown', 'pointerup', 'keydown', 'touchend'] as const;

/**
 * The anchor's sound, as a WAV file.
 * @returns The file.
 */
export function anchorTone(): Blob {
  const samples = TONE_RATE * TONE_SECONDS;
  const view = new DataView(new ArrayBuffer(44 + samples * 2));
  const tag = (at: number, text: string): void => {
    for (let i = 0; i < text.length; i++) view.setUint8(at + i, text.charCodeAt(i));
  };
  tag(0, 'RIFF');
  view.setUint32(4, 36 + samples * 2, true);
  tag(8, 'WAVEfmt ');
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 1, true);
  view.setUint32(24, TONE_RATE, true);
  view.setUint32(28, TONE_RATE * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  tag(36, 'data');
  view.setUint32(40, samples * 2, true);
  for (let i = 0; i < samples; i++) {
    view.setInt16(44 + i * 2, Math.round(TONE_PEAK * Math.sin(2 * Math.PI * TONE_HZ * i / TONE_RATE)), true);
  }
  return new Blob([view.buffer], { type: 'audio/wav' });
}

/**
 * Gives the anchor the tone as a file it loops.
 * @param anchor The anchor.
 * @returns Frees the file.
 */
function loopedTone(anchor: HTMLAudioElement): () => void {
  const url = URL.createObjectURL(anchorTone());
  anchor.src = url;
  anchor.loop = true;
  return () => { URL.revokeObjectURL(url); };
}

/**
 * Gives the anchor a silent stream, whose place never jumps.
 * @param anchor The anchor.
 * @param view The anchor's window.
 * @returns Frees the stream.
 */
function endlessStream(anchor: HTMLAudioElement, view: Window & typeof globalThis): () => void {
  const context = new view.AudioContext();
  const ignore = (): void => { /* closed meanwhile */ };
  // Left alone, it would start by itself once the user has acted on the page.
  context.suspend().catch(ignore);
  anchor.srcObject = context.createMediaStreamDestination().stream;
  return () => { context.close().catch(ignore); };
}

/**
 * What tells one track from another in the system's controls.
 * @param player The player.
 * @returns A key of the track.
 */
function trackOf({ title, artist, album, artwork }: PlayerState): string {
  return JSON.stringify([title, artist, album, artwork]);
}

/** A core's hold on the media keys, with the `media_keys` setting. */
export interface MediaKeys extends SettingToggle {
  /** Takes the session's player, or null for none, with which the keys go. */
  follow: (player: PlayerState | null) => void;
}

/**
 * The media keys of one page, held while the setting is on and the session
 * has a player.
 * @param io The core's side.
 * @param io.send Sends one input message to the server.
 * @param io.readStored Reads a stored setting.
 * @param io.store Persists a pick.
 * @param io.turned Called as the setting turns on or off.
 * @param io.released Called once the anchor is gone, for what else of the page's a browser takes for media.
 * @returns The hold.
 */
export function createMediaKeys(io: StoredPicks & {
  send: (message: string) => void;
  turned?: () => void;
  released?: () => void;
}): MediaKeys {
  const setting = createSettingToggle(MEDIA_KEYS_SPEC, 'setMediaKeys', io, () => {
    apply();
    io.turned?.();
  });
  let player: PlayerState | null = null;
  let hold: { frame: HTMLIFrameElement; anchor: HTMLAudioElement; free: () => void; session: MediaSession; track: string } | null = null;
  let primed = false;
  let primeTimer: ReturnType<typeof setTimeout> | undefined;
  let confirmTimer: ReturnType<typeof setTimeout> | undefined;
  let trackTimer: ReturnType<typeof setTimeout> | undefined;
  let reopenTimer: ReturnType<typeof setTimeout> | undefined;
  let awaitingGesture = false;

  const onGesture = (): void => {
    stopAwaitingGesture();
    apply();
  };

  function stopAwaitingGesture(): void {
    if (!awaitingGesture) return;
    awaitingGesture = false;
    for (const type of GESTURES) window.removeEventListener(type, onGesture, true);
  }

  function awaitGesture(): void {
    if (awaitingGesture) return;
    awaitingGesture = true;
    for (const type of GESTURES) window.addEventListener(type, onGesture, true);
  }

  /**
   * Makes the frame with the anchor in it, where there is none.
   * @param track What the frame is made for (`trackOf`).
   * @returns The frame and what is in it, or null where the browser gives no media session.
   */
  function take(track: string): NonNullable<typeof hold> | null {
    if (hold) return hold;
    const frame = document.createElement('iframe');
    frame.hidden = true;
    frame.allow = 'autoplay';
    document.body.append(frame);
    const inside = frame.contentDocument;
    const session = frame.contentWindow?.navigator.mediaSession;
    if (!inside || !session) {
      frame.remove();
      return null;
    }
    const anchor = inside.createElement('audio');
    const { userAgent, platform } = navigator;
    const safari = /AppleWebKit\//.test(userAgent) && !/Chrom(e|ium)\//.test(userAgent) && !isSkiaWebKit(userAgent, platform);
    const free = safari && inside.defaultView ? endlessStream(anchor, inside.defaultView) : loopedTone(anchor);
    inside.body.append(anchor);
    hold = { frame, anchor, free, session, track };
    return hold;
  }

  /** Plays the anchor, or has it wait for the gesture the browser wants. */
  async function playAnchor(): Promise<void> {
    const held = hold;
    if (!held || !held.anchor.paused) return;
    try {
      await held.anchor.play();
    } catch (err) {
      if (held !== hold) return;
      const name = errorName(err);
      if (name === 'NotAllowedError') awaitGesture();
      // A pause that overtook the play aborts it, as it should.
      else if (name !== 'AbortError') console.warn(`Media keys are not held: ${errorMessage(err)}`);
      return;
    }
    if (held !== hold || primed || primeTimer !== undefined) return;
    primeTimer = setTimeout(() => {
      primeTimer = undefined;
      primed = true;
      apply();
    }, PRIME_MS);
  }

  /** Gives the media keys back to whatever else plays on the client. */
  function release(): void {
    if (takeDown()) io.released?.();
  }

  /**
   * Removes the frame, and all that waits on it.
   * @returns Whether there was one.
   */
  function takeDown(): boolean {
    stopAwaitingGesture();
    clearTimeout(primeTimer);
    clearTimeout(confirmTimer);
    clearTimeout(trackTimer);
    clearTimeout(reopenTimer);
    reopenTimer = undefined;
    primeTimer = undefined;
    primed = false;
    if (!hold) return false;
    hold.anchor.pause();
    hold.frame.remove();
    hold.free();
    hold = null;
    return true;
  }

  function setHandler(action: MediaSessionAction, handler: MediaSessionActionHandler | null): void {
    try {
      hold?.session.setActionHandler(action, handler);
    } catch {
      // An engine throws for an action it does not know.
    }
  }

  /** Sends a key and shows its effect at once, until the player's own state says otherwise. */
  function press(key: MediaKey): void {
    io.send(`media,${key}`);
    if (!hold || key === 'next' || key === 'previous') return;
    const plays = key === 'play';
    hold.session.playbackState = plays ? 'playing' : 'paused';
    // Within the key's own event, which an engine may ask for before it plays.
    if (plays) void playAnchor();
    else hold.anchor.pause();
    clearTimeout(confirmTimer);
    confirmTimer = setTimeout(apply, CONFIRM_MS);
  }

  /** Sends a seek, and shows the place at once. */
  function seek(seconds: number | undefined): void {
    if (seconds === undefined || !player) return;
    io.send(`media,seek,${seconds}`);
    player = { ...player, position: seconds, at: performance.now() };
    showPosition(player);
  }

  /** Has Firefox given a new frame once a track stands that the present one was not made for. */
  function followTrack(track: string): void {
    clearTimeout(trackTimer);
    if (!hold || hold.track === track || !/Firefox\//.test(navigator.userAgent)) return;
    trackTimer = setTimeout(() => {
      takeDown();
      reopenTimer = setTimeout(() => {
        reopenTimer = undefined;
        apply();
      }, REOPEN_MS);
    }, TRACK_MS);
  }

  /** Shows what plays. */
  function showTrack(of: PlayerState): void {
    if (!hold) return;
    const artwork: MediaImage = of.artwork
      ? { src: of.artwork, sizes: '512x512' }
      : { src: new URL(LOGO, document.baseURI).href, sizes: '512x512', type: 'image/png' };
    hold.session.metadata = new MediaMetadata({
      title: of.title || document.title, artist: of.artist, album: of.album,
      artwork: [artwork],
    });
  }

  /**
   * Shows where the player is in its track, or a track without an end where
   * the player does not say: left unset, a browser shows the anchor's own,
   * which is all there is in Firefox and WebKit, as they refuse a length
   * without an end.
   */
  function showPosition(of: PlayerState): void {
    try {
      hold?.session.setPositionState({ duration: of.length || Infinity, playbackRate: of.rate, position: trackPosition(of) });
    } catch {
      hold?.session.setPositionState();
    }
  }

  /** Brings the browser's media session in line with the setting and the player. */
  function apply(): void {
    if (!('mediaSession' in navigator)) return;
    if (!setting.on() || !player) {
      release();
      return;
    }
    // The frame is between two tracks, and comes back with the player as it is then.
    if (reopenTimer !== undefined) return;
    const track = trackOf(player);
    const held = take(track);
    if (!held) return;
    followTrack(track);
    const playing = player.state === 'playing';
    showTrack(player);
    held.session.playbackState = playing ? 'playing' : 'paused';
    for (const [action, key] of ACTIONS) {
      const offered = (key !== 'next' || player.canNext) && (key !== 'previous' || player.canPrevious);
      setHandler(action, offered ? (): void => press(key) : null);
    }
    setHandler('seekto', player.canSeek ? (details): void => seek(details.seekTime) : null);
    showPosition(player);
    if (playing || !primed) void playAnchor();
    else held.anchor.pause();
  }

  return {
    on: setting.on,
    pick: setting.pick,
    push: setting.push,
    resolve: setting.resolve,
    follow: (next) => {
      clearTimeout(confirmTimer);
      player = next;
      apply();
    },
  };
}
