/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * How a page follows the session's media player (lib/media-player.ts), which it
 * tells the dashboards and takes their controls for, and holds the client's
 * media keys for it (lib/media-keys.ts): nothing until the setting is on and a
 * player is there; then the player's title, a handler for each key it takes, and
 * an anchor element played and paused as it is; a key sent as `media,<action>`;
 * artwork asked for with its setting on alone; a refused play retried on the next
 * gesture; and the frame that holds it all removed once the player, the session,
 * or the setting goes. The browser's media session, the frame, its audio element,
 * and its timers are stand-ins the checks step by hand.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { mock } from 'node:test';
import type { PlayerState } from '../../web/selkies-web-core/lib/media-player.ts';
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [media-keys] ${label}  ${JSON.stringify(detail)}`);
}

/** Whether the browser refuses to play before a gesture. */
let refuses = false;
/** The elements the module made. */
const anchors: FakeAudio[] = [];

/** An audio element that plays at once, or refuses to. */
class FakeAudio implements StandIn<HTMLAudioElement> {
    loop = false;
    paused = true;
    src = '';
    srcObject: MediaStream | null = null;

    constructor() { anchors.push(this); }

    play(): Promise<void> {
        if (refuses) return Promise.reject(new DOMException('no gesture yet', 'NotAllowedError'));
        this.paused = false;
        return Promise.resolve();
    }

    pause(): void { this.paused = true; }
}

/** The metadata the module shows. */
class FakeMetadata {
    title: string;
    artist: string;
    /** The address of its picture. */
    cover: string;

    constructor(init: { title: string; artist: string; artwork: MediaImage[] }) {
        this.title = init.title;
        this.artist = init.artist;
        this.cover = init.artwork.map((image) => image.src).join();
    }
}

const handlers = new Map<string, (details?: { seekTime: number }) => void>();
/** The position the browser was last given; undefined once cleared. */
let shown: MediaPositionState | undefined;
const session: { metadata: FakeMetadata | null; playbackState: MediaSessionPlaybackState; setPositionState: (state?: MediaPositionState) => void; setActionHandler: (action: string, handler: (() => void) | null) => void } = {
    metadata: null,
    playbackState: 'none',
    setPositionState: (state) => { shown = state; },
    setActionHandler: (action, handler) => {
        if (handler) handlers.set(action, handler);
        else handlers.delete(action);
    },
};
/** What the sound engines of the anchors' frames did. */
const engine: string[] = [];
/** A sound engine, which gives a stream. */
class FakeContext {
    createMediaStreamDestination(): MediaStreamAudioDestinationNode {
        return standIn<MediaStreamAudioDestinationNode>({ stream: { id: 'stream' } });
    }

    suspend(): Promise<void> { engine.push('suspend'); return Promise.resolve(); }

    resume(): Promise<void> { engine.push('resume'); return Promise.resolve(); }

    close(): Promise<void> { engine.push('close'); return Promise.resolve(); }
}
/** How many frames the page holds. */
let frames = 0;
/** A frame, whose document makes the anchor and whose navigator has the media session. */
function frame(): StandIn<HTMLIFrameElement> {
    return {
        contentDocument: { defaultView: standIn<Window & typeof globalThis>({ AudioContext: FakeContext }), createElement: () => standIn<HTMLAudioElement>(new FakeAudio()), body: { append: (): void => { /* kept by the module */ } } },
        contentWindow: { navigator: { mediaSession: session } },
        remove: (): void => {
            frames--;
            handlers.clear();
            session.metadata = null;
            session.playbackState = 'none';
            shown = undefined;
        },
    };
}
/** The players the dashboards were told. */
const posted: Array<PlayerState | null> = [];
/** And those they were told there are to pick from. */
const choices: unknown[][] = [];
const gestures = new Map<string, () => void>();
Object.defineProperty(globalThis, 'navigator', { value: { mediaSession: session }, configurable: true });
Object.assign(globalThis, {
    window: {
        location: { origin: 'https://desk.example' },
        postMessage: (message: { type: string; player: PlayerState | null; players: unknown[] }): void => {
            posted.push(message.player);
            choices.push(message.players);
        },
        addEventListener: (type: string, listener: () => void): void => { gestures.set(type, listener); },
        removeEventListener: (type: string): void => { gestures.delete(type); },
    },
    document: { title: 'Desk', baseURI: 'https://desk.example/sub/', createElement: frame, body: { append: (): void => { frames++; } } },
    MediaMetadata: FakeMetadata,
});
mock.timers.enable({ apis: ['setTimeout'] });

const { anchorTone, createMediaKeys, CONFIRM_MS, PRIME_MS, REOPEN_MS, TRACK_MS } = await import('../../web/selkies-web-core/lib/media-keys.ts');
const { createMediaPlayer } = await import('../../web/selkies-web-core/lib/media-player.ts');

const sent: string[] = [];
const stored: Array<[string, boolean]> = [];
let released = 0;
const keys = createMediaKeys({
    send: (message) => { sent.push(message); },
    readStored: () => null,
    store: (key, on) => { stored.push([key, on]); },
    turned: () => { media.ask(); },
    released: () => { released++; },
});

const media = createMediaPlayer({
    send: (message) => { sent.push(message); },
    readStored: () => null,
    store: (key, on) => { stored.push([key, on]); },
    changed: keys.follow,
    keysOn: keys.on,
});

/** Lets the promises a play settles run. */
const settle = async (): Promise<void> => { for (let i = 0; i < 5; i++) await Promise.resolve(); };
/** Tells the page of a player that takes `next` alone. */
const player = (state: string, title = 'Song', more: Record<string, unknown> = {}): void => {
    media.receive({ state, title, artist: 'Band', album: '', can_next: true, can_previous: false, ...more });
};
const held = (): string => [...handlers.keys()].sort().join();
const latest = (): FakeAudio | undefined => anchors.at(-1);

player('playing');
check('off, nothing is held', frames === 0 && released === 0, frames);

check('another message is not the setting', !keys.pick('setVolume', 1));
check('the setting is taken', keys.pick('setMediaKeys', true));
await settle();
check('and stored', JSON.stringify(stored) === '[["media_keys",true]]', stored);
check('on, the player is shown', session.metadata?.title === 'Song' && session.metadata.artist === 'Band' && session.playbackState === 'playing', session);
check('under the Selkies logo', session.metadata?.cover === 'https://desk.example/sub/media-artwork.png', session.metadata);
check('the anchor plays in a loop', latest()?.paused === false && latest()?.loop === true);
check('only the keys the player takes are held', held() === 'nexttrack,pause,play,stop', held());
mock.timers.tick(PRIME_MS);

handlers.get('nexttrack')?.();
check('a track key is sent and pauses nothing', sent.join() === 'media,next' && latest()?.paused === false, sent);
handlers.get('pause')?.();
check('a pause is sent and shown at once', sent.at(-1) === 'media,pause' && latest()?.paused === true && session.playbackState === 'paused', session);
mock.timers.tick(CONFIRM_MS);
await settle();
check('a pause the player did not follow is taken back', latest()?.paused === false && session.playbackState === 'playing', session);
handlers.get('pause')?.();
player('paused');
mock.timers.tick(CONFIRM_MS);
await settle();
check('one it followed stays, its keys still held', latest()?.paused === true && held() === 'nexttrack,pause,play,stop', held());

player('none');
check('without a player the frame goes, and the page is told', frames === 0 && latest()?.paused === true && released === 1, { frames, released });
player('none');
check('once', released === 1, released);

player('paused', '');
await settle();
check('a player met paused plays the anchor first, so the browser registers it', latest()?.paused === false && session.playbackState === 'paused', session);
check('an untitled track shows the page\'s title', session.metadata?.title === 'Desk', session.metadata);
mock.timers.tick(PRIME_MS);
check('and pauses it then', latest()?.paused === true);
handlers.get('play')?.();
await settle();
check('so a key starts it', sent.at(-1) === 'media,play' && latest()?.paused === false, sent);

media.disconnected();
check('a lost session gives everything back', frames === 0, frames);

refuses = true;
player('playing');
await settle();
check('a refused play waits for a gesture', latest()?.paused === true && gestures.size > 0, [...gestures.keys()]);
refuses = false;
gestures.get('pointerdown')?.();
await settle();
check('and plays on it', latest()?.paused === false && gestures.size === 0, [...gestures.keys()]);

keys.push({ media_keys: false });
check('a pushed off gives everything back and is not stored', frames === 0 && stored.length === 1, stored);
keys.resolve({ media_keys: { value: true, locked: true } });
await settle();
check('an operator\'s value turns it on', handlers.size > 0, held());
media.receive({ state: 'dancing' });
check('a state this page does not know is no player', frames === 0, frames);

media.receive({ state: 'playing', title: 'Song', length: 200, position: 50, rate: 1, can_seek: true });
check('the place in the track is shown', shown?.duration === 200 && Math.abs((shown.position ?? 0) - 50) < 1, shown);
handlers.get('seekto')?.({ seekTime: 120 });
check('a seek is sent and shown at once', sent.at(-1) === 'media,seek,120' && Math.abs((shown?.position ?? 0) - 120) < 1, shown);
player('paused', 'Song', { length: 200, position: 400 });
check('a place past the end is shown as the end', shown?.position === 200, shown);
check('a player that cannot seek takes none', !handlers.has('seekto'), held());
player('playing');
check('a track of unknown length has no end, rather than the anchor\'s', shown?.duration === Infinity, String(shown?.duration));
player('none');
check('one frame is made at a time, and none is left', frames === 0, frames);

const art = 'ab'.repeat(16);
const artwork = `https://desk.example/sub/api/media/artwork/${art}`;
sent.length = 0;
player('playing', 'One', { player: 'spotify', artwork: null });
check('artwork is not asked for before the setting is known', sent.length === 0, sent);
media.resolve({ media_artwork: { value: true, locked: false } });
check('then the server is asked to read it', sent.join() === 'media,artwork', sent);
player('playing', 'One', { player: 'spotify', artwork: art, players: [{ id: 'spotify', name: 'Spotify' }, { id: 'vlc' }, 7] });
check('a track\'s own artwork is shown', session.metadata?.cover === artwork, session.metadata);
check('the dashboards are told the player', posted.at(-1)?.artwork === artwork && JSON.stringify(choices.at(-1)) === '[{"id":"spotify","name":"Spotify"},{"id":"vlc","name":"vlc"}]', posted.at(-1));
player('playing', 'Two', { player: 'spotify', artwork: null });
check('it stays while the next track\'s is read', session.metadata?.title === 'Two' && session.metadata.cover === artwork, session.metadata);
check('and asked for', sent.join() === 'media,artwork,media,artwork', sent);
player('playing', 'Two', { player: 'spotify', artwork: art });
check('the artwork setting is taken', media.pick('setMediaArtwork', false) && JSON.stringify(stored.at(-1)) === '["media_artwork",false]', stored);
check('off, the logo is shown', session.metadata?.cover.endsWith('media-artwork.png') === true && posted.at(-1)?.artwork === '', session.metadata);
sent.length = 0;
player('playing', 'Two', { player: 'spotify', artwork: null });
check('and nothing asked for', sent.length === 0, sent);
media.pick('setMediaArtwork', true);
check('on again, it is asked for at once', sent.join() === 'media,artwork', sent);
player('playing', 'Three', { player: 'vlc', artwork: null });
check('but not for another player', session.metadata?.cover.endsWith('media-artwork.png') === true, session.metadata);
player('playing', 'Four', { player: 'vlc', artwork: '../../secret' });
check('an artwork that is no id is none', posted.at(-1)?.artwork === '', posted.at(-1)?.artwork);
check('what a player lacks is told as lacking', posted.at(-1)?.shuffle === null && posted.at(-1)?.volume === null && posted.at(-1)?.repeat === null);

