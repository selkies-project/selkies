/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The session's media player, end to end: players on the session bus (the
// suites' `mpris-player`), sound streams under their names (`pacat`), and the
// dashboard's Media Player panel, which shows the current one and drives it.
//
// Left to itself the server goes to no player that does not play, be it there
// from the start, new beside one that is paused, or left over, and to none
// that plays without a sound, as a browser does for a page's silent
// animation; a page may pick any of them, and the last pick is gone back to
// whenever that player is there. What the panel does reaches the player, and
// what the player says reaches the panel, the artwork too, which the server
// serves as its own. With `media_keys` the page's media session
// names the track while there is a player, and nothing holds the keys before
// the setting is on or once the player went.
//
// websockets: the sidebar, on X11. webrtc: the same, in Firefox. wayland: the
// toolbar, whose panel floats, on the server's compositor over websockets.
// rust: the Rust interface, for the artwork alone, which must make its card no
// taller.
import { type ChildProcess, spawn } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import type { Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { choices, control, sidebarOpen, sidebarSection } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, REPO, sleep, suiteOf } from '../lib/env.ts';
import { isRust } from '../lib/rust-interface.ts';
import { Host, suitesBin } from '../lib/host.ts';
import { launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** How long a change may take to reach the panel, the wait for a new player's sound included. */
const REACH_S = 5;
/** How long a change that must not come is watched for: past the server's patience with a silent player. */
const WATCH_MS = 4500;

/** A session bus of the suite's own, which activates nothing. */
async function privateBus(): Promise<{ address: string; dir: string; stop: () => void }> {
    const dir = mkdtempSync(join(tmpdir(), 'selkies-media-bus-'));
    const config = join(dir, 'session.conf');
    writeFileSync(config, `<busconfig><type>session</type><listen>unix:tmpdir=${dir}</listen>`
        + '<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy></busconfig>');
    const daemon = spawn('dbus-daemon', [`--config-file=${config}`, '--nofork', '--print-address=1'], { stdio: ['ignore', 'pipe', 'inherit'] });
    const address = await new Promise<string>((resolve, reject) => {
        createInterface({ input: daemon.stdout }).once('line', (line) => resolve(line.trim()));
        daemon.once('error', reject);
        daemon.once('exit', (code) => { reject(new Error(`dbus-daemon exited ${code}`)); });
    });
    return { address, dir, stop: () => { daemon.kill(); rmSync(dir, { recursive: true, force: true }); } };
}

/** A player on the bus, the calls it took, and the sound under its name. */
class Player {
    readonly calls: string[] = [];
    readonly #process: ChildProcess;
    readonly #name: string;
    #sound: ChildProcess | null = null;

    private constructor(process: ChildProcess, name: string) {
        this.#process = process;
        this.#name = name;
    }

    /** Puts one on the bus, in `state`. */
    static async start(bus: string, id: string, name: string, state: string, artwork = ''): Promise<Player> {
        const process = spawn(suitesBin('mpris-player'), [id, name, state, artwork], {
            env: { ...globalThis.process.env, DBUS_SESSION_BUS_ADDRESS: bus }, stdio: ['pipe', 'pipe', 'inherit'],
        });
        const player = new Player(process, name);
        await within(new Promise<void>((resolve, reject) => {
            createInterface({ input: process.stdout }).on('line', (line) => {
                if (line === 'ready') resolve();
                else player.calls.push(line);
            });
            process.once('exit', (code) => reject(new Error(`mpris-player exited ${code}`)));
        }), 'the player', 15);
        return player;
    }

    /** Changes its state from its own side. */
    turn(state: 'Playing' | 'Paused' | 'Stopped'): void {
        this.#process.stdin?.write(`${state}\n`);
    }

    /** Plays a stream under its name, or ends it. */
    sound(on: boolean): void {
        this.#sound?.kill('SIGKILL');
        this.#sound = on
            ? spawn('pacat', ['--playback', '--raw', `--client-name=${this.#name}`, `--property=application.name=${this.#name}`, '/dev/zero'], { stdio: 'ignore' })
            : null;
    }

    /** Leaves the bus. */
    quit(): void {
        this.sound(false);
        this.#process.kill();
    }
}

/** What the panel shows. */
interface Shown {
    title: string | null;
    nothing: boolean;
    playing: boolean;
    choices: string[];
    artwork: string;
    shuffle: string | null;
    repeat: string | null;
    volume: string | null;
    position: string | null;
}

const SHOWN_JS = `(() => {
  const at = (id) => document.getElementById(id);
  return {
    title: at('mediaTitle')?.textContent ?? null,
    nothing: at('mediaNothing') !== null,
    playing: at('mediaPlayPause')?.title === 'Pause',
    choices: [...(at('mediaPlayerSelect')?.options ?? [])].map((o) => o.textContent),
    artwork: at('mediaArtwork')?.naturalWidth > 0 ? new URL(at('mediaArtwork').src).pathname : '',
    shuffle: at('mediaShuffle')?.getAttribute('aria-pressed') ?? null,
    repeat: at('mediaRepeat')?.title ?? null,
    volume: at('mediaVolume')?.value ?? null,
    position: at('mediaPosition')?.textContent ?? null,
  };
})()`;

/** The page's hold on the media keys: how many, and the track its media session names. */
const HELD_JS = `(() => {
  const frames = [...document.querySelectorAll('iframe[hidden]')].filter((f) => f.contentDocument?.querySelector('audio'));
  return { frames: frames.length, title: frames[0]?.contentWindow.navigator.mediaSession?.metadata?.title ?? null };
})()`;

/** The same of the Rust interface, but for the choices, which it shows once their list is opened, and the address of the artwork, which it draws. */
const RUST_SHOWN_JS = `(() => {
  const at = (id) => document.querySelector('.selkies-ui-words [data-id="' + id + '"]');
  const drawn = JSON.parse(window.__selkiesUiAgent?.('{"cmd":"layout"}') ?? '{}').tree?.elements ?? [];
  return {
    title: at('media:title')?.textContent ?? null,
    nothing: at('media:nothing') !== null,
    playing: at('media:pause') !== null,
    choices: [],
    artwork: drawn.some((e) => e.id === 'media:cover') ? '/api/media/artwork/' + '0'.repeat(32) : '',
    shuffle: at('media:shuffle')?.getAttribute('aria-pressed') ?? null,
    repeat: at('media:repeat')?.getAttribute('aria-label') ?? null,
    volume: at('slider:media_volume')?.getAttribute('aria-valuetext') ?? null,
    position: at('slider:media_seek')?.getAttribute('aria-valuetext') ?? null,
  };
})()`;

const shown = async (page: Page): Promise<Shown> => within(page.evaluate<Shown>((await isRust(page)) ? RUST_SHOWN_JS : SHOWN_JS));
/** With the players there are to choose from. */
const offered = async (page: Page): Promise<Shown> => ({ ...await shown(page), choices: (await choices(page, '#mediaPlayerSelect')).map((one) => one.text) });
/** Picks a player by its name. */
async function pickPlayer(page: Page, name: string): Promise<void> {
    const wanted = (await choices(page, '#mediaPlayerSelect')).find((one) => one.text === name);
    await (await control(page, '#mediaPlayerSelect')).selectOption(wanted?.value ?? name);
}
const held = (page: Page): Promise<{ frames: number; title: string | null }> => within(page.evaluate(HELD_JS));

/** Waits until what `read` gives holds, and gives the last of it. */
async function until<T>(read: () => Promise<T>, holds: (value: T) => boolean, seconds = REACH_S): Promise<{ ok: boolean; value: T }> {
    let value = await read();
    for (const end = Date.now() + seconds * 1000; !holds(value) && Date.now() < end;) {
        await sleep(50);
        value = await read();
    }
    return { ok: holds(value), value };
}

/** Whether what `read` gives holds all through the watch. */
async function stays<T>(read: () => Promise<T>, holds: (value: T) => boolean): Promise<{ ok: boolean; value: T }> {
    let value = await read();
    for (const end = Date.now() + WATCH_MS; holds(value) && Date.now() < end;) {
        await sleep(100);
        value = await read();
    }
    return { ok: holds(value), value };
}

/** Moves a slider by the keyboard, from its end. */
async function slide(page: Page, id: string, keys: string[]): Promise<void> {
    await (await control(page, `#${id}`)).focus();
    for (const key of keys) await page.keyboard.press(key);
}

interface Round { mode: string; wayland: boolean; layout: 'default' | 'wish'; engine: Engine }

async function round(host: Host, res: Checks, tag: string, { mode, wayland, layout, engine }: Round): Promise<void> {
    const bus = await privateBus();
    const players: Player[] = [];
    const start = async (...args: [string, string, string, string?]): Promise<Player> => {
        const player = await Player.start(bus.address, ...args);
        players.push(player);
        return player;
    };
    const entry = (page: Page) => (layout === 'wish'
        ? page.locator('button[aria-label="Media Player"]') : page.getByText('Media Player', { exact: true })).first();
    try {
        const { url } = await host.start({
            label: tag, mode, wayland,
            env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: layout, DBUS_SESSION_BUS_ADDRESS: bus.address },
        });
        const client = await launchClient(url, { mode, engine });
        try {
            const { page } = client;
            const now = (): Promise<Shown> => shown(page);
            const all = (): Promise<Shown> => offered(page);
            const press = async (selector: string): Promise<void> => { await (await control(page, selector)).click(); };
            res.check(`[${tag}] video flows`, Boolean(await (mode === 'webrtc' ? waitWrVideo(page, 90) : waitWsVideo(page, 60))), '');
            const rust = await isRust(page);
            if (layout === 'default') await sidebarOpen(page);
            const open = async (): Promise<void> => {
                if (!rust) await entry(page).waitFor({ timeout: 15000 });
                if (layout === 'wish') await entry(page).click();
                else await sidebarSection(page, rust ? 'media' : 'Media Player');
            };
            await open();
            let seen = await until(all, (s) => s.nothing && s.choices.join() === 'Automatic');
            res.check(`[${tag}] without a player the panel says so`, seen.ok, seen.value);

            const music = await start('music.instance1', 'Music', 'Paused', pathToFileURL(join(REPO, 'docs/assets/logo/mark-512x512.png')).href);
            seen = await until(all, (s) => s.choices.length === 2);
            res.check(`[${tag}] a paused player is offered, and not gone to`,
                seen.ok && seen.value.title === null && seen.value.choices.join() === 'Automatic,Music', seen.value);
            const other = await start('other', 'Other', 'Paused');
            seen = await until(all, (s) => s.choices.join() === 'Automatic,Music,Other');
            res.check(`[${tag}] so is another, and still none is gone to`, seen.ok && seen.value.nothing, seen.value);

            await pickPlayer(page, 'Music');
            seen = await until(now, (s) => s.title === 'First Song' && s.artwork.includes('/api/media/artwork/'));
            res.check(`[${tag}] picked, it shows, with artwork the server made`,
                seen.ok && !seen.value.playing && /\/api\/media\/artwork\/[0-9a-f]{32}$/.test(seen.value.artwork), seen.value);
            await press('#mediaArtworkToggle');
            // The Rust interface gives the room to the words instead.
            seen = await until(now, (s) => (rust ? s.artwork === '' : s.artwork.endsWith('/media-artwork.png')));
            res.check(`[${tag}] with Fetch artwork off, the logo is shown`, seen.ok, seen.value);
            await press('#mediaArtworkToggle');
            seen = await until(now, (s) => s.artwork.includes('/api/media/artwork/'));
            res.check(`[${tag}] and with it on, the artwork again`, seen.ok, seen.value);
            await pickPlayer(page, 'Automatic');
            await until(now, (s) => s.nothing);

            music.turn('Playing');
            seen = await stays(now, (s) => s.nothing);
            res.check(`[${tag}] a player that plays without a sound is not gone to`, seen.ok, seen.value);
            music.sound(true);
            seen = await until(now, (s) => s.title === 'First Song' && s.playing);
            res.check(`[${tag}] it is once it is heard`, seen.ok, seen.value);

            // Nothing is read or listened for while no page is there.
            await page.goto('about:blank');
            await sleep(6000);
            music.turn('Paused');
            await sleep(500);
            music.turn('Playing');
            await sleep(4000);
            await page.goto(url);
            await (mode === 'webrtc' ? waitWrVideo(page, 90) : waitWsVideo(page, 60));
            if (layout === 'default') await sidebarOpen(page);
            await open();
            seen = await until(now, (s) => s.title === 'First Song' && s.playing && s.artwork.includes('/api/media/artwork/'));
            res.check(`[${tag}] a page that joins is told of what started while none was there`, seen.ok, seen.value);

            const late: number[] = [];
            for (let i = 0; i < 20; i++) {
                const title = i % 2 ? 'First Song' : 'Second Song';
                const pressed = Date.now();
                await press('#mediaNext');
                const next = await until(now, (s) => s.title === title);
                if (!next.ok || Date.now() - pressed > 1500) late.push(Date.now() - pressed);
            }
            res.check(`[${tag}] every press of Next shows its track at once`,
                late.length === 0 && music.calls.filter((call) => call === 'Next').length === 20, { late });

            await press('#mediaShuffle');
            await press('#mediaRepeat');
            seen = await until(now, (s) => s.shuffle === 'true' && s.repeat === 'Repeat: all');
            res.check(`[${tag}] shuffle and repeat reach the player and show`,
                seen.ok && music.calls.includes('Shuffle true') && music.calls.includes('LoopStatus Playlist'), { ...seen.value, calls: music.calls.slice(-2) });
            await slide(page, 'mediaVolume', ['Home', 'PageUp']);
            const volume = await until(now, () => music.calls.some((call) => /^Volume 0\.[0-9]/.test(call)));
            res.check(`[${tag}] so does the volume`, volume.ok, { calls: music.calls.slice(-3) });
            await slide(page, 'mediaSeek', ['End']);
            const sought = await until(now, () => music.calls.includes('SetPosition 200'));
            res.check(`[${tag}] and a seek`, sought.ok, { calls: music.calls.slice(-3) });
            await press(rust ? '#mediaPause' : '#mediaPlayPause');
            seen = await until(now, (s) => !s.playing);
            res.check(`[${tag}] and a pause, through which it stays`, seen.ok && seen.value.title !== null && music.calls.includes('Pause'), seen.value);
            music.sound(false);

            const browser = await start('browser', 'Browser', 'Paused');
            seen = await until(all, (s) => s.choices.length === 4);
            const title = seen.value.title;
            seen = await stays(now, (s) => s.title === title && !s.playing);
            res.check(`[${tag}] a new player that is paused takes nothing over`, seen.ok && title !== null, seen.value);
            browser.turn('Playing');
            seen = await stays(now, (s) => s.title === title && !s.playing);
            res.check(`[${tag}] nor does one that plays without a sound`, seen.ok, seen.value);
            browser.sound(true);
            seen = await until(now, (s) => s.playing);
            res.check(`[${tag}] one that is heard does`, seen.ok, seen.value);

            let hold = await held(page);
            res.check(`[${tag}] the media keys are left alone until asked for`, hold.frames === 0, hold);
            await press('#mediaKeysToggle');
            const track = (await now()).title;
            const took = await until(() => held(page), (h) => h.frames === 1 && h.title === track);
            res.check(`[${tag}] then the page's media session names the track`, took.ok, took.value);

            browser.quit();
            seen = await until(now, (s) => s.nothing);
            const stay = await stays(now, (s) => s.nothing);
            const left = (await all()).choices.join();
            hold = (await until(() => held(page), (h) => h.frames === 0)).value;
            res.check(`[${tag}] a player that goes leaves none to a paused one, nor the keys`,
                seen.ok && stay.ok && left === 'Automatic,Music,Other' && hold.frames === 0, { ...stay.value, hold });

            await pickPlayer(page, 'Music');
            const picked = await until(now, (s) => s.title !== null && !s.playing);
            other.sound(true);
            other.turn('Playing');
            seen = await stays(now, (s) => s.title !== null && !s.playing);
            res.check(`[${tag}] a player picked stays, though another plays`, picked.ok && seen.ok, seen.value);
            music.quit();
            seen = await until(all, (s) => s.playing && s.choices.length === 2);
            res.check(`[${tag}] while it is away, the one that plays is gone to`, seen.ok, seen.value);
            const again = await start('music.instance2', 'Music', 'Paused');
            const back = await until(all, (s) => s.title !== null && !s.playing && s.choices.length === 3);
            const name = (await choices(page, '#mediaPlayerSelect')).find((one) => one.picked)?.text;
            res.check(`[${tag}] once it is back, it is the one again`, back.ok && name === 'Music', { name, ...back.value });
            await pickPlayer(page, 'Automatic');
            seen = await until(now, (s) => s.playing);
            res.check(`[${tag}] until the automatic choice is picked`, seen.ok, seen.value);
            again.quit();
            other.quit();
            seen = await until(all, (s) => s.nothing && s.choices.join() === 'Automatic');
            res.check(`[${tag}] and with the last gone there is none again`, seen.ok, seen.value);
        } finally {
            await client.browser.close();
        }
    } finally {
        for (const player of players) player.quit();
        await host.stop();
        bus.stop();
    }
}

