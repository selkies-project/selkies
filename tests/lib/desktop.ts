/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The desktop side the suites drive through command-line tools: the sound
 * server's modules (`pactl`), the Wayland compositor's selection
 * (`wl-clipboard`), and the X display's window manager and windows
 * (`openbox`, `wmctrl`), and the session managers a suite runs over the
 * session (`Desktop`).
 * @module
 */

import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { existsSync, openSync, readFileSync, statSync, unlinkSync } from 'node:fs';
import { delimiter, join } from 'node:path';

import { sleep, WORKDIR } from './env.ts';
import { x11Managed } from './game.ts';

/**
 * Load a null sink named `name`. Nothing is loaded when a sink of that name
 * exists already: pactl would otherwise make a second one under the same
 * name. A sink left behind outlives the run that made it, so the id goes to
 * `pulseUnload` once finished.
 * @param name The sink's name.
 * @param options Further module arguments, `key=value` each.
 * @returns The module's id, or null when none was loaded.
 */
export function pulseNullSink(name: string, options: Record<string, string> = {}): string | null {
    const existing = spawnSync('pactl', ['list', 'short', 'sinks'], { encoding: 'utf8', timeout: 10_000 }).stdout ?? '';
    if (existing.split('\n').some((line) => line.split('\t')[1] === name)) return null;
    const args = [`sink_name=${name}`, ...Object.entries(options).map(([k, v]) => `${k}=${v}`)];
    const id = (spawnSync('pactl', ['load-module', 'module-null-sink', ...args], { encoding: 'utf8', timeout: 10_000 }).stdout ?? '').trim();
    return /^\d+$/.test(id) ? id : null;
}

/**
 * Play a tone into `sink`. The capture is gated on silence, so a check that
 * audio reaches a client has to give it something to hear. A browser on this
 * host plays what it receives back into the same sink, so once audio flows it
 * sustains itself after the tone is unloaded.
 * @param sink The sink.
 * @param frequency The tone, in Hz.
 * @returns The module's id, to unload; null without `pactl`.
 */
export function pulseSine(sink = 'output', frequency = 440): string | null {
    const run = spawnSync('pactl', ['load-module', 'module-sine', `sink=${sink}`, `frequency=${frequency}`], { encoding: 'utf8', timeout: 10_000 });
    const id = (run.stdout ?? '').trim();
    return /^\d+$/.test(id) ? id : null;
}

/**
 * Unload a module `pulseSine` loaded; nothing for null.
 * @param id The module.
 */
export function pulseUnload(id: string | null): void {
    if (id) spawnSync('pactl', ['unload-module', id], { stdio: 'ignore', timeout: 10_000 });
}

/**
 * The sound server's address: the one `PULSE_SERVER` names, else the one
 * `pactl info` reports.
 * @returns The address, or null without one.
 */
export function pulseServer(): string | null {
    if (process.env.PULSE_SERVER) return process.env.PULSE_SERVER;
    const info = spawnSync('pactl', ['info'], { encoding: 'utf8', timeout: 10_000 }).stdout ?? '';
    const line = info.split('\n').find((l) => l.startsWith('Server String:'));
    return line ? line.slice('Server String:'.length).trim() : null;
}

/**
 * The environment of a wl-clipboard call on `socket`, under the run's
 * runtime directory where the server's compositor listens.
 * @param socket The compositor's socket name.
 * @returns The environment.
 */
function wlEnv(socket: string): NodeJS.ProcessEnv {
    return { ...process.env, WAYLAND_DISPLAY: socket, XDG_RUNTIME_DIR: join(WORKDIR, 'run') };
}

/**
 * The compositor's selection text.
 * @param socket The compositor's socket name.
 * @param timeoutS How long `wl-paste` is given.
 * @returns The text; empty when there is none.
 * @throws {Error} When wl-clipboard is not installed.
 */
export function wlPaste(socket: string, timeoutS = 6): string {
    const run = spawnSync('wl-paste', ['-n'], { encoding: 'utf8', timeout: timeoutS * 1000, env: wlEnv(socket) });
    missing(run.error);
    return run.stdout ?? '';
}

/**
 * Fail on a tool that is not installed, rather than read its absence as an
 * empty clipboard.
 * @param error What starting the tool raised.
 * @throws {Error} When the tool is not on PATH.
 */