keys.pick('setMediaKeys', false);
sent.length = 0;
player('playing', 'Five', { player: 'vlc', artwork: art });
player('playing', 'Six', { player: 'vlc', artwork: null });
check('with the media keys off and no panel open, no artwork is asked for, nor the last one kept',
    sent.length === 0 && posted.at(-1)?.artwork === '', sent);
check('a panel that opens is told of', media.control({ type: 'mediaPanelOpen', open: true }));
check('and has it read', sent.join() === 'media,artwork', sent);
player('playing', 'Six', { player: 'vlc', artwork: art });
media.control({ type: 'mediaPanelOpen', open: true });
check('once', sent.length === 1 && posted.at(-1)?.artwork === artwork, sent);
media.control({ type: 'mediaPanelOpen', open: false });
player('playing', 'Seven', { player: 'vlc', artwork: null });
check('closed, it asks for no more', sent.length === 1, sent);
keys.pick('setMediaKeys', true);
check('the media keys do, as they come on', sent.length === 2 && sent[1] === 'media,artwork', sent);

sent.length = 0;
for (const [action, value] of [['play'], ['shuffle', true], ['repeat', 'track'], ['volume', 0.5], ['pick', ''], ['pick', 'a,b'], ['quit']] as const) {
    media.control({ type: 'mediaControl', action, value });
}
check('a dashboard\'s controls go to the server, and nothing else does', sent.join(' ') === 'media,play media,shuffle,1 media,repeat,track media,volume,0.5 media,pick,', sent);
check('another message is no control', !media.control({ type: 'setVolume', value: 1 }));
media.receive({ state: 'none', players: [{ id: 'vlc', name: 'VLC' }] });
check('a player that is only there to pick holds nothing', frames === 0 && posted.at(-1) === null && choices.at(-1)?.length === 1, choices.at(-1));
media.disconnected();
check('a lost session leaves no player, nor one to pick', choices.at(-1)?.length === 0 && posted.at(-1) === null);