/** The assembled web bundle, the only one with the Rust interface in it (`scripts/ci/build-web.sh`). */
const WEB = join(REPO, 'dist/web');

/** Where the parts of the Rust interface's card are, by their ids. */
const PLACES_JS = `(() => {
  const told = JSON.parse(window.__selkiesUiAgent?.('{"cmd":"layout"}') ?? '{}');
  return Object.fromEntries((told.tree?.elements ?? []).map((e) => [e.id, e.rect]));
})()`;

async function rust(host: Host, res: Checks): Promise<void> {
    const bus = await privateBus();
    let music: Player | null = null;
    try {
        const { url } = await host.start({
            label: 'rust', mode: 'websockets',
            env: { SELKIES_WEB_ROOT: WEB, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: 'tactile', DBUS_SESSION_BUS_ADDRESS: bus.address },
        });
        music = await Player.start(bus.address, 'music', 'Music', 'Playing', pathToFileURL(join(REPO, 'docs/assets/logo/mark-512x512.png')).href);
        music.sound(true);
        const client = await launchClient(url, { mode: 'websockets', engine: 'chromium' });
        try {
            const { page } = client;
            const places = (): Promise<Record<string, number[] | undefined>> => within(page.evaluate(PLACES_JS));
            const press = async (id: string): Promise<void> => {
                const { ok, value } = await until(places, (at) => at[id] !== undefined);
                if (!ok) throw new Error(`no ${id}`);
                const [x, y, w, h] = value[id] ?? [0, 0, 0, 0];
                await page.mouse.click(x + w / 2, y + h * 0.6);
            };
            res.check('[rust] video flows', Boolean(await waitWsVideo(page, 60)), '');
            await press('activator');
            await press('tab:4');
            await pickPlayer(page, 'Music');
            const picked = await until(() => choices(page, '#mediaPlayerSelect'), (all) => all.find((one) => one.picked)?.text === 'Music');
            res.check('[rust] the player picked is the one its list names', picked.ok, picked.value);
            await pickPlayer(page, 'Automatic');
            let seen = await until(places, (at) => at['media:cover'] !== undefined, 10);
            const { 'set:media_artwork': below, 'media:cover': cover, 'media:by': by } = seen.value;
            res.check('[rust] the artwork is shown', cover !== undefined, seen.value);
            res.check('[rust] at the right, down to the last of the words', cover !== undefined && by !== undefined
                && cover[0] > by[0] + by[2] && Math.abs(cover[1] + cover[3] - by[1] - by[3]) < 1, { cover, by });
            await press('set:media_artwork');
            seen = await until(places, (at) => at['media:cover'] === undefined && at['media:title'] !== undefined);
            res.check('[rust] with Fetch artwork off it goes, and nothing below it moves',
                seen.ok && below !== undefined && Math.abs((seen.value['set:media_artwork']?.[1] ?? 0) - below[1]) < 1,
                { below, now: seen.value['set:media_artwork'] });
            await press('set:media_artwork');
            seen = await until(places, (at) => at['media:cover'] !== undefined);
            res.check('[rust] and with it on it is back', seen.ok, seen.value);
        } finally {
            await client.browser.close();
        }
    } finally {
        music?.quit();
        await host.stop();
        bus.stop();
    }
}

const ROUNDS: Record<string, Round> = {
    websockets: { mode: 'websockets', wayland: false, layout: 'default', engine: 'chromium' },
    webrtc: { mode: 'webrtc', wayland: false, layout: 'default', engine: 'firefox' },
    wayland: { mode: 'websockets', wayland: true, layout: 'wish', engine: 'chromium' },
};

for (const [which, round_] of Object.entries(ROUNDS)) {
    test(which, async () => {
        const res = new Checks(`media-player-${which}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await round(host, res, which, round_);
        } finally {
            await host.close();
        }
        res.finish();
    });
}

test('rust', async () => {
    if (!existsSync(join(WEB, 'selkies_ui_wasm.wasm'))) throw new Error(`${WEB} has no interface module: run scripts/ci/build-web.sh`);
    const res = new Checks('media-player-rust');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        await rust(host, res);
    } finally {
        await host.close();
    }
    res.finish();
});