function missing(error: Error | undefined): void {
    if (error !== undefined && 'code' in error && error.code === 'ENOENT') {
        throw new Error(`${error.message}: the Wayland clipboard checks need wl-clipboard`);
    }
}

/**
 * Set the compositor's selection, with one retry: `wl-copy` can stall on
 * protocol dispatch while the compositor is under input load, and an attempt
 * still running at its limit is killed.
 * @param socket The compositor's socket name.
 * @param text The text.
 * @param timeoutS How long each attempt is given.
 * @returns Whether it took.
 * @throws {Error} When wl-clipboard is not installed.
 */
export async function wlCopy(socket: string, text: string, timeoutS = 10): Promise<boolean> {
    for (let attempt = 1; attempt <= 2; attempt++) {
        const run = spawnSync('wl-copy', [text], {
            timeout: timeoutS * 1000, killSignal: 'SIGKILL', env: wlEnv(socket), stdio: 'ignore',
        });
        missing(run.error);
        if (run.error === undefined || attempt === 2) return run.status === 0;
        await sleep(1000);
    }
    return false;
}

/**
 * The first executable named `name` on PATH.
 * @param name The program.
 * @returns Its path, or null.
 */
export function onPath(name: string): string | null {
    for (const dir of (process.env.PATH ?? '').split(delimiter)) {
        if (dir && existsSync(join(dir, name))) return join(dir, name);
    }
    return null;
}

/** The test X display, from `E2E_DISPLAY`. */
function testDisplay(): string {
    const display = process.env.E2E_DISPLAY;
    if (!display) throw new Error('E2E_DISPLAY is not set: point it at a throwaway X server for the suites to drive');
    return display;
}

/** A program the suite started, and whether it has exited. */
export interface Started {
    child: ChildProcess;
    /** @returns Its exit code or signal, null while it runs. */
    exited: () => number | string | null;
    /** End it, if it still runs. */
    stop: () => void;
}

/**
 * Start `argv` on the test X display, its output dropped.
 * @param argv The program and its arguments.
 * @returns The running program.
 */
export function startOnDisplay(argv: readonly string[]): Started {
    const [program, ...args] = argv;
    const child = spawn(program, args, { env: { ...process.env, DISPLAY: testDisplay() }, stdio: 'ignore' });
    let ended: number | string | null = null;
    child.on('exit', (code, signal) => { ended = signal ?? code ?? 0; });
    child.on('error', () => { ended = 'error'; });
    return { child, exited: () => ended, stop: () => { if (ended === null) child.kill('SIGTERM'); } };
}

/**
 * The geometry of the session's pcmanfm-qt desktop window on the test X
 * display, through `wmctrl`.
 * @returns `[x, y, w, h]`, or null when no such window runs.
 */
export function desktopWindow(): [number, number, number, number] | null {
    const listing = spawnSync('wmctrl', ['-l', '-G', '-x'], { encoding: 'utf8', env: { ...process.env, DISPLAY: testDisplay() } }).stdout ?? '';
    for (const line of listing.split('\n')) {
        const cols = line.split(/\s+/).filter(Boolean);
        if (cols.length >= 7 && cols[6].startsWith('pcmanfm-qt')) {
            const [x, y, w, h] = cols.slice(2, 6).map(Number);
            return [x, y, w, h];
        }
    }
    return null;
}

/** Whether a process has ended. */
const exited = (proc: ChildProcess): boolean => proc.exitCode !== null || proc.signalCode !== null;

/**
 * A session manager started the way the images run it: openbox or kwin_x11
 * on the X test display; labwc or kwin_wayland nested on the capture
 * compositor, sized to the stream, publishing the socket its own clients
 * connect to. A nested kwin_wayland opens its restricted globals (fake input,
 * screencast) to the server only under `KWIN_WAYLAND_NO_PERMISSION_CHECKS`,
 * as the KDE images run it.
 */
export class Desktop {
    readonly name: string;
    readonly wayland: boolean;
    proc: ChildProcess | null = null;
    socket: string | null = null;
    why = '';
    private readonly runtime: string;
    private readonly size: readonly [number, number];

    /**
     * @param name `openbox`, `kwin`, or `labwc`.
     * @param wayland Whether it is nested on the capture compositor rather than managing the X test display.
     * @param runtime The server's runtime directory, where the sockets are.
     * @param size The stream's size, which a nested compositor's output takes.
     */
    constructor(name: string, wayland: boolean, runtime: string, size: readonly [number, number]) {
        this.name = name;
        this.wayland = wayland;
        this.runtime = runtime;
        this.size = size;
    }

