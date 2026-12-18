/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The media player panel: the session's current media player
 * (`state/media-player.ts`), with its track and artwork, its position, its
 * controls, its own volume, the choice of player, and the switches that hand it
 * the client's media keys and have its artwork fetched. A control the player
 * does not take is disabled where every player has one, and left out where only
 * some do (shuffle, repeat, volume). Without a current player, the choice and
 * the switches are all there is: none runs, or none plays, and the server goes
 * to no such player on its own.
 * @module
 */
import * as React from "react";
import { Pause, Play, Repeat as RepeatIcon, Repeat1, Shuffle, SkipBack, SkipForward, Square, Volume2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Field, NativeSelect, RangeSlider, SwitchRow } from "@/panels/controls";
import { controlMedia, useMediaPanelOpen, useMediaPlayer, usePlayerChoices } from "@/state/media-player";
import { useSettings } from "@/state/settings-context";
import { t } from "@/i18n";
import { trackPosition, type PlayerState, type Repeat } from "../../../selkies-web-core/lib/media-player.ts";

/** The picture of a track without its own, which the media keys show as well. */
const LOGO_URL = "media-artwork.png";
/** How often a playing track's position is drawn anew. */
const TICK_MS = 500;
/** The least time between two volumes sent while the slider is dragged. */
const VOLUME_MS = 80;
/** How long a slider stays where it was let go before it shows the player's own value again. */
const SETTLE_MS = 1000;

/** What a press of the repeat button goes to. */
const NEXT_REPEAT: Record<Repeat, Repeat> = { none: "playlist", playlist: "track", track: "none" };
const REPEAT_TITLES: Record<Repeat, string> = {
  none: "sections.media.repeatNone", playlist: "sections.media.repeatPlaylist", track: "sections.media.repeatTrack",
};

/** Seconds as `m:ss`, or `h:mm:ss` from an hour on. */
function clock(seconds: number): string {
  const whole = Math.max(0, Math.floor(seconds));
  const two = (value: number) => String(value).padStart(2, "0");
  const [hours, minutes] = [Math.floor(whole / 3600), Math.floor(whole / 60) % 60];
  return hours > 0 ? `${hours}:${two(minutes)}:${two(whole % 60)}` : `${minutes}:${two(whole % 60)}`;
}

/**
 * The value a slider shows while it is moved and shortly after, until the
 * player's own has caught up with it.
 * @returns The held value or null, what holds one, and what lets it go after `SETTLE_MS`.
 */
function useHeld(): [number | null, (value: number) => void, () => void] {
  const [held, setHeld] = React.useState<number | null>(null);
  const timer = React.useRef<number | undefined>(undefined);
  React.useEffect(() => () => window.clearTimeout(timer.current), []);
  const hold = (value: number) => {
    window.clearTimeout(timer.current);
    setHeld(value);
  };
  const letGo = () => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setHeld(null), SETTLE_MS);
  };
  return [held, hold, letGo];
}

/** Where the track is: a slider that seeks once it is let go, between the time passed and the length. */
function Position({ player, active }: { player: PlayerState; active: boolean }) {
  const [now, setNow] = React.useState(() => trackPosition(player));
  const [held, hold, letGo] = useHeld();
  React.useEffect(() => {
    if (!active) return;
    const draw = () => setNow(trackPosition(player));
    draw();
    if (player.state !== "playing") return;
    const timer = window.setInterval(draw, TICK_MS);
    return () => window.clearInterval(timer);
  }, [player, active]);
  const shown = Math.min(held ?? now, player.length);
  const moved = React.useRef(false);
  const commit = () => {
    if (!moved.current || held === null) return;
    moved.current = false;
    controlMedia("seek", held);
    letGo();
  };
  return (
    <div className="flex items-center gap-2 text-xs text-muted-foreground tabular-nums">
      <span id="mediaPosition">{clock(shown)}</span>
      <RangeSlider id="mediaSeek" aria-label={t("sections.media.positionLabel")} aria-valuetext={clock(shown)}
        max={player.length} step={1} value={shown} disabled={!player.canSeek}
        onValueChange={(value) => { moved.current = true; hold(value); }} onPointerUp={commit} onKeyUp={commit} onBlur={commit} />
      <span id="mediaLength">{clock(player.length)}</span>
    </div>
  );
}

/** The player's own volume, followed while it is dragged. */
function Volume({ volume }: { volume: number }) {
  const [held, hold, letGo] = useHeld();
  const sent = React.useRef({ at: 0, timer: undefined as number | undefined });
  React.useEffect(() => {
    const state = sent.current;
    return () => window.clearTimeout(state.timer);
  }, []);
  const change = (percent: number) => {
    hold(percent);
    letGo();
    const state = sent.current;
    window.clearTimeout(state.timer);
    state.timer = window.setTimeout(() => {
      state.at = performance.now();
      controlMedia("volume", percent / 100);
    }, Math.max(0, VOLUME_MS - (performance.now() - state.at)));
  };
  const label = t("sections.media.volumeLabel");
  return (
    <div className="flex items-center gap-2" title={label}>
      <Volume2 className="size-4 shrink-0 text-muted-foreground" aria-hidden />
      <RangeSlider id="mediaVolume" aria-label={label} value={held ?? Math.round(volume * 100)} onValueChange={change} />
    </div>
  );
}