// Firefox, where the system's entry keeps the first track until the frame goes.
Object.defineProperty(globalThis, 'navigator', {
    value: { mediaSession: session, userAgent: 'Mozilla/5.0 (X11; Linux x86_64; rv:162.0) Gecko/20100101 Firefox/162.0' },
    configurable: true,
});
let entry = '';
let told: FakeMetadata | null = null;
Object.defineProperty(session, 'metadata', {
    get: () => told,
    set: (metadata: FakeMetadata | null) => {
        told = metadata;
        if (!metadata) entry = '';
        else entry ||= `${metadata.title} ${metadata.cover.slice(-1)}`;
    },
});
let gaveUp = 0;
const inFirefox = createMediaKeys({ send: () => { /* not looked at */ }, readStored: () => null, store: () => { /* kept nowhere */ }, released: () => { gaveUp++; } });
const firefoxMedia = createMediaPlayer({
    send: () => { /* not looked at */ }, readStored: () => null, store: () => { /* kept nowhere */ }, changed: inFirefox.follow, keysOn: inFirefox.on,
});
firefoxMedia.resolve({ media_artwork: { value: true, locked: false } });
inFirefox.pick('setMediaKeys', true);
const track = (title: string, id: string | null, more: Record<string, unknown> = {}): void => {
    firefoxMedia.receive({ state: 'playing', title, player: 'spotify', artwork: id && id.repeat(32), length: 200, position: 1, ...more });
};
const pass = async (ms: number): Promise<void> => {
    for (let spent = 0; spent < ms; spent += 100) { mock.timers.tick(100); await settle(); }
};
track('One', 'a');
await pass(3000);
check('Firefox shows the first track', entry === 'One a' && frames === 1, entry);
const made = anchors.length;
track('Two', null);
await pass(200);
track('Two', 'b');
await pass(200);
track('Two', 'b', { position: 30 });
await pass(TRACK_MS);
check('the frame goes for a new track', frames === 0 && entry === '', entry);
track('Two', 'b', { position: 31 });
check('and is not made before the system took the entry away', frames === 0);
await pass(REOPEN_MS);
check('then one is made for it, its artwork too', entry === 'Two b' && frames === 1 && anchors.length === made + 1, { entry, frames });
check('without giving the keys up', gaveUp === 0);
await pass(3000);
track('Two', 'b', { state: 'paused', position: 40, volume: 0.5 });
await pass(3000);
check('a pause, a seek, or a volume leaves the frame', anchors.length === made + 1 && frames === 1);
track('Three', 'c');
await pass(TRACK_MS);
firefoxMedia.receive({ state: 'none' });
await pass(3000);
check('a player that goes in between leaves none', frames === 0 && entry === '', frames);

