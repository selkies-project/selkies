/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// MIDI devices end to end: the browser's MIDI inputs, switched on from the
// dashboard, must be MIDI inputs of the session that are heard as they were
// played, over every transport. The browser's Web MIDI is a stand-in the
// suite plays by hand, since neither a headless browser nor its host has a
// device. The session's side is a PipeWire daemon of the suite's own, read
// with PipeWire's tools: `pw-link` lists what the server publishes and links it
// to `pw-mididump`, which prints each message with the time it is heard at.
//
// A run of notes handed to the page unevenly must be heard evenly. A page that
// goes with a key down must leave none sounding, and what an input was linked
// to must stay linked for the page that comes back: through a reload and, over
// WebSockets, past a connection that died without the server hearing of it.
// Where there is no daemon to publish to, the switch must go off again. Where the
// operator has the setting on, only the primary display's page may take the
// devices: a second display's is another page of the same browser. In secure
// mode the input can be handed from one controller to another: a page handed it
// must have its devices in the session, and one it is taken from no key down. A
// viewer there is one by its token, not by its address, and is not asked either.
import { type ChildProcess, spawn, spawnSync } from 'node:child_process';
import { accessSync, constants, existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { CutRelay } from '../lib/cut.ts';
import { sidebarOpen } from '../lib/dashboard.ts';
import { onPath } from '../lib/desktop.ts';
import { DASHBOARD_DIST, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { waitFor } from '../lib/microphone.ts';
import { type Client, launchClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** The browser's two inputs, by the stand-in's names for them. */
const DEVICES = { keys: 'Clavier maître 61', pads: 'Pads' } as const;
type Device = keyof typeof DEVICES;
/** What the server puts before a device's name. */
const PREFIX = 'Selkies MIDI ';
/** The reader's port. */
const READER = 'midi-dump:input';
/** Where the WebSocket round's page reaches the server, through a relay that can cut it off. */
const RELAY_PORT = Number(process.env.E2E_MIDI_PORT ?? '18218');

/** The run: notes this far apart by their time stamps, handed to the page later than that by these, in turn. */
const EVERY_MS = 30;
const LATE_MS = [0, 9, 2, 8, 1, 10];
const NOTES = 48;
/** How far off a gap between two notes heard may be. */
const EVEN_MS = 2;

/**
 * Web MIDI as the page finds it. `__midi.play` has a device give the page one
 * message, received at `at` by the page's clock, and `__midi.told` is whether
 * the page has acted on the server's settings.
 */
const WEB_MIDI = `
  window.__midi = {
    asked: 0,
    told: false,
    inputs: new Map(Object.entries(${JSON.stringify(DEVICES)}).map(([id, name]) =>
      [id, { id, name, state: 'connected', onmidimessage: null, close() { return Promise.resolve(this); } }])),
    play(id, bytes, at = performance.now()) {
      this.inputs.get(id).onmidimessage?.({ data: Uint8Array.from(bytes), timeStamp: at });
    },
    unplug(id) {
      this.inputs.get(id).state = 'disconnected';
      this.access.onstatechange?.();
    },
  };
  window.__midi.access = { inputs: window.__midi.inputs, onstatechange: null };
  navigator.requestMIDIAccess = () => { window.__midi.asked++; return Promise.resolve(window.__midi.access); };
  window.addEventListener('message', ({ data }) => { if (data?.type === 'serverSettings') window.__midi.told = true; });
`;

/** A note as the reader heard it: whether it began or ended, the key by its name, and when, in ms. */
interface Note { on: boolean; key: string; at: number }

/** A PipeWire daemon of the suite's own, and `pw-mididump` on it. */
class Graph {
    readonly dir = mkdtempSync(join(tmpdir(), 'selkies-midi-'));
    // With no session bus to ask for real-time priority.
    readonly #env = { ...process.env, PIPEWIRE_RUNTIME_DIR: this.dir, DBUS_SESSION_BUS_ADDRESS: `unix:path=${this.dir}/no-bus` };
    readonly #running: ChildProcess[] = [];
    #heard = '';

    #spawn(program: string, ...args: string[]): ChildProcess {
        const child = spawn(program, args, { env: this.#env, stdio: ['ignore', 'pipe', 'ignore'] });
        this.#running.push(child);
        return child;
    }

    #link(...args: string[]): { ok: boolean; ports: string[] } {
        const { status, stdout } = spawnSync('pw-link', args, { env: this.#env, encoding: 'utf8', timeout: 10_000 });
        return { ok: status === 0, ports: (stdout ?? '').split('\n') };
    }

    /**
     * Start the daemon and its reader.
     * @returns Why they do not run, or ''.
     */
    async start(): Promise<string> {
        for (const tool of ['pipewire', 'pw-link', 'pw-mididump', 'stdbuf']) if (!onPath(tool)) return `${tool} not installed`;
        this.#spawn('pipewire').stdout?.resume();
        if (!(await waitFor(() => existsSync(join(this.dir, 'pipewire-0')), 10))) return 'PipeWire did not come up';
        // Into a pipe the reader would print nothing until it had a page of it.
        this.#spawn('stdbuf', '-oL', 'pw-mididump').stdout?.on('data', (chunk: Buffer) => { this.#heard += chunk.toString(); });
        return (await waitFor(() => this.#link('-i').ports.includes(READER), 10)) ? '' : 'pw-mididump has no port';
    }

    /** @returns The inputs the server publishes, by their devices' names. */
    inputs(): string[] {
        const port = /^Selkies MIDI (.*):output$/;
        return this.#link('-o').ports.flatMap((name) => port.exec(name)?.[1] ?? []).sort();
    }

    /**
     * Link an input to the reader.
     * @param device Its device's name.
     * @returns Whether it was there to link.
     */
    listen(device: string): boolean {
        return this.#link(`${PREFIX}${device}:output`, READER).ok;
    }

    /** @returns What the reader has printed. */
    heard(): string { return this.#heard; }

    /**
     * The notes heard.
     * @param from Where in what the reader printed to begin.
     * @returns Them, in order.
     */
    notes(from = 0): Note[] {
        return [...this.#heard.slice(from).matchAll(/sec:([\d.]+) Note (On|Off) .*?: note +(\S+),/g)]
            .map(([, at, kind, key]) => ({ on: kind === 'On', key, at: Number(at) * 1000 }));
    }

    stop(): void {
        for (const child of this.#running.reverse()) child.kill('SIGKILL');
        rmSync(this.dir, { recursive: true, force: true });
    }
}

const inPage = (page: Page, script: string): Promise<unknown> => within(page.evaluate(script));
const play = (page: Page, device: Device, ...bytes: number[]): Promise<unknown> =>
    inPage(page, `window.__midi.play('${device}', ${JSON.stringify(bytes)})`);
/** Whether the page listens to a device. */
const taken = async (page: Page, device: Device): Promise<boolean> =>
    (await inPage(page, `window.__midi.inputs.get('${device}').onmidimessage !== null`)) === true;

/** The run of notes, every other message the end of the one before. */
const playUnevenly = (page: Page): Promise<unknown> => inPage(page, `new Promise((done) => {
  const late = ${JSON.stringify(LATE_MS)}, first = performance.now() + 50;
  for (let n = 0; n < ${NOTES}; n++) {
    const at = first + n * ${EVERY_MS};
    setTimeout(() => {
      window.__midi.play('keys', [n % 2 ? 0x80 : 0x90, 60, 100], at);
      if (n === ${NOTES - 1}) done(true);
    }, at + late[n % late.length] - performance.now());
  }
})`);

/** The sidebar's MIDI switch, as it reads while on or off. */
const midiSwitch = (page: Page, on: boolean): ReturnType<Page['locator']> =>
    page.locator(`button[title="${on ? 'Disable' : 'Enable'} MIDI Devices"]`);
const reads = (page: Page, on: boolean): Promise<boolean> => waitFor(async () => (await midiSwitch(page, on).count()) === 1, 10);

const launch = (url: string, transport: string, hash = ''): Promise<Client> =>
    launchClient(url, { mode: transport, hash, prepare: async (context) => { await context.addInitScript({ content: WEB_MIDI }); } });

async function open(url: string, transport: string): Promise<Client> {
    const client = await launch(url, transport);
    await (transport === 'webrtc' ? waitWrVideo(client.page) : waitWsVideo(client.page));
    await sidebarOpen(client.page);
    return client;
}

async function playedRound(host: Host, graph: Graph, res: Checks, transport: string): Promise<void> {
    const server = await host.start({
        label: transport, mode: transport,
        env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default', PIPEWIRE_RUNTIME_DIR: graph.dir },
    });
    const relay = transport === 'websockets' ? await CutRelay.start(RELAY_PORT, server.port) : null;
    const { browser, page } = await open(relay ? `http://127.0.0.1:${RELAY_PORT}` : server.url, transport);
    const asked = (): Promise<unknown> => inPage(page, 'window.__midi.asked');
    /** Whether a key's note begins, or ends, within ten seconds. */
    const hears = (key: string, on: boolean, from: number): Promise<boolean> =>
        waitFor(() => graph.notes(from).some((note) => note.key === key && note.on === on), 10, 0.1);
    try {
        const before = [await asked(), graph.inputs()];
        res.check('off, the browser is not asked and the session has no input', before[0] === 0 && graph.inputs().length === 0, before);
        await midiSwitch(page, false).click();
        res.check('switched on, the browser is asked once', (await reads(page, true)) && (await asked()) === 1, await asked());
        const all = Object.values(DEVICES).sort().join();
        res.check('and each of its inputs is one of the session', await waitFor(() => graph.inputs().join() === all, 10), graph.inputs());
        res.check('which other programs can link to', graph.listen(DEVICES.keys) && graph.listen(DEVICES.pads));

        // The link takes a moment to carry the first message.
        await waitFor(async () => { await play(page, 'keys', 0x90, 48, 100); return graph.notes().length > 0; }, 10);
        const run = graph.heard().length;
        await playUnevenly(page);
        await waitFor(() => graph.notes(run).length >= NOTES, 5);
        const heard = graph.notes(run);
        const gaps = heard.slice(1).map((note, i) => note.at - heard[i].at).slice(LATE_MS.length);
        const even = gaps.filter((gap) => Math.abs(gap - EVERY_MS) <= EVEN_MS).length;
        res.check('notes that reach the page unevenly are all heard, and evenly', heard.length === NOTES && even >= 0.8 * gaps.length,
            { heard: heard.length, even: `${even}/${gaps.length}`, widest: Math.max(...gaps).toFixed(1) });
        await play(page, 'keys', 0xf0, 0x7e, 0x7f, 0x06, 0x01, 0xf7);
        res.check('a SysEx is heard whole', await waitFor(() => graph.heard().includes(' 7e 7f 06 01 '), 5, 0.1), graph.heard().slice(-60));

        let from = graph.heard().length;
        await play(page, 'keys', 0x90, 72, 100);
        res.check('a key is held', await hears('C5', true, from));
        await page.reload({ waitUntil: 'load' });
        res.check('a page that goes lets go of it', await hears('C5', false, from), graph.notes(from));
        res.check('the page that comes asks by itself', await waitFor(() => taken(page, 'keys'), 30));
        await play(page, 'keys', 0x90, 74, 100);
        res.check('and plays the input that is still linked', (await hears('D5', true, from)) && graph.inputs().join() === all, graph.inputs());

        if (relay) {
            from = graph.heard().length;
            relay.cut({ serverSide: false });
            const back = await waitFor(async () => { await play(page, 'keys', 0x90, 76, 100); return graph.notes(from).some(({ key }) => key === 'E5'); }, 30);
            res.check('as does the page once its connection died and it has another', back && graph.inputs().join() === all, graph.inputs());
        }

        await sidebarOpen(page);
        await inPage(page, "window.__midi.unplug('pads')");
        res.check('a device that is unplugged takes its input with it', await waitFor(() => graph.inputs().join() === DEVICES.keys, 10), graph.inputs());
        await midiSwitch(page, true).click();
        res.check('switched off, the session has none', (await reads(page, false)) && (await waitFor(() => graph.inputs().length === 0, 10)), graph.inputs());
    } finally {
        await browser.close();
        await relay?.stop();
        await host.stop();
    }
}

/** A session with nowhere to publish an input. */
async function nowhereRound(host: Host, res: Checks, transport: string): Promise<void> {
    const name = 'where there is nowhere to publish an input, the switch goes off again';
    try {
        accessSync('/dev/snd/seq', constants.W_OK);
        res.skip(name, "the host has an ALSA sequencer, where the server's inputs are published too");
        return;
    } catch {
        // No sequencer: without a PipeWire daemon there is no place left.
    }
    const empty = mkdtempSync(join(tmpdir(), 'selkies-midi-'));
    const { url } = await host.start({
        label: `${transport}-nowhere`, mode: transport,
        env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default', PIPEWIRE_RUNTIME_DIR: empty },
    });
    const { browser, page } = await open(url, transport);
    try {
        await midiSwitch(page, false).click();
        const said = await host.saw(`MIDI input '${DEVICES.keys}' cannot be published`, 10);
        const off = (await reads(page, false)) && !(await taken(page, 'keys'));
        res.check(name, said && off && (await inPage(page, 'window.__midi.asked')) === 1, { said, off });
    } finally {
        await browser.close();
        await host.stop();
        rmSync(empty, { recursive: true, force: true });
    }
}

/** The pages of a session where the operator has the setting on. */
async function pagesRound(host: Host, res: Checks, transport: string): Promise<void> {
    const { url } = await host.start({
        label: `${transport}-pages`, mode: transport,
        env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_MIDI_ENABLED: 'true' },
    });
    const asked: Record<string, unknown> = {};
    for (const hash of ['', '#display2', '#shared']) {
        const { browser, page } = await launch(url, transport, hash);
        try {
            const told = await waitFor(async () => (await inPage(page, 'window.__midi.told')) === true, 30);
            asked[hash || 'primary'] = told ? await inPage(page, 'window.__midi.asked') : 'not told the settings';
        } finally {
            await browser.close();
        }
    }
    await host.stop();
    res.check("on by the operator's word, the primary display's page alone asks", JSON.stringify(Object.values(asked)) === '[1,0,0]', asked);
}

/** The token that names the others in secure mode. */
const MASTER = 'e2e-midi-master';

/** Secure mode, where the input is handed from one controller's token to another's. */
async function secureRound(host: Host, graph: Graph, res: Checks, transport: string): Promise<void> {
    const { url } = await host.start({
        label: `${transport}-secure`, mode: transport,
        env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_MIDI_ENABLED: 'true', SELKIES_MASTER_TOKEN: MASTER, PIPEWIRE_RUNTIME_DIR: graph.dir },
    });
    /** Hands the input to one of the two controllers. */
    const handTo = async (token: string): Promise<boolean> => (await fetch(`${url}/api/tokens`, {
        method: 'POST',
        headers: { 'Authorization': `Bearer ${MASTER}`, 'Content-Type': 'application/json' },
        body: JSON.stringify(Object.fromEntries(['one', 'two', 'watcher'].map((of) => [of, { role: of === 'watcher' ? 'viewer' : 'controller', slot: null, mk_control: of === token }]))),
    })).ok;
    res.check('the tokens are taken', await handTo('two'));
    const watcher = await launch(url, transport, '?token=watcher');
    try {
        const told = await waitFor(async () => (await inPage(watcher.page, 'window.__midi.told')) === true, 30);
        // Its role may come after the settings.
        await inPage(watcher.page, 'new Promise((done) => setTimeout(done, 1000))');
        const asked = await inPage(watcher.page, 'window.__midi.asked');
        res.check("a page whose token is a viewer's is not asked", told && asked === 0, { told, asked });
    } finally {
        await watcher.browser.close();
    }
    const { browser, page } = await launch(url, transport, '?token=one');
    try {
        await waitFor(() => taken(page, 'keys'), 30);
        await handTo('one');
        res.check('a page handed the input has its devices in the session', await waitFor(() => graph.inputs().length === 2, 10), graph.inputs());
        graph.listen(DEVICES.keys);
        // The link takes a moment to carry the first message.
        const linked = graph.heard().length;
        await waitFor(async () => { await play(page, 'keys', 0x90, 50, 100); return graph.notes(linked).length > 0; }, 10);
        const from = graph.heard().length;
        const hears = (on: boolean): Promise<boolean> => waitFor(() => graph.notes(from).some((note) => note.key === 'F5' && note.on === on), 5, 0.1);
        await play(page, 'keys', 0x90, 77, 100);
        const held = await hears(true);
        await handTo('two');
        res.check('and one it is taken from has no key down', held && (await hears(false)), graph.notes(from));
    } finally {
        await browser.close();
        await host.stop();
    }
}

for (const transport of ['websockets', 'webtransport', 'webrtc']) {
    test(transport, async () => {
        const res = new Checks(`midi-${transport}`);
        const host = new Host(suiteOf(import.meta.filename));
        const graph = new Graph();
        try {
            const why = await graph.start();
            if (why) res.skip('the inputs in the session', why);
            else await playedRound(host, graph, res, transport);
            await nowhereRound(host, res, transport);
            await pagesRound(host, res, transport);
            if (!why) await secureRound(host, graph, res, transport);
        } finally {
            graph.stop();
            await host.close();
        }
        res.finish();
    });
}
