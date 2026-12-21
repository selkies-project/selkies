/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A phone's motion through the on-screen touch gamepad's pad, as an SDL game
// reads it under the Input Interposer (tools/sdl_sensor_probe.c).
//
// A page whose pad is the touch gamepad's reports the device's motion; the
// slot it drives gets motion sensors beside its pad, which SDL pairs with the
// pad by their shared uniq: a game already running sees the pad unplugged and
// plugged back with an accelerometer and a gyroscope, one started later finds
// them at once, through a scan of /dev/input and through fake-udev alike, and
// both read the readings the page sent in SDL's units. A physical pad taking
// the slot takes the sensors away again. On each transport, in every engine;
// one without DeviceMotionEvent leaves the pad without motion.
import { spawn, spawnSync, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { cpSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { firefoxPersistentContext, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { REPO, sleep, suiteOf, WORKDIR } from '../lib/env.ts';
import { Host, runtimeDir } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const TOUCH_ID = 'Universal Touch Gamepad';
const XBOX_ID = 'Xbox Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)';
// What the page reports, and what SDL reads of it: m/s² and degrees a second
// in, m/s² and radians a second out.
const ACCEL = [0.5, 9.80665, -1.25];
const ROTATION = { alpha: 30, beta: 90, gamma: -45 };
const GYRO = [Math.PI / 2, -Math.PI / 4, Math.PI / 6];

const padInit = (id: string): string => `
window.__pad = {
  index: 0, id: ${JSON.stringify(id)}, mapping: "standard", connected: true, timestamp: 1,
  buttons: Array.from({length: 17}, () => ({pressed: false, touched: false, value: 0})), axes: [0, 0, 0, 0],
};
navigator.getGamepads = () => [window.__pad, null, null, null];
window.__connectPad = () => {
  const e = new Event('gamepadconnected');
  Object.defineProperty(e, 'gamepad', {value: window.__pad});
  window.dispatchEvent(e);
};
// WebKit has no DeviceMotionEvent constructor, only the createEvent() form.
window.__motion = () => {
  const gravity = {x: ${ACCEL[0]}, y: ${ACCEL[1]}, z: ${ACCEL[2]}}, rotation = ${JSON.stringify(ROTATION)};
  try {
    return new DeviceMotionEvent('devicemotion', {accelerationIncludingGravity: gravity, rotationRate: rotation, interval: 16});
  } catch {
    const e = document.createEvent('DeviceMotionEvent');
    e.initDeviceMotionEvent('devicemotion', false, false, null, gravity, rotation, 16);
    return e;
  }
};
window.__moving = () => typeof DeviceMotionEvent !== 'undefined' &&
  !!setInterval(() => window.dispatchEvent(window.__motion()), 16);
`;

interface Built { interposer: string; udev: string; probe: string }

/** The interposer and fake-udev, built into the work directory, and the probe. */
function build(): Built {
    const dir = join(WORKDIR, 'gamepad-motion-build');
    mkdirSync(dir, { recursive: true });
    const cc = (args: string[], what: string): void => {
        const ran = spawnSync('cc', args, { encoding: 'utf8', timeout: 180_000 });
        if (ran.status !== 0) throw new Error(`cc ${what}: ${(ran.stderr ?? '').slice(0, 300)}`);
    };
    const interposer = join(dir, 'selkies_input_interposer.so');
    cc(['-O2', '-shared', '-fPIC', '-o', interposer, join(REPO, 'addons', 'input-interposer', 'input_interposer.c'), '-ldl', '-pthread'], 'interposer');
    const udevDir = join(dir, 'fake-udev');
    cpSync(join(REPO, 'addons', 'fake-udev'), udevDir, { recursive: true, filter: (p) => !/\.(o|so[.\d]*)$/.test(p) });
    const make = spawnSync('make', ['-s', '-C', udevDir, 'CC=cc', 'libudev.so.1'], { encoding: 'utf8', timeout: 180_000 });
    if (make.status !== 0) throw new Error(`fake-udev: ${(make.stderr ?? '').slice(0, 300)}`);
    const probe = join(dir, 'sdl_sensor_probe');
    cc(['-O2', '-o', probe, join(REPO, 'tests', 'tools', 'sdl_sensor_probe.c'), '-ldl'], 'probe');
    return { interposer, udev: join(udevDir, 'libudev.so.1'), probe };
}

type Line = Record<string, unknown>;

const isLine = (value: unknown): value is Line => typeof value === 'object' && value !== null && !Array.isArray(value);

/** A running probe and the lines it has printed. */
class Probe {
    readonly lines: Line[] = [];
    private readonly proc: ChildProcessWithoutNullStreams;

    constructor(built: Built, runtime: string, udev: boolean) {
        const env: NodeJS.ProcessEnv = { ...process.env, SELKIES_JS_SOCKET_PATH: runtime,
            LD_PRELOAD: udev ? `${built.interposer}:${built.udev}` : built.interposer };
        if (udev) delete env.SDL_JOYSTICK_DISABLE_UDEV;
        else env.SDL_JOYSTICK_DISABLE_UDEV = '1';
        this.proc = spawn(built.probe, ['120'], { env, stdio: ['pipe', 'pipe', 'pipe'] });
        createInterface({ input: this.proc.stdout }).on('line', (line) => {
            try {
                const parsed: unknown = JSON.parse(line);
                if (isLine(parsed)) this.lines.push(parsed);
            } catch {
                // not one of its lines
            }
        });
    }

    /** The lines from `from` on of `kind`, waiting up to `timeoutS` for `enough` of them. */
    async wait(kind: string, from: number, enough: (got: Line[]) => boolean, timeoutS = 15): Promise<Line[]> {
        const got = (): Line[] => this.lines.slice(from).filter((l) => l.kind === kind);
        for (const until = Date.now() + timeoutS * 1000; !enough(got()) && Date.now() < until;) await sleep(100);
        return got();
    }

    close(): void {
        this.proc.kill();
    }
}

const near = (data: unknown, want: number[]): boolean =>
    Array.isArray(data) && data.length === 3 && data.every((v, i) => Math.abs(Number(v) - want[i]) < 0.01);

/** Whether the probe read the page's motion: accelerometer and gyroscope readings of what it sent. */
async function readsMotion(probe: Probe, from: number): Promise<[boolean, Line[]]> {
    const read = (got: Line[]): boolean =>
        got.some((l) => l.sensor === 'accel' && near(l.data, ACCEL)) && got.some((l) => l.sensor === 'gyro' && near(l.data, GYRO));
    const sensors = await probe.wait('sensor', from, read);
    return [read(sensors), sensors.slice(-2)];
}

interface Opened { close: () => Promise<void>; page: Page }

async function openPage(engine: Engine, url: string, mode: string, id: string): Promise<Opened> {
    const viewport = { width: 1280, height: 720 };
    let ctx: BrowserContext;
    let browser: Browser | null = null;
    if (engine === 'firefox') {
        ctx = await firefoxPersistentContext({ viewport });
    } else {
        browser = await launchBrowser(engine);
        ctx = await browser.newContext({ viewport });
    }
    await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` + padInit(id) });
    const page = await ctx.newPage();
    await page.goto(`${url}/`, { waitUntil: 'load' });
    if (!(await (mode === 'websockets' ? waitWsVideo(page, 40) : waitWrVideo(page, 60)))) throw new Error('no video');
    await sleep(1000);
    await within(page.evaluate('window.__connectPad()'));
    return { close: async () => { await (browser ?? ctx).close().catch(() => {}); }, page };
}

async function run(host: Host, mode: string, engine: Engine, built: Built, res: Checks): Promise<void> {
    const tag = `${engine} ${mode}`;
    const { url, pid } = await host.start({ label: `${engine}-${mode}`, mode });
    const runtime = runtimeDir(pid);
    const early = new Probe(built, runtime, false);
    let late: Probe | null = null;
    let opened: Opened | null = null;
    try {
        const first = await early.wait('added', 0, (got) => got.length > 0);
        res.check(`${tag}: a game finds the pad without motion while no client has any`,
            first.length > 0 && first[0].accel === false && first[0].gyro === false, first[0]);
        opened = await openPage(engine, url, mode, TOUCH_ID);
        const moving = await within(opened.page.evaluate('window.__moving()'));
        if (!moving) {
            await sleep(2000);
            res.check(`${tag}: an engine without DeviceMotionEvent leaves the pad without motion`,
                !early.lines.some((l) => l.kind === 'added' && l.accel === true), early.lines.slice(-3));
            return;
        }
        const mark = early.lines.length;
        const replugged = await early.wait('added', mark, (got) => got.some((l) => l.accel === true));
        res.check(`${tag}: the running game sees the pad plugged back with an accelerometer and a gyroscope`,
            early.lines.slice(mark).some((l) => l.kind === 'removed') && replugged.some((l) => l.accel === true && l.gyro === true),
            early.lines.slice(mark, mark + 3));
        const [reads, seen] = await readsMotion(early, mark);
        res.check(`${tag}: and reads the page's motion in SDL's units`, reads, seen);
        for (const udev of [false, true]) {
            late = new Probe(built, runtime, udev);
            const how = udev ? 'fake-udev' : 'a scan of /dev/input';
            const found = await late.wait('added', 0, (got) => got.length > 0);
            res.check(`${tag}: a game started later finds the sensors through ${how}`,
                found.some((l) => l.accel === true && l.gyro === true), found[0]);
            const [lateReads, lateSeen] = await readsMotion(late, 0);
            res.check(`${tag}: and reads the motion through ${how}`, lateReads, lateSeen);
            late.close();
            late = null;
        }
        await opened.close();
        const handed = early.lines.length;
        opened = await openPage(engine, url, mode, XBOX_ID);
        const back = await early.wait('added', handed, (got) => got.length > 0);
        res.check(`${tag}: a physical pad taking the slot takes the sensors away`,
            back.length > 0 && back.every((l) => l.accel === false && l.gyro === false), early.lines.slice(handed, handed + 3));
    } finally {
        early.close();
        late?.close();
        await opened?.close();
        await host.stop();
    }
}

for (const mode of ['websockets', 'webrtc']) {
    test(mode, async () => {
        const res = new Checks(`gamepad-motion-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const built = build();
            const check = spawnSync(built.probe, ['0'], { encoding: 'utf8', timeout: 10_000 });
            if (check.status === 3) {
                res.skip('no libSDL2 to load', check.stdout.trim());
            } else {
                for (const engine of ['chromium', 'firefox', 'webkit'] as const) await run(host, mode, engine, built, res);
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}