interface ControlProps {
  id: string;
  title: string;
  onClick: () => void;
  disabled?: boolean;
  /** For a control that is on or off: whether it is on. */
  pressed?: boolean;
  primary?: boolean;
  children: React.ReactNode;
}

/** One of the player's buttons. */
function Control({ id, title, onClick, disabled, pressed, primary, children }: ControlProps) {
  return (
    <Button id={id} variant={primary ? "default" : pressed ? "secondary" : "ghost"} size="icon" title={title} aria-label={title}
      aria-pressed={pressed} disabled={disabled} onClick={onClick} className="min-w-0 flex-1">
      {children}
    </Button>
  );
}

/** The track's picture across the panel, whole in a square, or the logo where it has none or it does not load. */
function Artwork({ src }: { src: string }) {
  const [failed, setFailed] = React.useState("");
  return (
    <img id="mediaArtwork" src={src && src !== failed ? src : LOGO_URL} alt="" draggable={false}
      onError={() => setFailed(src)} className="aspect-square w-full rounded-md bg-black object-contain" />
  );
}

/** The choice of player; the server goes back to the last pick whenever that player is there. */
function PlayerPicker({ player }: { player: PlayerState | null }) {
  const choices = usePlayerChoices();
  return (
    <Field htmlFor="mediaPlayerSelect" label={t("sections.media.playerLabel")}>
      <NativeSelect id="mediaPlayerSelect" value={player?.picked ? player.id : ""} onValueChange={(id) => controlMedia("pick", id)}
        options={[{ value: "", label: t("sections.media.automatic") }, ...choices.map(({ id, name }) => ({ value: id, label: name }))]} />
    </Field>
  );
}

/** The switch that hands the player the client's media keys, where the server leaves it to the user. */
function MediaKeys() {
  const s = useSettings();
  if (!s.show.mediaKeys) return null;
  return (
    <SwitchRow id="mediaKeysToggle" label={t("sections.media.keysLabel")} title={t("sections.media.keysTitle")}
      checked={s.mediaKeys} onToggle={s.toggleMediaKeys} />
  );
}

/** The switch that has the server read the track's picture for this page, where it is left to the user. */
function FetchArtwork() {
  const s = useSettings();
  if (!s.show.mediaArtwork) return null;
  return (
    <SwitchRow id="mediaArtworkToggle" label={t("sections.media.artworkLabel")} title={t("sections.media.artworkTitle")}
      checked={s.mediaArtwork} onToggle={s.toggleMediaArtwork} />
  );
}

/** The media player panel's body, `active` while it is on screen. */
export function MediaPlayer({ active }: { active: boolean }) {
  const player = useMediaPlayer();
  useMediaPanelOpen(active);
  if (!player) {
    return (
      <div className="media-player flex w-full flex-col gap-3 p-2">
        <p id="mediaNothing" className="text-center text-sm text-muted-foreground">{t("sections.media.nothing")}</p>
        <PlayerPicker player={null} />
        <MediaKeys />
        <FetchArtwork />
      </div>
    );
  }
  const { repeat, shuffle } = player;
  const playing = player.state === "playing";
  const title = player.title || t("sections.media.untitled");
  const detail = [player.artist, player.album].filter(Boolean);
  return (
    <div className="media-player flex w-full flex-col gap-3 p-2">
      <Artwork src={player.artwork} />
      <div className="min-w-0 text-center">
        <p id="mediaTitle" className="line-clamp-2 text-sm font-medium" title={title}>{title}</p>
        {detail.map((line, index) => <p key={index} className="truncate text-xs text-muted-foreground" title={line}>{line}</p>)}
      </div>
      {player.length > 0 && <Position key={`${player.id} ${player.title}`} player={player} active={active} />}
      <div className="flex items-center justify-center gap-1">
        {shuffle !== null && (
          <Control id="mediaShuffle" title={t("sections.media.shuffle")} pressed={shuffle} onClick={() => controlMedia("shuffle", !shuffle)}><Shuffle className="size-4" /></Control>
        )}
        <Control id="mediaPrevious" title={t("sections.media.previous")} disabled={!player.canPrevious} onClick={() => controlMedia("previous")}><SkipBack className="size-4" /></Control>
        <Control id="mediaPlayPause" title={t(playing ? "sections.media.pause" : "sections.media.play")} primary onClick={() => controlMedia(playing ? "pause" : "play")}>
          {playing ? <Pause className="size-4" /> : <Play className="size-4" />}
        </Control>
        <Control id="mediaStop" title={t("sections.media.stop")} disabled={player.state === "stopped"} onClick={() => controlMedia("stop")}><Square className="size-4" /></Control>
        <Control id="mediaNext" title={t("sections.media.next")} disabled={!player.canNext} onClick={() => controlMedia("next")}><SkipForward className="size-4" /></Control>
        {repeat !== null && (
          <Control id="mediaRepeat" title={t(REPEAT_TITLES[repeat])} pressed={repeat !== "none"} onClick={() => controlMedia("repeat", NEXT_REPEAT[repeat])}>
            {repeat === "track" ? <Repeat1 className="size-4" /> : <RepeatIcon className="size-4" />}
          </Control>
        )}
      </div>
      {player.volume !== null && <Volume volume={player.volume} />}
      <PlayerPicker player={player} />
      <MediaKeys />
      <FetchArtwork />
    </div>
  );
}