    private get binary(): string {
        return this.name === 'openbox' ? 'openbox' : this.name === 'kwin' ? (this.wayland ? 'kwin_wayland' : 'kwin_x11') : 'labwc';
    }

    private get logPath(): string {
        return join(WORKDIR, `${this.binary}.log`);
    }

    async start(capture: string): Promise<boolean> {
        if (!onPath(this.binary)) {
            this.why = `${this.binary} not installed`;
            return false;
        }
        if (this.name === 'kwin' && !onPath('dbus-run-session')) {
            this.why = 'dbus-run-session not installed';
            return false;
        }
        const log = openSync(this.logPath, 'w');
        const run = (cmd: string[], env: NodeJS.ProcessEnv): void => {
            this.proc = spawn(cmd[0], cmd.slice(1), { env, stdio: ['ignore', log, log], detached: true });
        };
        if (!this.wayland) {
            const display = process.env.E2E_DISPLAY ?? '';
            run(this.name === 'openbox' ? ['openbox', '--replace'] : ['dbus-run-session', '--', 'kwin_x11', '--replace'], { ...process.env, DISPLAY: display });
            return this.wait(() => x11Managed(display), `${this.binary} never took the display`);
        }
        if (!capture) {
            this.why = 'the capture compositor announced no socket';
            return false;
        }
        const env: NodeJS.ProcessEnv = { PATH: process.env.PATH ?? '', HOME: process.env.HOME ?? '', XDG_RUNTIME_DIR: this.runtime, WAYLAND_DISPLAY: capture };
        if (this.name === 'labwc') {
            // labwc picks its socket name; its startup command runs with that
            // name exported, so the command is what publishes it.
            const marker = join(WORKDIR, 'labwc-session-socket');
            if (existsSync(marker)) unlinkSync(marker);
            run(['labwc', '-s', `sh -c 'echo "$WAYLAND_DISPLAY" > ${marker}'`], { ...env, WLR_BACKENDS: 'wayland', WLR_WL_OUTPUTS: '1' });
            if (!(await this.wait(() => existsSync(marker) && statSync(marker).size > 0, 'labwc never published its socket'))) return false;
            this.socket = readFileSync(marker, 'utf8').trim();
        } else {
            this.socket = `wayland-kwin-${process.pid}`;
            // KWin hides its restricted globals (fake input, screencast) from
            // clients it did not start unless told not to; pixelflux reaches a
            // nested KWin only under this, as the KDE images run it.
            run(['dbus-run-session', '--', 'kwin_wayland', '--wayland-display', capture, '--socket', this.socket, '--width', String(this.size[0]), '--height', String(this.size[1]),
                '--no-lockscreen', '--no-global-shortcuts', '--no-kactivities'], { ...env, KWIN_WAYLAND_NO_PERMISSION_CHECKS: '1' });
            const path = join(this.runtime, this.socket);
            if (!(await this.wait(() => existsSync(path), 'kwin_wayland never opened its socket'))) return false;
        }
        // The nested compositor's own window has to map on the capture
        // compositor before the pointer can reach anything inside it.
        await sleep(2000);
        return true;
    }

    private async wait(ready: () => boolean, why: string, timeoutS = 20): Promise<boolean> {
        for (const until = Date.now() + timeoutS * 1000; Date.now() < until;) {
            if (ready()) return true;
            if (this.proc !== null && exited(this.proc)) {
                const tail = existsSync(this.logPath) ? readFileSync(this.logPath, 'utf8').trimEnd().split('\n').slice(-3).join('\n') : '';
                this.why = `${this.name} exited with ${this.proc.exitCode ?? this.proc.signalCode}: ${tail}`;
                return false;
            }
            await sleep(250);
        }
        this.why = why;
        return false;
    }

    /**
     * Ends the manager and everything it started: a KWin runs under
     * dbus-run-session, and ending only that would leave it holding the display
     * and its socket for the suites that follow.
     */
    async stop(): Promise<void> {
        const proc = this.proc;
        if (proc?.pid === undefined) return;
        for (const sig of ['SIGTERM', 'SIGKILL'] as const) {
            try {
                process.kill(-proc.pid, sig);
            } catch {
                return;
            }
            for (const until = Date.now() + 5000; Date.now() < until && !exited(proc);) await sleep(100);
            if (exited(proc)) return;
        }
    }
}