// It refuses a length without an end as well.
let cleared = false;
session.setPositionState = (state): void => {
    if (state && !Number.isFinite(state.duration)) throw new TypeError("'duration' is not a finite floating-point value");
    cleared = state === undefined;
};
firefoxMedia.receive({ state: 'playing', title: 'Live', player: 'radio' });
await pass(200);
check('a track of unknown length is held there too, and told on', cleared && latest()?.paused === false && posted.at(-1)?.title === 'Live', { cleared });
firefoxMedia.receive({ state: 'none' });

// Safari, which shows the element's own place whenever that jumps, as at each turn of a loop.
const SAFARI = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15';
Object.defineProperty(globalThis, 'navigator', {
    value: { mediaSession: session, platform: 'MacIntel', userAgent: SAFARI },
    configurable: true,
});
firefoxMedia.receive({ state: 'playing', title: 'Song', player: 'spotify', length: 200 });
await pass(200);
check('in Safari the anchor plays a stream, which never jumps',
    latest()?.srcObject?.id === 'stream' && !latest()?.loop && latest()?.src === '' && latest()?.paused === false, { id: latest()?.srcObject?.id, engine });
await pass(1000);
firefoxMedia.receive({ state: 'paused', title: 'Song', player: 'spotify', length: 200 });
firefoxMedia.receive({ state: 'playing', title: 'Song', player: 'spotify', length: 200 });
await pass(200);
firefoxMedia.receive({ state: 'none' });
check('and its sound engine, which would take the seek bar, never runs and is closed with it', engine.join() === 'suspend,close', engine);
Object.defineProperty(globalThis, 'navigator', {
    value: { mediaSession: session, platform: 'Linux x86_64', userAgent: SAFARI },
    configurable: true,
});
firefoxMedia.receive({ state: 'playing', title: 'Song', player: 'spotify', length: 200 });
await pass(200);
check('in WebKit on Linux, which holds a silent stream back and can carry the same user agent, it plays the file', latest()?.loop === true && !latest()?.srcObject && latest()?.src !== '');
firefoxMedia.receive({ state: 'none' });

const tone = new DataView(await anchorTone().arrayBuffer());
const samples = Array.from({ length: (tone.byteLength - 44) / 2 }, (_, i) => tone.getInt16(44 + i * 2, true));
const peak = Math.max(...samples);
check('the tone passes Firefox\'s threshold of 12 and stays below hearing', peak > 12 && peak <= 33, peak);
check('and ends where it starts', Math.abs(samples[0] ?? 0) <= 1 && Math.abs(samples.at(-1) ?? 0) <= 1);

process.exit(failed ? 1 : 0);
