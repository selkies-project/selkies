/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Host capture of a compositor without the wlroots protocols goes through
// xdg-desktop-portal.
//
// A KDE session offers neither screencopy nor the virtual keyboard and
// pointer protocols to ordinary clients, so SELKIES_WAYLAND_HOST_DISPLAY aimed
// at its socket has pixelflux open a RemoteDesktop portal session instead: the
// monitor's PipeWire stream carries the frames and the seat's input goes
// through the portal by keysym and stream coordinates. This suite runs a real
// KDE stack on a private bus -- `kwin_wayland --virtual`, PipeWire,
// xdg-desktop-portal, and its KDE backend -- starts the server against it over
// either transport, and checks the rung was taken, the stream negotiated, and
// that a browser's pointer moves, clicks, scrolls, and keys land on a client
// window inside KWin. Plasma 6.6's virtual backend streams its frames as GPU
// dmabufs; KWin 5's emits no output damage and streams none, and the frame
// check reports skipped there. The pointer lands where the page points: the
// browser sends the stream's pixels, which the injector takes into the
// compositor's logical space. The `scaled` block runs KWin's output at scale
// 2, where the stream's pixels are twice the logical size and an injector that
// skipped that step, or took it twice, lands twice or half as far.
//
// The `gnome` blocks run the same checks against headless Mutter, with a
// stand-in for GNOME's portal backend that forwards to Mutter's own API as
// GNOME's does (crates/selkies-suites' mutter-portal): `gnome` at scale 1,
// `gnome-scaled` at scale 2 over libei, and `gnome-notify` at scale 2 with the
// backend refusing EIS, where the client's logical point reaches Mutter as the
// stream's pixels. Mutter offers the cursor metadata at a fixed size, which
// the stream must accept for any sprite to arrive. `gnome-grow` has the
// backend offer virtual sources too, opens a second display, which grows on a
// virtual monitor of its own portal session, and toggles the cursor between
// painted and page-drawn: the session, and its monitor, must stay the one it
// opened, its cursor painted into the frames from the metadata meanwhile.
// `gnome-lone` runs Mutter with a second, smaller monitor and has the backend
// share that one alone, as a user does who picks one monitor of several in
// GNOME's dialog: the session's one display, which ranks at the first monitor,
// captures the shared one at its mode, and the pointer lands on that monitor.
// `gnome-late` answers that dialog only after `CONSENT_S`, past the wait for
// a host's mode: the capture must still end up at the shared monitor's.
// `restart` (KDE) and `gnome-restart` kill the session's PipeWire under the
// running capture and start it again, as a crash and its restart do: the
// session reopens, frames come again, and the pointer still reaches the client.
//
// `gnome-headless` runs Mutter as a headless GNOME Shell starts it, with no
// monitor and no portal backend: nothing would grant a portal session there,
// so host capture opens Mutter's own remote-desktop and screen-cast session
// on a virtual monitor. The page must show the session's client, and a key
// must reach it. `gnome-headless-clipboard`, over either transport, then
// crosses the clipboard both ways through that same session, which is all a
// Mutter with no Xwayland offers for it. `gnome-headless-clipboard-secret` has
// the client copy a password, marked as a password manager marks one, and take
// it back: Mutter then puts its own copy in place without the mark, and the
// password must never reach the browser.
//
// `gnome-headless-still` leaves a detailed picture standing in that session and
// loads the page again over it, then asks for a key frame: nothing changes on
// the host any more, and the picture must still come out of the blur each time.
//
// `gnome-headless-keys-fr`, `-de`, `-fr-us` and `-us` give that headless
// Mutter a French, German or US keymap and type symbols from a browser on a
// French, German or US keyboard: `^ ! ( @`, and on German the `` ` `` that has
// no key of its own there. The page has to send what a real Chromium on that
// keyboard sends (recorded with a real browser and physical keys), and the
// session's client has to read each key as the symbol the user typed, with no
// dead key the user did not press and no key lost after one. `kde-keys-fr` and
// `-de` type the same into KWin with that layout set.
//
// `gnome-clipboard`, over either transport, runs Mutter with its Xwayland.
// Mutter offers no data-control, so the clipboard goes through the selection
// that Xwayland mirrors: what the session's Wayland client copies must reach
// the browser, and what the browser copies must reach that client.
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { accessSync, constants, copyFileSync, existsSync, mkdirSync, mkdtempSync, openSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { onPath } from '../lib/desktop.ts';
import { sleep, suiteOf, WORKDIR } from '../lib/env.ts';
import { Host, suitesBin, type Observer } from '../lib/host.ts';
import { WlKeys, Xkb } from '../lib/keys.ts';
import { launchClient, newPage, type Client } from '../lib/page.ts';
import { near, PAINT, PAINT_ARGB, sampleAt, type Sample } from '../lib/picture.ts';
import { realConsole, waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const SIZE = [1280, 720] as const;
// The mode of `gnome-lone`'s second monitor, the one the portal shares.
const LONE = [1024, 768] as const;
// Seconds `gnome-late`'s user takes over the dialog.
const CONSENT_S = 12;
// What `gnome-clipboard` copies on either side.
const SESSION_COPY = 'copied in the session ✓';
const BROWSER_COPY = 'copied in the browser ✓';
// The password `gnome-headless-clipboard-secret` copies and takes back.
const SESSION_SECRET = 'hunter2 in the session';
// The box the page maps the pointer through, with the stream's size in
// pixels: the stream element once that has a size, else the input overlay (a
// WebRTC <video> has none before a frame).
const SINK_JS = `(() => {
  const canvas = document.getElementById('videoCanvas');
  const video = document.getElementById('stream');
  const px = (canvas && canvas.width > 0) ? [canvas.width, canvas.height]
             : (video && video.videoWidth > 0) ? [video.videoWidth, video.videoHeight] : null;
  for (const id of px ? ['videoCanvas', 'videoWorkerCanvas', 'videoStream', 'stream'] : ['overlayInput']) {
    const el = document.getElementById(id);
    const r = el && el.getBoundingClientRect ? el.getBoundingClientRect() : null;
    if (r && r.width > 0) return {x: r.left, y: r.top, cssW: r.width, cssH: r.height, px};
  }
  return null;
})()`;
// Record the pointer echoes the page receives, and ask for them as trackpad mode does.
const ECHO_ON_JS = `(() => {
  const input = window.webrtcInput;
  if (!input) return false;
  if (!window.__echoes) {
    window.__echoes = [];
    const draw = input.onPointerEcho.bind(input);
    input.onPointerEcho = (action) => { window.__echoes.push(action); return draw(action); };
  }
  input.send('_pointer_echo,1');
  return true;
})()`;
const ECHO_LAST_JS = '(window.__echoes || []).slice(-1)[0] || null';

type Pt = [number, number];
const r = (v: unknown): string => JSON.stringify(v);
const tail = (path: string, n: number): string => {
    try {
        return readFileSync(path, 'utf8').trimEnd().split('\n').slice(-n).join('\n');
    } catch {
        return '';
    }
};
const textTail = (text: string, n: number): string => text.trimEnd().split('\n').slice(-n).join('\n');

/**
 * The executable behind a D-Bus service name, from its activation file, the
 * way the bus itself finds it; '' when no data directory carries the file.
 */
function serviceExec(name: string): string {
    for (const base of (process.env.XDG_DATA_DIRS ?? '/usr/local/share:/usr/share').split(':')) {
        try {
            const line = readFileSync(join(base, 'dbus-1', 'services', `${name}.service`), 'utf8').split('\n').find((l) => l.startsWith('Exec='));
            if (line) return line.slice(5).trim().split(/\s+/)[0];
        } catch {
            // not in this directory
        }
    }
    return '';
}

/**
 * A desktop's compositor, PipeWire, and xdg-desktop-portal on a private
 * session bus and runtime dir, the way the desktop's session exposes them;
 * `socketPath` is the compositor's socket. A compositor's output is SIZE in
 * logical pixels at the rig's scale, so its mode is SIZE times the scale.
 */
abstract class PortalRig {
    abstract readonly name: string;
    // The processes whose logs the suite runner keeps, by the name each was spawned under.
    abstract readonly logs: readonly string[];
    // A short path: the compositor's, PipeWire's, and the bus's sockets all live under it.
    readonly root = mkdtempSync(join(tmpdir(), 'pf-portal-'));
    readonly runtime = join(this.root, 'rt');
    readonly socketName: string;
    readonly socketPath: string;
    readonly scale: number;
    // The mode of the monitor the portal shares, and the output, in announcement order, it is.
    readonly mode: Pt;
    readonly output: number;
    readonly env: Record<string, string>;
    readonly portal = serviceExec('org.freedesktop.portal.Desktop');
    bus = '';
    private busPid = 0;
    private readonly procs: ChildProcess[] = [];
    private readonly extraLogs: string[] = [];
    private pipewire: ChildProcess | null = null;
    private wireplumber: ChildProcess | null = null;

    constructor(socketName: string, scale: number, env: Record<string, string>, shared: { mode: Pt; output: number } | null = null) {
        mkdirSync(this.runtime, { mode: 0o700 });
        this.socketName = socketName;
        this.socketPath = join(this.runtime, socketName);
        this.scale = scale;
        this.mode = shared?.mode ?? [SIZE[0] * scale, SIZE[1] * scale];
        this.output = shared?.output ?? 0;
        this.env = {
            PATH: process.env.PATH ?? '', HOME: homedir(), XDG_RUNTIME_DIR: this.runtime, WAYLAND_DISPLAY: socketName,
            XDG_SESSION_TYPE: 'wayland', XDG_CONFIG_HOME: join(this.root, 'config'), ...env,
        };
        mkdirSync(this.env.XDG_CONFIG_HOME);
    }

    abstract start(): Promise<string>;

    log(name: string): string {
        return join(this.root, `${name}.log`);
    }

    protected spawnLogged(cmd: readonly string[], name: string, extra: Record<string, string> = {}): ChildProcess {
        const out = openSync(this.log(name), 'w');
        const proc = spawn(cmd[0], cmd.slice(1), { env: { ...this.env, ...extra }, stdio: ['ignore', out, out], detached: true });
        this.procs.push(proc);
        return proc;
    }

    /** Check for the stack's binaries, then start the bus, PipeWire, and WirePlumber; why it could not, or ''. A rig that starts xdg-desktop-portal checks for it itself. */
    protected async startBus(binaries: readonly string[]): Promise<string> {
        for (const binary of ['dbus-daemon', 'pipewire', 'wireplumber', ...binaries]) if (!onPath(binary)) return `${binary} not installed`;
        const printed = spawnSync('dbus-daemon', ['--session', '--print-address=1', '--print-pid=1', '--fork', '--address', `unix:path=${this.root}/bus`], { env: this.env, encoding: 'utf8' }).stdout ?? '';
        const words = printed.split(/\s+/).filter(Boolean);
        this.bus = words.find((w) => w.includes('=')) ?? '';
        this.busPid = Number(words.find((w) => /^\d+$/.test(w)) ?? 0);
        if (!this.bus) return 'dbus-daemon printed no address';
        this.env.DBUS_SESSION_BUS_ADDRESS = this.bus;
        this.pipewire = this.spawnLogged(['pipewire'], 'pipewire');
        await sleep(500);
        this.wireplumber = this.spawnLogged(['wireplumber'], 'wireplumber');
        return '';
    }

    /** Kill the session's PipeWire and WirePlumber, as a crash does, and start them again. */
    async restartPipeWire(): Promise<void> {
        for (const proc of [this.wireplumber, this.pipewire]) {
            try {
                if (proc?.pid !== undefined) process.kill(-proc.pid, 'SIGKILL');
            } catch {
                // already gone
            }
        }
        await sleep(1000);
        this.extraLogs.push('pipewire-restarted', 'wireplumber-restarted');
        this.pipewire = this.spawnLogged(['pipewire'], 'pipewire-restarted');
        await sleep(500);
        this.wireplumber = this.spawnLogged(['wireplumber'], 'wireplumber-restarted');
    }

    /**
     * Whether `name` has an owner on the rig's bus, within `timeoutS`.
     * @param name A bus name.
     * @param timeoutS How long to wait.
     * @returns True once it has.
     */
    async owned(name: string, timeoutS: number): Promise<boolean> {
        for (const until = Date.now() + timeoutS * 1000; Date.now() < until; await sleep(200)) {
            const q = spawnSync('gdbus', ['call', '--session', '--dest', 'org.freedesktop.DBus', '--object-path', '/org/freedesktop/DBus', '--method', 'org.freedesktop.DBus.NameHasOwner', name], { env: this.env, encoding: 'utf8', timeout: 5000 });
            if ((q.stdout ?? '').includes('true')) return true;
        }
        return false;
    }

    protected async waitSocket(): Promise<string> {
        for (const until = Date.now() + 20_000; !existsSync(this.socketPath);) {
            if (Date.now() > until) return `${this.name} never opened its socket: ${tail(this.log(this.logs[0]), 3)}`;
            await sleep(200);
        }
        return '';
    }

    async stop(): Promise<void> {
        for (const proc of [...this.procs].reverse()) {
            try {
                if (proc.pid !== undefined) process.kill(-proc.pid, 'SIGTERM');
            } catch {
                // already gone
            }
        }
        await sleep(1000);
        for (const proc of this.procs) {
            try {
                if (proc.pid !== undefined) process.kill(-proc.pid, 'SIGKILL');
            } catch {
                // already gone
            }
        }
        if (this.busPid) {
            try {
                process.kill(this.busPid, 'SIGTERM');
            } catch {
                // already gone
            }
        }
        // The stack's logs go where the suite runner keeps a suite's record.
        for (const name of [...this.logs, ...this.extraLogs]) {
            try {
                copyFileSync(this.log(name), join(WORKDIR, `portal-${name}.log`));
            } catch {
                // never written
            }
        }
        // Best effort, as the stack's teardown is: a portal's FUSE mount under the
        // root can refuse its files while its daemon is still going away.
        try {
            rmSync(this.root, { recursive: true, force: true });
        } catch (e) {
            process.stdout.write(`note: the portal rig's ${this.root} is left behind: ${String(e)}\n`);
        }
    }
}

/**
 * kwin_wayland (virtual backend) and the KDE portal backend.
 *
 * KWin runs with KWIN_WAYLAND_NO_PERMISSION_CHECKS, as the KDE image sets
 * it: KWin 6 grants its restricted globals, the screencast one among them, by
 * the desktop file of the client's executable, which it does not resolve in
 * this bare session, and the backend then refuses every session request. KDE
 * 6's backend also asks before a remote-desktop session starts unless the
 * permission store's `kde-authorized` table grants the app `remote-desktop`,
 * so the rig grants it to a host app, whose id is empty, as a deployment does
 * ahead of time.
 *
 * KWin's virtual output takes its mode from --width and --height times
 * --scale. KWin 5 takes the output's scale from --scale as well; KWin 6 takes
 * it from the kwinoutputconfig.json it keeps, else picks its own (1 here), so
 * the rig also writes one into a configuration directory of its own.
 */
class KdeRig extends PortalRig {
    readonly name = 'KWin';
    readonly logs = ['kwin', 'pipewire', 'wireplumber', 'portal-kde', 'portal'];
    private readonly portalKde = serviceExec('org.freedesktop.impl.portal.desktop.kde');

    /** `layout`, where given, is the desktop's keyboard layout, as its settings keep it. */
    constructor(scale = 1, layout = '') {
        super('wayland-portal', scale, { XDG_CURRENT_DESKTOP: 'KDE', QT_QPA_PLATFORM: 'wayland' });
        writeFileSync(join(this.env.XDG_CONFIG_HOME, 'kwinoutputconfig.json'), r([
            { name: 'outputs', data: [{ connectorName: 'Virtual-0', scale, mode: { width: this.mode[0], height: this.mode[1], refreshRate: 60000 } }] },
            { name: 'setups', data: [{ lidClosed: false, outputs: [{ enabled: true, outputIndex: 0, position: { x: 0, y: 0 }, priority: 0 }] }] },
        ]));
        if (layout) writeFileSync(join(this.env.XDG_CONFIG_HOME, 'kxkbrc'), `[Layout]\nUse=true\nLayoutList=${layout}\nModel=pc105\n`);
    }

    async start(): Promise<string> {
        if (!this.portalKde || !existsSync(this.portalKde)) return 'xdg-desktop-portal-kde not installed';
        if (!this.portal || !existsSync(this.portal)) return 'xdg-desktop-portal not installed';
        let why = await this.startBus(['kwin_wayland', 'gdbus']);
        if (why) return why;
        // KWin runs from a copy: distributions give kwin_wayland CAP_SYS_NICE
        // as a file capability, which a container whose bounding set lacks it
        // cannot exec, and the rig needs none (a copy leaves the capability's
        // attribute behind). The copy keeps the name, which KWin's platform
        // plugin requires of the executable.
        const kwin = join(this.root, 'kwin_wayland');
        copyFileSync(onPath('kwin_wayland') ?? 'kwin_wayland', kwin);
        this.spawnLogged([kwin, '--virtual', '--width', String(SIZE[0]), '--height', String(SIZE[1]), '--scale', String(this.scale), '--no-lockscreen', '--no-global-shortcuts', '--no-kactivities', '--socket', this.socketName],
            'kwin', { KWIN_WAYLAND_NO_PERMISSION_CHECKS: '1',
                // KWin 6's Qt would register with the host portal as it starts,
                // which has the bus start the portal and a KDE backend before
                // KWin is up: that backend holds the name the rig's own needs
                // and refuses every session.
                QT_NO_XDG_DESKTOP_PORTAL: '1' });
        why = await this.waitSocket();
        if (why) return why;
        await sleep(1000);
        // KWin casts the screen through its screencast plugin, and only while
        // it composites with OpenGL: KWin 5 does on Mesa's surfaceless
        // platform, KWin 6 on a render node alone, which a host without a GPU
        // gets from the vgem module.
        let plugins: string;
        let compositing: string;
        for (const until = Date.now() + 10_000; ;) {
            plugins = this.kwinProperty('/Plugins', 'org.kde.KWin.Plugins', 'LoadedPlugins');
            compositing = this.kwinProperty('/Compositor', 'org.kde.kwin.Compositing', 'compositingType');
            if ((plugins && compositing && !compositing.includes("'none'")) || Date.now() > until) break;
            await sleep(500);
        }
        if (!plugins.includes("screencast'")) return "KWin loaded no screencast plugin (Debian and Ubuntu ship KWin 6's in kwin-common)";
        if (!compositing.includes('gl')) {
            const kind = compositing.replace(/^[(<>,')]+|[(<>,')]+$/g, '') || 'nothing';
            return `KWin composites with ${kind} and casts the screen only with OpenGL, which needs a render node (the vgem module gives one)`;
        }
        this.spawnLogged([this.portalKde], 'portal-kde', { KDE_FULL_SESSION: 'true' });
        this.spawnLogged([this.portal, '-r'], 'portal');
        await sleep(2000);
        const grant = spawnSync('gdbus', ['call', '--session', '--dest', 'org.freedesktop.impl.portal.PermissionStore', '--object-path', '/org/freedesktop/impl/portal/PermissionStore',
            '--method', 'org.freedesktop.impl.portal.PermissionStore.SetPermission', 'kde-authorized', 'true', 'remote-desktop', '', "['yes']"], { env: this.env, encoding: 'utf8', timeout: 15_000 });
        if (grant.status !== 0) return `the permission store took no remote-desktop grant: ${(grant.stderr ?? '').trim()}`;
        return '';
    }

    /** A property KWin publishes on the rig's bus, as gdbus prints it; '' when none answers. */
    private kwinProperty(path: string, iface: string, name: string): string {
        const q = spawnSync('gdbus', ['call', '--session', '--dest', 'org.kde.KWin', '--object-path', path, '--method', 'org.freedesktop.DBus.Properties.Get', iface, name], { env: this.env, encoding: 'utf8', timeout: 10_000 });
        return q.status === 0 ? (q.stdout ?? '').trim() : '';
    }
}

/**
 * Headless Mutter, with the crate's mutter-portal as the portal's
 * RemoteDesktop and ScreenCast backend. GNOME's own backend asks through a
 * dialog that nothing answers headless; the stand-in grants every session and
 * forwards it to Mutter's D-Bus API as GNOME's does, but converts an absolute
 * position from the stream's logical size to the pixels Mutter reads it in,
 * which GNOME's does not. `eis=false` has it refuse ConnectToEIS, which leaves
 * the client on the Notify methods.
 *
 * Mutter's virtual monitor takes the mode; the stand-in then sets the scale,
 * under `scale-monitor-framebuffer`, the layout GNOME sessions run scaled
 * with. `monitor=false` starts Mutter with no monitor and no portal at all,
 * as a headless GNOME Shell comes up. E2E_MUTTER names another mutter
 * executable.
 */
class GnomeRig extends PortalRig {
    readonly name = 'Mutter';
    readonly logs = ['mutter', 'pipewire', 'wireplumber', 'portal-gnome', 'portal'];
    version: [number, number] = [0, 0];
    private readonly eis: boolean;
    private readonly grow: boolean;
    private readonly lone: boolean;
    private readonly late: boolean;
    private readonly monitor: boolean;
    private readonly xwayland: boolean;
    private readonly mutter: string;

    constructor(scale = 1, eis = true, grow = false, lone = false, monitor = true, late = false, xwayland = false) {
        super('wayland-gnome', scale, { XDG_CURRENT_DESKTOP: 'GNOME', GSETTINGS_BACKEND: 'keyfile' }, lone ? { mode: [LONE[0], LONE[1]], output: 1 } : null);
        this.eis = eis;
        this.grow = grow;
        this.lone = lone;
        this.late = late;
        this.monitor = monitor;
        this.xwayland = xwayland;
        const mutter = resolve(process.env.E2E_MUTTER || onPath('mutter') || '/nonexistent');
        let runnable: boolean;
        try {
            accessSync(mutter, constants.X_OK);
            runnable = statSync(mutter).isFile();
        } catch {
            runnable = false;
        }
        this.mutter = runnable ? mutter : '';
        // The portal takes its backends, and with this set its portals.conf
        // too, from this directory alone.
        this.env.XDG_DESKTOP_PORTAL_DIR = join(this.root, 'portals');
        const files: Record<string, string> = {
            [join(this.env.XDG_CONFIG_HOME, 'glib-2.0', 'settings', 'keyfile')]: "[org/gnome/mutter]\nexperimental-features=['scale-monitor-framebuffer']\n",
            [join(this.env.XDG_DESKTOP_PORTAL_DIR, 'portals.conf')]: '[preferred]\ndefault=mutter_test\n',
            [join(this.env.XDG_DESKTOP_PORTAL_DIR, 'mutter_test.portal')]: '[portal]\nDBusName=org.freedesktop.impl.portal.desktop.mutter_test\nInterfaces=org.freedesktop.impl.portal.RemoteDesktop;org.freedesktop.impl.portal.ScreenCast;\n',
        };
        for (const [path, text] of Object.entries(files)) {
            mkdirSync(dirname(path), { recursive: true });
            writeFileSync(path, text);
        }
    }

    /**
     * Give the seat the keymap of `layout` (fr, de) instead of us. Mutter
     * builds its seat's keymap as layout "us" and reads no input source (GNOME
     * Shell's keyboard manager does), but it looks for XKB files under
     * $XDG_CONFIG_HOME/xkb before the system's, so a `symbols/us` there that
     * includes the layout's own makes "us" that layout.
     */
    useLayout(layout: string): void {
        const path = join(this.env.XDG_CONFIG_HOME, 'xkb', 'symbols', 'us');
        mkdirSync(dirname(path), { recursive: true });
        writeFileSync(path, `default partial alphanumeric_keys\nxkb_symbols "basic" {\n    include "${layout}"\n};\n`);
    }

    async start(): Promise<string> {
        if (!this.mutter) return 'mutter not installed';
        if (this.monitor && (!this.portal || !existsSync(this.portal))) return 'xdg-desktop-portal not installed';
        const printed = spawnSync(this.mutter, ['--version'], { encoding: 'utf8' }).stdout ?? '';
        const found = /(\d+)\.(\d+)/.exec(printed);
        this.version = found ? [Number(found[1]), Number(found[2])] : [0, 0];
        let why = await this.startBus(this.monitor ? [] : ['gdbus']);
        if (why) return why;
        // `lone` adds Meta-1 beside the first monitor, Meta-0, and shares it alone; with no monitor, none.
        const monitors = this.lone ? [`${SIZE[0]}x${SIZE[1]}`, `${LONE[0]}x${LONE[1]}`] : this.monitor ? [`${this.mode[0]}x${this.mode[1]}`] : [];
        this.spawnLogged([this.mutter, '--wayland', ...(this.xwayland ? [] : ['--no-x11']), '--headless', '--wayland-display', this.socketName, ...monitors.flatMap((m) => ['--virtual-monitor', m])], 'mutter');
        why = await this.waitSocket();
        if (why) return why;
        if (!this.monitor) {
            for (const name of ['org.gnome.Mutter.RemoteDesktop', 'org.gnome.Mutter.ScreenCast']) {
                if (!(await this.owned(name, 20))) return `Mutter never took ${name}: ${tail(this.log('mutter'), 3)}`;
            }
            return '';
        }
        this.spawnLogged([suitesBin('mutter-portal'), ...(this.eis ? [] : ['--no-eis']), ...(this.scale !== 1 ? ['--scale', String(this.scale)] : []), ...(this.grow ? ['--virtual'] : []), ...(this.lone ? ['--monitor', 'Meta-1'] : []), ...(this.late ? ['--consent', String(CONSENT_S)] : [])], 'portal-gnome');
        // Up to the backend's own wait for Mutter's bus names, and some.
        for (const until = Date.now() + 40_000; !readFileSync(this.log('portal-gnome'), 'utf8').includes('ready');) {
            if (Date.now() > until) return `the Mutter portal backend never came up: ${tail(this.log('portal-gnome'), 3)}`;
            await sleep(200);
        }
        this.spawnLogged([this.portal, '-r'], 'portal');
        await sleep(2000);
        return '';
    }
}

/**
 * The clipboard both ways between a session's client that copies at its first
 * press and the browser: a click has the client copy, which must reach the
 * browser, and what the browser copies must reach the client on a paste.
 */
async function crossClipboard(page: Page, obs: Observer, res: Checks): Promise<void> {
    // The pointer first, then the press: the client gets the pointer once the motion is handled.
    await page.mouse.move(640, 360);
    await sleep(300);
    await page.mouse.click(640, 360);
    res.check("the session's client copies on a click", (await obs.wait('copied', 8)) !== null, (await obs.lines()).slice(-4));
    let landed: unknown = null;
    for (const until = Date.now() + 10_000; Date.now() < until && landed !== SESSION_COPY; await sleep(250)) {
        landed = await within(page.evaluate(() => navigator.clipboard.readText().catch((e: unknown) => `read failed: ${e instanceof Error ? e.name : String(e)}`)));
    }
    res.check("the session's copy reaches the browser", landed === SESSION_COPY, landed);
    await within(page.evaluate((t) => navigator.clipboard.writeText(t), BROWSER_COPY));
    await page.keyboard.press('Control+v');
    res.check("the browser's copy reaches the session's client", (await obs.wait('selection', 10, { text: BROWSER_COPY })) !== null, (await obs.lines()).filter((l) => l.kind === 'selection'));
}

/**
 * A session's client copies a password at its first press and takes it back
 * once Mutter's clipboard manager has fetched it. Mutter's copy, which takes
 * its place without the mark, must reach the client and never the browser.
 */
async function keepSecret(page: Page, obs: Observer, res: Checks): Promise<void> {
    await page.mouse.move(640, 360);
    await sleep(300);
    await page.mouse.click(640, 360);
    res.check("the session's client copies a password on a click", (await obs.wait('copied', 8)) !== null, (await obs.lines()).slice(-4));
    res.check('the client takes the password back once it was fetched', (await obs.wait('dropped', 8)) !== null, (await obs.lines()).slice(-4));
    res.check("Mutter's copy of the password takes its place", (await obs.wait('selection', 10, { text: SESSION_SECRET })) !== null, (await obs.lines()).filter((l) => l.kind === 'selection'));
    let seen: unknown = null;
    for (const until = Date.now() + 6_000; Date.now() < until && seen !== SESSION_SECRET; await sleep(250)) {
        seen = await within(page.evaluate(() => navigator.clipboard.readText().catch((e: unknown) => `read failed: ${e instanceof Error ? e.name : String(e)}`)));
    }
    res.check('the password never reaches the browser', seen !== SESSION_SECRET, seen);
}

/**
 * Mutter with its Xwayland and no data-control: the clipboard crosses both
 * ways between the session's Wayland client and the browser.
 */
async function runClipboard(host: Host, res: Checks, mode: string): Promise<void> {
    const rig = new GnomeRig(1, true, false, false, true, false, true);
    const why = await rig.start();
    if (why) {
        await rig.stop();
        res.skip('the suite', `${rig.name} stack unavailable: ${why}`);
        return;
    }
    let obs: Observer | null = null;
    try {
        // Mutter names its Xwayland's display in its log and keeps that display's
        // authority in the runtime directory. A GNOME session exports both, and
        // the server shares its runtime directory, where it finds the host.
        const display = /public X11 display (:\d+)/.exec(readFileSync(rig.log('mutter'), 'utf8'))?.[1] ?? '';
        const authority = readdirSync(rig.runtime).find((f) => f.startsWith('.mutter-Xwaylandauth.'));
        if (!onPath('Xwayland') || display === '' || authority === undefined) {
            res.skip('the suite', `${rig.name} has no Xwayland: ${tail(rig.log('mutter'), 3)}`);
            return;
        }
        obs = await host.observe(rig.socketPath, { XDG_RUNTIME_DIR: rig.runtime, WLOBS_FILL: PAINT_ARGB, WLOBS_CURSOR: '24x1', WLOBS_COPY: SESSION_COPY });
        res.check(`the session's client maps inside ${rig.name}`, await obs.ready(15), tail(rig.log('mutter'), 3));
        const { url } = await host.start({ label: res.block, mode, wayland: true, env: { SELKIES_WAYLAND_HOST_DISPLAY: rig.socketPath, DBUS_SESSION_BUS_ADDRESS: rig.bus, XDG_CURRENT_DESKTOP: rig.env.XDG_CURRENT_DESKTOP, XDG_RUNTIME_DIR: rig.runtime, DISPLAY: display, XAUTHORITY: join(rig.runtime, authority) } });
        const client = await launchClient(url, { mode });
        const { page } = client;
        const log = (): Promise<string> => host.log();
        try {
            res.check('the portal session opens', await host.saw('portal session open: 1 stream(s), devices keyboard pointer', 60), textTail(await log(), 8));
            res.check('video reaches the browser', Boolean(mode === 'websockets' ? await waitWsVideo(page, 30) : await waitWrVideo(page, 30)), '');
            res.check("the clipboard goes through the host's Xwayland", await host.saw('host Xwayland clipboard bridge', 20), textTail(await log(), 8));
            await crossClipboard(page, obs, res);
            const real = realConsole(client.consoleErrors, client.notFound);
            res.check('no browser console errors', real.errors.length === 0 && real.notFound.length === 0, [...real.errors, ...real.notFound].slice(0, 3));
        } finally {
            await client.browser.close();
        }
    } finally {
        await obs?.release();
        await host.stop();
        await rig.stop();
    }
}

interface Sink {
    x: number;
    y: number;
    cssW: number;
    cssH: number;
    px: Pt | null;
}

async function sinkOf(page: Page): Promise<Sink | null> {
    const got = await within(page.evaluate(SINK_JS));
    if (got === null || typeof got !== 'object') return null;
    const px: unknown = Reflect.get(got, 'px');
    return {
        x: Number(Reflect.get(got, 'x')), y: Number(Reflect.get(got, 'y')), cssW: Number(Reflect.get(got, 'cssW')), cssH: Number(Reflect.get(got, 'cssH')),
        px: Array.isArray(px) && px.length === 2 ? [Number(px[0]), Number(px[1])] : null,
    };
}

/**
 * Move the page's pointer to (x, y); where the session's client saw it last,
 * where it should have: the stream pixel the page point shows, in the
 * output's `logical` size, and that point in the stream's own pixels, where
 * the server's pointer echo should put it. The page maps by the stream's size
 * once it has one, so that has to be the host's `mode` first.
 */
async function landing(page: Page, obs: Observer, x: number, y: number, logical: Pt, mode: Pt): Promise<[Pt | null, Pt | null, Pt | null]> {
    let sink = await sinkOf(page);
    for (const until = Date.now() + 10_000; sink?.px && r(sink.px) !== r(mode) && Date.now() < until;) {
        await sleep(200);
        sink = await sinkOf(page);
    }
    const mark = (await obs.lines()).length;
    await page.mouse.move(x, y);
    await sleep(600);
    const seen = (await obs.lines(mark)).filter((l) => l.kind === 'ptr_motion' || l.kind === 'ptr_enter');
    const last = seen.at(-1);
    const got: Pt | null = last ? [Math.round(Number(last.x)), Math.round(Number(last.y))] : null;
    if (!sink) return [got, null, null];
    const want: Pt = [Math.round((x - sink.x) / sink.cssW * logical[0]), Math.round((y - sink.y) / sink.cssH * logical[1])];
    const px = sink.px ?? mode;
    const at: Pt = [Math.round((x - sink.x) / sink.cssW * px[0]), Math.round((y - sink.y) / sink.cssH * px[1])];
    return [got, want, at];
}

// A grown display's portal session: capture alone, no devices.
const GROWN_OPEN = /portal session open: 1 stream\(s\), devices , cursor (\w+)/g;
const nativeCursorJs = (on: boolean): string =>
    `(() => { const input = window.webrtcInput; if (!input) return false; input.send('SET_NATIVE_CURSOR_RENDERING,${on ? 1 : 0}'); return true; })()`;

/**
 * Open a second display, which grows on a portal virtual monitor (host output
 * 1), and toggle the cursor between painted and page-drawn: the grown
 * display's session asks for the cursor metadata whatever the page wants, so
 * the toggle paints the cursor into its frames and back without reopening the
 * session, which would remove its virtual monitor and make another.
 */
async function growAndToggle(host: Host, res: Checks, rig: PortalRig, client: Client, url: string, mode: string): Promise<void> {
    const log = (): Promise<string> => host.log();
    const opens = async (): Promise<string[]> => [...(await log()).matchAll(GROWN_OPEN)].map((m) => m[1]);
    const records = (): number => (readFileSync(rig.log('portal-gnome'), 'utf8').match(/: virtual monitor cursor mode/g) ?? []).length;
    res.check('one more display can grow on a portal virtual monitor', await host.saw('one more display can grow on a portal virtual monitor', 10), textTail(await log(), 8));
    const second = await newPage(client.context, url, { mode, hash: '#display2-right' });
    try {
        for (const until = Date.now() + 60_000; (await opens()).length === 0 && Date.now() < until;) await sleep(500);
        const before = await opens();
        res.check("the second display's session opens on a virtual monitor with the cursor metadata", r(before) === r(['metadata']) && records() === 1, `${r(before)}, ${records()} virtual record(s)`);
        res.check('the grown display streams', await host.saw('output 1: first portal frame', 30), textTail(await log(), 8));
        res.check('the page asks for the cursor painted', (await within(client.page.evaluate(nativeCursorJs(true)))) === true, '');
        res.check("the grown display's cursor is painted into its frames", await host.saw("output 1: the host's cursor is painted into the frames", 20), textTail(await log(), 8));
        await sleep(2000);
        res.check('the page asks to draw the cursor again', (await within(client.page.evaluate(nativeCursorJs(false)))) === true, '');
        res.check('the page draws the grown display\'s cursor again', await host.saw("output 1: the host's cursor is drawn by the page", 20), textTail(await log(), 8));
        await sleep(2000);
        const after = await opens();
        res.check('the cursor toggle keeps the grown session and its virtual monitor', r(after) === r(before) && records() === 1 && !(await log()).includes('virtual monitor session failed'), `${r(after)}, ${records()} virtual record(s)`);
    } finally {
        await second.close();
    }
}

const close2 = (a: Pt | null, b: Pt | null): boolean => a !== null && b !== null && Math.abs(a[0] - b[0]) <= 2 && Math.abs(a[1] - b[1]) <= 2;

/**
 * Kill the session's PipeWire under the running capture and start it again:
 * the portal session reopens, its stream delivers frames again, and the
 * pointer reaches a client again, all without the host session ending. KDE's
 * backend takes tens of seconds to answer the reopen: it waits out a
 * notification no daemon answers in the rig.
 */
async function restartPipeWire(host: Host, res: Checks, rig: PortalRig, page: Page): Promise<void> {
    const log = (): Promise<string> => host.log();
    const firstFrames = async (): Promise<number> => ((await log()).match(/output 0: first portal frame/g) ?? []).length;
    const before = await firstFrames();
    await rig.restartPipeWire();
    res.check('a PipeWire restart reopens the portal session', await host.saw('reopening the portal session', 20), textTail(await log(), 8));
    if (before === 0) {
        res.skip('frames come again after the PipeWire restart', 'the compositor emitted no screencast frame');
    } else {
        let after = await firstFrames();
        for (const until = Date.now() + 120_000; after <= before && Date.now() < until; after = await firstFrames()) await sleep(500);
        res.check('frames come again after the PipeWire restart', after > before, textTail(await log(), 8));
    }
    const text = await log();
    res.check('the host session outlives the restart', !text.includes('portal session lost') && !text.includes('host compositor connection lost'), textTail(text, 8));
    // Headless Mutter sends a client mapped before its PipeWire restarted no input afterwards,
    // whichever session injects it (a fresh server's too), so a client mapped since takes it.
    // The new session's injector binds its devices a moment after its first frame.
    const obs = await host.observe(rig.socketPath, { XDG_RUNTIME_DIR: rig.runtime, WLOBS_FILL: 'ff20c040', WLOBS_CURSOR: rig instanceof GnomeRig ? `24x${rig.scale}` : '', WLOBS_OUTPUT: String(rig.output) });
    try {
        await obs.ready(15);
        const pointed = async (): Promise<number> => (await obs.lines()).filter((l) => l.kind === 'ptr_motion' || l.kind === 'ptr_enter').length;
        for (let i = 0, until = Date.now() + 10_000; (await pointed()) === 0 && Date.now() < until; i++) {
            await page.mouse.move(400 + (i % 2) * 300, 300 + (i % 2) * 120);
            await sleep(500);
        }
        res.check("the pointer reaches a client after the restart", (await pointed()) > 0, textTail(await log(), 4));
    } finally {
        await obs.release();
    }
}

async function run(host: Host, res: Checks, mode: string, scale: number, desktop: string, eis: boolean, grow: boolean, lone: boolean, restart: boolean, late: boolean): Promise<void> {
    const gnome = desktop === 'gnome';
    const rig: PortalRig = gnome ? new GnomeRig(scale, eis, grow, lone, true, late) : new KdeRig(scale);
    const why = await rig.start();
    if (why) {
        await rig.stop();
        res.skip('the suite', `${rig.name} portal stack unavailable: ${why}`);
        return;
    }
    let obs: Observer | null = null;
    try {
        // The observer is the session's own client: fullscreen, so every
        // injected pointer event lands on it, and it reports the seat events
        // it receives. Under Mutter, which shows no cursor over a surface that
        // sets none, it sets a 24-pixel one drawn at the output's scale, as an
        // application does; KWin shows its own 24-pixel cursor.
        obs = await host.observe(rig.socketPath, { XDG_RUNTIME_DIR: rig.runtime, WLOBS_FILL: 'ff2878dc', WLOBS_CURSOR: gnome ? `24x${scale}` : '', WLOBS_OUTPUT: String(rig.output) });
        res.check(`observer client maps inside ${rig.name}`, await obs.ready(15), tail(rig.log(rig.logs[0]), 3));
        const mapped = (await obs.lines()).find((l) => l.kind === 'mapped') ?? {};
        res.check(`${rig.name}'s shared output is its mode in logical pixels at the rig's scale`, mapped.w === rig.mode[0] / scale && mapped.h === rig.mode[1] / scale, mapped);
        const { url } = await host.start({ label: res.block, mode, wayland: true, env: { SELKIES_WAYLAND_HOST_DISPLAY: rig.socketPath, DBUS_SESSION_BUS_ADDRESS: rig.bus, XDG_CURRENT_DESKTOP: rig.env.XDG_CURRENT_DESKTOP } });
        const client = await launchClient(url, { mode });
        const { page } = client;
        try {
            const log = (): Promise<string> => host.log();
            res.check('the portal rung is taken for the frames', await host.saw('frames come through the xdg-desktop-portal ScreenCast', 60), tail(rig.log('portal'), 2));
            res.check('keyboard and pointer go through the portal', (await host.saw('keyboard goes through the portal by keysym', 10)) && (await host.saw('pointer goes through the portal', 10)), textTail(await log(), 5));
            res.check('the portal session opens with the monitor stream and both devices', await host.saw('portal session open: 1 stream(s), devices keyboard pointer', 60), textTail(await log(), 8));
            res.check("the stream negotiates the host's mode", await host.saw(`portal stream: ${rig.mode[0]}x${rig.mode[1]}`, 30), textTail(await log(), 8));
            res.check('the stream reaches the streaming state', await host.saw('portal stream streaming', 30), textTail(await log(), 8));
            res.check('no host connect failure', !(await log()).includes('connect failed'), '');
            if (late) {
                // The capture opened at the page's size and moves to the shared monitor's once it streams.
                const size = async (): Promise<unknown> => (await within(page.evaluate<{ px: unknown } | null>(SINK_JS)))?.px;
                let shown: unknown = null;
                for (const until = Date.now() + 10_000; Date.now() < until; await sleep(200)) {
                    shown = await size();
                    if (String(shown) === String(rig.mode)) break;
                }
                res.check("the page shows the shared monitor's mode once the user consented", String(shown) === String(rig.mode), r(shown));
            }

            // Input from the browser: pointer motion, a click, a wheel notch,
            // and a key, each of which the session's client must report. It
            // goes before the wait for frames: a WebRTC page that shows none
            // reconnects 12 s after connecting, and input sent meanwhile is lost.
            await page.mouse.move(640, 360);
            // A click in the same instant as the session's first pointer
            // motion reaches no client under GNOME Shell (and under Mutter
            // over Notify, where that motion creates the pointer): the client
            // gets the pointer only once the motion is handled.
            await sleep(300);
            await page.mouse.click(640, 360);
            await sleep(300);
            await page.mouse.move(300, 200);
            await sleep(300);
            await page.mouse.wheel(0, 120);
            await sleep(300);
            if (gnome && !eis) {
                // Headless Mutter adds the seat's keyboard with the first key
                // a session notifies, which reaches no client: one bound none
                // yet. A desktop with a keyboard has the device already; a
                // Control tap stands in for it.
                await page.keyboard.press('Control');
                await sleep(300);
            }
            await page.keyboard.press('a');
            await sleep(300);
            await page.keyboard.press('Shift+B');
            res.check("pointer motion reaches the session's client", (await obs.wait('ptr_motion', 8)) !== null, (await obs.lines()).filter((l) => l.kind === 'ptr_enter').slice(0, 2));
            const path = (await log()).includes('input via libei') ? 'libei' : 'portal notify';
            if (!eis) res.check("with EIS refused, input goes through the portal's Notify methods", path === 'portal notify' && (await log()).includes('portal offers no EIS socket'), textTail(await log(), 5));
            // A trackpad page draws the pointer where the server echoes it:
            // from the host's cursor metas under host capture, in the display's pixels.
            const echoOn = (await within(page.evaluate(ECHO_ON_JS))) === true;
            const logical: Pt = [Number(mapped.w ?? rig.mode[0] / scale) || rig.mode[0] / scale, Number(mapped.h ?? rig.mode[1] / scale) || rig.mode[1] / scale];
            for (const [x, y] of [[900, 500], [200, 120]] as const) {
                const [got, want, at] = await landing(page, obs, x, y, logical, rig.mode);
                res.check(`the pointer lands where the page points (${x}, ${y}), over ${path}`, close2(got, want), `at ${r(got)}, the page points at ${r(want)}`);
                // The echo sent with the move may still carry the host's
                // previous cursor meta; the resting pointer is read again on
                // the echo's own poll.
                let echo: unknown = null;
                let echoed: Pt | null = null;
                for (const until = Date.now() + 3000; Date.now() < until;) {
                    echo = await within(page.evaluate(ECHO_LAST_JS));
                    const parts = typeof echo === 'string' ? echo.split(',') : [];
                    echoed = parts.length >= 6 ? [Math.round(Number(parts[2])), Math.round(Number(parts[3]))] : null;
                    if (close2(echoed, at)) break;
                    await sleep(200);
                }
                res.check(`the pointer echo follows the host's pointer (${x}, ${y})`, echoOn && close2(echoed, at), `echo ${r(echo)}, the page points at ${r(at)} in the stream's pixels`);
            }
            res.check("a click reaches the session's client", (await obs.wait('ptr_button', 8, { state: 1 })) !== null && (await obs.wait('ptr_button', 8, { state: 0 })) !== null, '');
            res.check("a wheel notch reaches the session's client", (await obs.wait('ptr_axis', 8)) !== null, '');
            const keys = (await obs.lines()).filter((l) => l.kind === 'kbd_key' && l.state === 1).map((l) => l.key);
            res.check("keys reach the session's client by keysym (a, Shift, b)",
                (await obs.wait('kbd_key', 8, { key: 30, state: 1 })) !== null && (await obs.wait('kbd_key', 8, { key: 48, state: 1 })) !== null && (await obs.wait('kbd_key', 8, { key: 42, state: 1 })) !== null, keys);
            // Past the page's one-second wheel reset, a stroke of small pixel
            // deltas is a touchpad's, which goes to the portal as smooth
            // scroll ending in a finish.
            const strokeChecks = ["a touchpad's stroke reaches the session's client unstepped, as far as the page scrolled", 'and stops once the stroke pauses'];
            if (gnome && path === 'libei') {
                // Mutter 46 through 50 hand every EIS scroll delta to the seat
                // as a wheel's (meta-eis-client.c handle_scroll), which steps it by tens.
                for (const name of strokeChecks) res.skip(name, "Mutter takes libei's scroll deltas as a wheel's");
            } else {
                await sleep(1300);
                const mark = (await obs.lines()).length;
                const stroke = [3.5, 6.25, 9.0, 4.75, 2.5];
                for (const d of stroke) {
                    await page.mouse.wheel(0, d);
                    await sleep(16);
                }
                // The finish follows the stroke's pause; give it a few seconds
                // to cross the portal on a loaded host, and the rest of its frame.
                await sleep(1000);
                for (const until = Date.now() + 3000; Date.now() < until && !(await obs.lines(mark)).some((l) => l.kind === 'ptr_axis_stop');) await sleep(100);
                await sleep(200);
                const seen = (await obs.lines(mark)).filter((l) => l.kind === 'ptr_axis' || l.kind === 'ptr_axis_source' || l.kind === 'ptr_axis_stop');
                const values = seen.filter((l) => l.kind === 'ptr_axis' && l.axis === 0).map((l) => Number(l.value));
                let lastAxis = -1;
                seen.forEach((l, i) => { if (l.kind === 'ptr_axis') lastAxis = i; });
                const strokeSum = stroke.reduce((a, b) => a + b, 0);
                res.check(strokeChecks[0], values.some((v) => !Number.isInteger(v)) && Math.abs(values.reduce((a, b) => a + b, 0) - strokeSum) < 0.5, `${r(values)} against ${strokeSum}`);
                if (!gnome && (await log()).includes('portal offers no EIS socket')) {
                    // Without EIS the stroke goes through NotifyPointerAxis,
                    // whose finish KDE's backend drops (5.27 through master):
                    // the client is never told it stopped.
                    res.skip(strokeChecks[1], "KDE's portal takes no finish without EIS");
                } else if (gnome && rig instanceof GnomeRig && (rig.version[0] < 48)) {
                    // Mutter 46 and 47 drop a virtual pointer's scroll finish
                    // on the way to the seat; 48 forwards it (mutter f76b5932).
                    res.skip(strokeChecks[1], `Mutter ${rig.version[0]} drops a scroll's finish`);
                } else {
                    const after = seen.slice(Math.max(lastAxis, 0)).map((l) => [String(l.kind).slice(4), l.axis ?? l.source ?? null, l.value ?? null]);
                    res.check(strokeChecks[1], seen.slice(lastAxis + 1).some((l) => l.kind === 'ptr_axis_stop'), after);
                }
            }
            if (await host.saw('first portal frame', 8)) {
                res.check('video reaches the browser', Boolean(mode === 'websockets' ? await waitWsVideo(page, 30) : await waitWrVideo(page, 30)), '');
            } else {
                res.skip('video reaches the browser', 'the compositor emitted no screencast frame');
            }
            res.check('the portal cursor sprite is delivered when the client draws the cursor', await host.saw('portal cursor sprites arrive', 10), textTail(await log(), 4));
            // Either 24-pixel cursor comes from a buffer scale times as large.
            const sprite = /portal cursor sprites arrive \((\d+)x(\d+)/.exec(await log());
            res.check("the sprite is the cursor's size at the output's scale", sprite !== null && Number(sprite[1]) === Number(sprite[2]) && Number(sprite[1]) === 24 * scale, sprite ? sprite[0] : 'no sprite');
            if (grow) await growAndToggle(host, res, rig, client, url, mode);
            if (restart) await restartPipeWire(host, res, rig, page);
            const real = realConsole(client.consoleErrors, client.notFound);
            res.check('no browser console errors', real.errors.length === 0 && real.notFound.length === 0, [...real.errors, ...real.notFound].slice(0, 3));
        } finally {
            await client.browser.close();
        }
    } finally {
        await obs?.release();
        await host.stop();
        await rig.stop();
    }
}

/**
 * Mutter with no monitor and no portal: host capture opens Mutter's own
 * session on a virtual monitor, the page shows the session's client, and a
 * key reaches it. With `clipboard` `cross`, the clipboard then crosses both
 * ways through that session, the one route such a Mutter has: no data-control
 * and no Xwayland; with `secret`, a password taken back stays out of the page.
 */
async function runHeadless(host: Host, res: Checks, mode: string, clipboard: 'cross' | 'secret' | null): Promise<void> {
    const rig = new GnomeRig(1, true, false, false, false);
    const why = await rig.start();
    if (why) {
        await rig.stop();
        res.skip('the suite', `${rig.name} stack unavailable: ${why}`);
        return;
    }
    let obs: Observer | null = null;
    try {
        const { url } = await host.start({ label: res.block, mode, wayland: true, env: { SELKIES_WAYLAND_HOST_DISPLAY: rig.socketPath, DBUS_SESSION_BUS_ADDRESS: rig.bus, XDG_CURRENT_DESKTOP: rig.env.XDG_CURRENT_DESKTOP, XDG_RUNTIME_DIR: rig.runtime } });
        const client = await launchClient(url, { mode });
        const { page } = client;
        const log = (): Promise<string> => host.log();
        try {
            res.check("host capture takes Mutter's own session for a host with no monitor", await host.saw("through Mutter's own ScreenCast and RemoteDesktop API", 60), textTail(await log(), 8));
            res.check('the session opens with its virtual monitor and both devices', await host.saw('portal session open: 1 stream(s), devices keyboard pointer', 60), textTail(await log(), 8));
            res.check('no host connect failure', !(await log()).includes('connect failed'), textTail(await log(), 4));
            // The session's client fills the virtual monitor, which exists only while the session does.
            obs = await host.observe(rig.socketPath, { XDG_RUNTIME_DIR: rig.runtime, WLOBS_FILL: PAINT_ARGB, WLOBS_CURSOR: '24x1', ...(clipboard === 'cross' ? { WLOBS_COPY: SESSION_COPY } : clipboard === 'secret' ? { WLOBS_COPY: SESSION_SECRET, WLOBS_COPY_SECRET: '1' } : {}) });
            res.check(`the session's client maps inside ${rig.name}`, await obs.ready(15), tail(rig.log('mutter'), 3));
            let seen: Sample | null = null;
            for (const until = Date.now() + 20_000; Date.now() < until && !near(seen?.inside, PAINT); await sleep(250)) seen = await sampleAt(page, [250, 200, 900, 600, 650, 200]);
            res.check("the page shows the session's client", near(seen?.inside, PAINT), r(seen));
            await page.mouse.click(640, 360);
            await sleep(300);
            await page.keyboard.press('a');
            res.check("a key reaches the session's client", (await obs.wait('kbd_key', 8, { key: 30, state: 1 })) !== null, (await obs.lines()).filter((l) => l.kind === 'kbd_key').slice(-4));
            if (clipboard) {
                res.check("the clipboard goes through Mutter's session", await host.saw("Mutter's session carries the clipboard", 20), textTail(await log(), 8));
                await (clipboard === 'cross' ? crossClipboard(page, obs, res) : keepSecret(page, obs, res));
            }
            const real = realConsole(client.consoleErrors, client.notFound);
            res.check('no browser console errors', real.errors.length === 0 && real.notFound.length === 0, [...real.errors, ...real.notFound].slice(0, 3));
        } finally {
            await client.browser.close();
        }
    } finally {
        await obs?.release();
        await host.stop();
        await rig.stop();
    }
}

/** The mean step between neighbouring pixels in a crop of the scene's noise, which a blurred picture lacks. */
const DETAIL_JS = `(() => {
    const v = [...document.querySelectorAll('video')].find((k) => k.videoWidth >= 640 && k.style.display !== 'none');
    const s = v || [...document.querySelectorAll('canvas')].find((k) => k.width >= 640 && k.style.display !== 'none');
    if (!s) return 0;
    const c = document.createElement('canvas');
    c.width = 128; c.height = 96;
    const x = c.getContext('2d');
    x.drawImage(s, 200, (v ? v.videoHeight : s.height) - 120, 128, 96, 0, 0, 128, 96);
    const p = x.getImageData(0, 0, 128, 96).data;
    let sum = 0;
    for (let i = 4; i < p.length; i += 4) if ((i / 4) % 128) sum += Math.abs(p[i + 1] - p[i - 3]);
    return sum / (127 * 96);
})()`;

/** Whether the page's picture comes to `least` of detail within `timeoutS`, and what it had last. */
async function clears(page: Page, least: number, timeoutS: number): Promise<{ ok: boolean; detail: number }> {
    let detail = 0;
    for (const until = Date.now() + timeoutS * 1000; Date.now() < until; await sleep(250)) {
        detail = await within(page.evaluate<number>(DETAIL_JS));
        if (detail >= least) return { ok: true, detail };
    }
    return { ok: false, detail };
}

/** A picture that stands still behind a headless Mutter: sharp again for a page that opens onto it, and after a key frame. */
async function runStill(host: Host, res: Checks): Promise<void> {
    const rig = new GnomeRig(1, true, false, false, false);
    const why = await rig.start();
    if (why) {
        await rig.stop();
        res.skip('the suite', `${rig.name} stack unavailable: ${why}`);
        return;
    }
    let scene: ChildProcess | null = null;
    try {
        const { url } = await host.start({ label: res.block, mode: 'websockets', wayland: true, env: { SELKIES_WAYLAND_HOST_DISPLAY: rig.socketPath, DBUS_SESSION_BUS_ADDRESS: rig.bus, XDG_CURRENT_DESKTOP: rig.env.XDG_CURRENT_DESKTOP, XDG_RUNTIME_DIR: rig.runtime } });
        const { browser, page } = await launchClient(url, { mode: 'websockets' });
        try {
            res.check('the session opens', await host.saw('portal session open', 60), textTail(await host.log(), 8));
            res.check('the page shows the empty desktop', Boolean(await waitWsVideo(page, 30)));
            scene = spawn(suitesBin('wl-motion-scene'), [rig.socketPath], { stdio: 'ignore', env: { ...process.env, XDG_RUNTIME_DIR: rig.runtime, WLOBS_DURATION: '600' } });
            res.check('the scene moves in the page', (await clears(page, 5, 20)).ok);
            await sleep(2000);
            // A stopped client's last frame stands: the host has nothing new to send.
            scene.kill('SIGSTOP');
            await sleep(6000);
            const sharp = await within(page.evaluate<number>(DETAIL_JS));
            res.check('the picture left standing is sharp', sharp > 40, r(sharp));
            await page.reload({ waitUntil: 'load' });
            const again = await clears(page, sharp * 0.9, 15);
            res.check('a page that opens onto it comes to the same picture', again.ok, again);
            const viewer = await newPage(page.context(), url, { mode: 'websockets', hash: '#shared' });
            try {
                res.check('a viewer is shown it', Boolean(await waitWsVideo(viewer, 30)));
                await sleep(1000);
                const beside = await clears(page, sharp * 0.9, 15);
                res.check("and the key frame it needed leaves the first page's picture sharp", beside.ok, beside);
            } finally {
                await viewer.close();
            }
        } finally {
            await browser.close();
        }
    } finally {
        scene?.kill('SIGKILL');
        await host.stop();
        await rig.stop();
    }
}

/** One CDP Input.dispatchKeyEvent's parameters, as much of them as these cells send. */
interface KeyEvent {
    type: 'rawKeyDown' | 'keyDown' | 'keyUp';
    key: string;
    code: string;
    modifiers?: number;
    location?: number;
    text?: string;
    unmodifiedText?: string;
}

/** One step a user types: the CDP events, what a real Chromium sent for it, and the keysym it has to type. */
interface Typed { char: string; events: KeyEvent[]; wire: string; keysym: number | null }

const CDP_SHIFT = 8;
const CDP_CTRL = 2;
// CDP has no AltGraph flag; the page keeps AltGr held while either AltGraph or Alt is reported.
const CDP_ALT = 1;
const XK = { Shift: 0xffe1, AltGr: 0xfe03 } as const;

/** A key with no modifier held, as Chromium reaches the page with it. */
function plain(char: string, code: string): Typed {
    const cp = char.codePointAt(0) ?? 0;
    return { char, keysym: cp, wire: `kd,${cp} ku,${cp}`, events: [
        { type: 'keyDown', key: char, code, text: char, unmodifiedText: char },
        { type: 'keyUp', key: char, code }] };
}

/** A key under Shift or AltGr held as a key of its own, as Chromium reaches the page with it. */
function held(mod: 'Shift' | 'AltGr', char: string, code: string): Typed {
    const cp = char.codePointAt(0) ?? 0;
    const shift = mod === 'Shift';
    const key = shift ? 'Shift' : 'AltGraph';
    const modCode = shift ? 'ShiftLeft' : 'AltRight';
    const bits = shift ? CDP_SHIFT : CDP_ALT;
    const location = shift ? 1 : 2;
    return { char, keysym: cp, wire: `kd,${XK[mod]} kd,${cp} ku,${cp} ku,${XK[mod]}`, events: [
        { type: 'rawKeyDown', key, code: modCode, location, modifiers: bits },
        { type: 'keyDown', key: char, code, text: char, unmodifiedText: char, modifiers: bits },
        { type: 'keyUp', key: char, code, modifiers: bits },
        { type: 'keyUp', key, code: modCode, location, modifiers: 0 }] };
}

/** Ctrl and a letter, as Chromium reaches the page with a shortcut: no text on the key. */
function ctrl(letter: string, code: string): KeyEvent[] {
    const mod = { key: 'Control', code: 'ControlLeft', location: 1 };
    return [
        { type: 'rawKeyDown', ...mod, modifiers: CDP_CTRL },
        { type: 'rawKeyDown', key: letter, code, modifiers: CDP_CTRL },
        { type: 'keyUp', key: letter, code, modifiers: CDP_CTRL },
        { type: 'keyUp', ...mod, modifiers: 0 }];
}

const P = plain('p', 'KeyP');
/**
 * What each desktop and client keyboard types. The wire is what the page sent
 * when a real Chromium on that keyboard typed it (physical keys on an X server
 * with the layout; the dead `^` arrives as its composed character, so the server
 * sees the same message either way). The de `` ` `` has no key on a de keymap:
 * a Mutter with no SetKeymap cannot type it at all, so it is not required here,
 * only that it brings no dead key and loses no key after it.
 */
const KEY_CASES: Record<string, { desk: string; xkb?: string; typed: Typed[]; chords?: [string, string, number][]; accent?: number[] }> = {
    fr: { desk: 'fr', chords: [['a', 'KeyQ', 16], ['c', 'KeyC', 46], ['v', 'KeyV', 47]], typed: [P, plain('^', 'BracketLeft'), P, held('AltGr', '^', 'Digit9'), P, plain('!', 'Slash'), P, plain('(', 'Digit5'), P, held('AltGr', '@', 'Digit0'), P] },
    // The accent is what Chromium sends for the dead acute and e: the acute as a preview, a
    // BackSpace taking it back, and the letter.
    de: { desk: 'de', accent: [0xb4, 0xff08, 0xe9], chords: [['a', 'KeyA', 30], ['c', 'KeyC', 46], ['v', 'KeyV', 47]], typed: [P, plain('^', 'Backquote'), P, { ...held('Shift', '`', 'Equal'), keysym: null }, P, held('Shift', '!', 'Digit1'), P, held('Shift', '(', 'Digit8'), P, held('AltGr', '@', 'KeyQ'), P] },
    'fr-us': { desk: 'fr', typed: [P, held('Shift', '^', 'Digit6'), P, plain('`', 'Backquote'), P, held('Shift', '!', 'Digit1'), P, held('Shift', '(', 'Digit9'), P, held('Shift', '@', 'Digit2'), P] },
    // Russian active with a Latin layout second, as a Russian user has them: the client sends
    // the Cyrillic letter on the key, and a toolkit finds the shortcut on that key.
    ru: { desk: 'ru', xkb: 'ru+latin:2', typed: [], chords: [['ф', 'KeyA', 30], ['с', 'KeyC', 46], ['м', 'KeyV', 47]] },
    us: { desk: 'us', typed: [P, held('Shift', '^', 'Digit6'), P, plain('`', 'Backquote'), P, held('Shift', '!', 'Digit1'), P, held('Shift', '(', 'Digit9'), P, held('Shift', '@', 'Digit2'), P] },
};

const isModifierSym = (k: number): boolean => (k >= 0xffe1 && k <= 0xffee) || (k >= 0xfe01 && k <= 0xfe13);
const isDeadSym = (k: number): boolean => k >= 0xfe50 && k <= 0xfe93;
/** The spacing character a dead key followed by a space composes to, by the dead key's keysym. */
const DEAD_SPACING: ReadonlyMap<number, number> = new Map([[0xfe50, 0x60], [0xfe51, 0xb4], [0xfe52, 0x5e], [0xfe53, 0x7e]]);

/**
 * The keysyms a client reads, a dead key and the space after it composed to the one character
 * they spell, as a client's compose does: a user of a keyboard with no `^` key types it so.
 *
 * @param syms the keysyms of the keys pressed, in order
 * @returns the keysyms with each such pair replaced by its character
 */
function composeDeadSpaces(syms: number[]): number[] {
    const out: number[] = [];
    for (let i = 0; i < syms.length; i++) {
        const spacing = DEAD_SPACING.get(syms[i]);
        if (spacing !== undefined && syms[i + 1] === 0x20) {
            out.push(spacing);
            i++;
        } else {
            out.push(syms[i]);
        }
    }
    return out;
}
const symName = (k: number): string => (k >= 0x20 && k < 0x100 ? String.fromCodePoint(k) : `0x${k.toString(16)}`);

/**
 * The headless Mutter of `gnome-headless` with a `fr`, `de` or `us` keymap, a
 * browser typing symbols as a user of the case's keyboard does, and the
 * session's client reading each key it is given against the keymap the seat
 * handed it; with `kde`, KWin with that layout set.
 */
async function runLayoutKeys(host: Host, res: Checks, mode: string, which: string, kde: boolean): Promise<void> {
    const { desk, xkb: layout, typed, chords, accent } = KEY_CASES[which];
    const rig = kde ? new KdeRig(1, desk) : new GnomeRig(1, true, false, false, false);
    if (rig instanceof GnomeRig && desk !== 'us') rig.useLayout(layout ?? desk);
    const why = await rig.start();
    if (why) {
        await rig.stop();
        res.skip('the suite', `${rig.name} stack unavailable: ${why}`);
        return;
    }
    let obs: Observer | null = null;
    const xkb = new Xkb();
    try {
        const { url } = await host.start({ label: res.block, mode, wayland: true, env: { SELKIES_WAYLAND_HOST_DISPLAY: rig.socketPath, DBUS_SESSION_BUS_ADDRESS: rig.bus, XDG_CURRENT_DESKTOP: rig.env.XDG_CURRENT_DESKTOP, XDG_RUNTIME_DIR: rig.runtime } });
        const client = await launchClient(url, { mode });
        const { page } = client;
        const log = (): Promise<string> => host.log();
        try {
            res.check('the session opens with its virtual monitor and both devices', await host.saw('portal session open: 1 stream(s), devices keyboard pointer', 60), textTail(await log(), 8));
            obs = await host.observe(rig.socketPath, { XDG_RUNTIME_DIR: rig.runtime, WLOBS_FILL: PAINT_ARGB, WLOBS_CURSOR: '24x1' });
            // The client mapping is the gate: on Mutter 46 the picture of a client just mapped may
            // stay at a frame of its fade-in, which no key here depends on.
            res.check(`the session's client maps inside ${rig.name}`, await obs.ready(15), tail(rig.log('mutter'), 3));
            await page.mouse.click(640, 360);
            // A key sent before the client has the keyboard goes to nobody, whoever sends it.
            res.check("the session's client has the keyboard", (await obs.wait('kbd_enter', 10)) !== null, tail(rig.log(kde ? 'kwin' : 'mutter'), 3));
            const keys = new WlKeys(obs, xkb);
            const cdp = await page.context().newCDPSession(page);
            // What the page sends, from its live transport: launchClient's own page script takes
            // over `selkiesTransport` after any context script, so WIRE_TAP_JS would see nothing.
            await page.evaluate(`(() => { window.__keyWire = []; const t = window.selkiesTransport; const send = t.send.bind(t);
                t.send = (d) => { if (typeof d === 'string' && /^k[du],/.test(d)) window.__keyWire.push(d); return send(d); }; })()`);
            const wireAt = async (): Promise<string[]> => {
                const got: unknown = await page.evaluate('window.__keyWire || []');
                return Array.isArray(got) ? got.filter((d): d is string => typeof d === 'string') : [];
            };
            if (typed.length > 0) {
                const firstWire = (await wireAt()).length;
                const start = await keys.count();
                // A symbol at a typist's pace, then a window for every key to arrive and for any key
                // that should not to show itself: the check reads what came, and what did not.
                for (const step of typed) {
                    for (const event of step.events) await cdp.send('Input.dispatchKeyEvent', event);
                    await sleep(150);
                }
                await sleep(1500);
                const want = typed.map((t) => t.wire).join(' ');
                const sent = (await wireAt()).slice(firstWire).join(' ');
                res.check(`the page sends what a real Chromium on a ${which === 'fr-us' ? 'us' : which} keyboard sends`, sent === want, { sent, want });
                const got = composeDeadSpaces((await keys.since(start)).filter(([down, , sym]) => down && !isModifierSym(sym)).map(([, , sym]) => sym));
                // A symbol the desktop's keymap has no key for may be missing; nothing else may be, nor be another.
                const optional = new Set(typed.filter((t) => t.keysym === null).map((t) => t.char.codePointAt(0)));
                const wanted = typed.flatMap((t) => (t.keysym === null ? [] : [t.keysym]));
                const dead = got.filter(isDeadSym);
                res.check(`the session's client reads every symbol a ${which === 'fr-us' ? 'us' : which} user typed on a ${desk} desktop`,
                    dead.length === 0 && got.filter((k) => !optional.has(k)).join(' ') === wanted.join(' '),
                    { typed: got.map(symName).join(''), want: wanted.map(symName).join(''), dead: dead.map(symName) });
            }
            if (accent) {
                const from = await keys.count();
                for (const sym of accent) {
                    await page.evaluate(`for (const e of ['kd', 'ku']) window.selkiesTransport.send(e + ',${sym}')`);
                    await sleep(150);
                }
                await sleep(1500);
                const read = (await keys.since(from)).filter(([down, , sym]) => down && !isModifierSym(sym)).map(([, , sym]) => sym);
                const DEAD_ACUTE = 0xfe51;
                const want = [DEAD_ACUTE, DEAD_ACUTE, 0xff08, DEAD_ACUTE, 0x65];
                res.check(`the accent a dead key shows is typed, taken back, and typed with its letter on a ${desk} desktop`,
                    read.join(' ') === want.join(' '), { read: read.map(symName).join(' '), want: want.map(symName).join(' ') });
                // Text of an input method: a desktop that takes its characters gets them, one that
                // does not gets the keys that spell them.
                const later = await keys.count();
                await page.evaluate("window.selkiesTransport.send('co,end,né')");
                await sleep(1500);
                const text = (await keys.since(later)).filter(([down, , sym]) => down && !isModifierSym(sym)).map(([, , sym]) => sym).join(' ');
                const E_ACUTE = 0xe9;
                res.check(`text the layout spells reaches the session's client as keys on a ${desk} desktop`,
                    [[0x6e, E_ACUTE], [0x6e, DEAD_ACUTE, 0x65]].some((form) => form.join(' ') === text),
                    { read: text, route: (await log()).split('\n').filter((l) => /EIS|SetKeymap|around the/.test(l)).slice(-3) });
            }
            if (chords) {
                // Ctrl+A, C and V as shortcuts: the client reads Ctrl held and the key the letter is
                // on, which is what a toolkit matches a shortcut against.
                const from = await keys.count();
                for (const [letter, code] of chords) {
                    for (const event of ctrl(letter, code)) await cdp.send('Input.dispatchKeyEvent', event);
                    await sleep(150);
                }
                await sleep(1500);
                const read = (await keys.since(from)).filter(([down]) => down);
                const CTRL_EVDEV = 29;
                const want = chords.flatMap(([, , evdev]) => [CTRL_EVDEV, evdev]);
                res.check(`Ctrl+A, Ctrl+C and Ctrl+V reach the session's client on their keys on a ${desk} desktop`,
                    read.map(([, evdev]) => evdev).join(' ') === want.join(' '),
                    { read: read.map(([, evdev, sym]) => `${evdev}:${symName(sym)}`).join(' '), want: want.join(' ') });
            }
        } finally {
            await client.browser.close();
        }
    } finally {
        xkb.close();
        await obs?.release();
        await host.stop();
        await rig.stop();
    }
}

const RUNS: Record<string, { mode: string; scale: number; desktop: string; eis: boolean; grow?: boolean; lone?: boolean; restart?: boolean; late?: boolean }> = {
    websockets: { mode: 'websockets', scale: 1, desktop: 'kde', eis: true },
    webrtc: { mode: 'webrtc', scale: 1, desktop: 'kde', eis: true },
    scaled: { mode: 'websockets', scale: 2, desktop: 'kde', eis: true },
    gnome: { mode: 'websockets', scale: 1, desktop: 'gnome', eis: true },
    'gnome-scaled': { mode: 'websockets', scale: 2, desktop: 'gnome', eis: true },
    'gnome-notify': { mode: 'websockets', scale: 2, desktop: 'gnome', eis: false },
    'gnome-grow': { mode: 'websockets', scale: 1, desktop: 'gnome', eis: true, grow: true },
    'gnome-lone': { mode: 'websockets', scale: 1, desktop: 'gnome', eis: true, lone: true },
    'gnome-late': { mode: 'websockets', scale: 1, desktop: 'gnome', eis: true, lone: true, late: true },
    restart: { mode: 'websockets', scale: 1, desktop: 'kde', eis: true, restart: true },
    'gnome-restart': { mode: 'websockets', scale: 1, desktop: 'gnome', eis: true, restart: true },
    'gnome-headless': { mode: 'websockets', scale: 1, desktop: 'gnome-headless', eis: true },
    'gnome-headless-clipboard': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-clipboard', eis: true },
    'gnome-headless-clipboard-webrtc': { mode: 'webrtc', scale: 1, desktop: 'gnome-headless-clipboard', eis: true },
    'gnome-headless-clipboard-secret': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-clipboard-secret', eis: true },
    'gnome-headless-still': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-still', eis: true },
    'gnome-headless-keys-fr': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-keys-fr', eis: true },
    'gnome-headless-keys-de': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-keys-de', eis: true },
    'gnome-headless-keys-fr-us': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-keys-fr-us', eis: true },
    'gnome-headless-keys-ru': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-keys-ru', eis: true },
    'gnome-headless-keys-us': { mode: 'websockets', scale: 1, desktop: 'gnome-headless-keys-us', eis: true },
    'kde-keys-fr': { mode: 'websockets', scale: 1, desktop: 'kde-keys-fr', eis: true },
    'kde-keys-de': { mode: 'websockets', scale: 1, desktop: 'kde-keys-de', eis: true },
    'gnome-clipboard': { mode: 'websockets', scale: 1, desktop: 'gnome-clipboard', eis: true },
    'gnome-clipboard-webrtc': { mode: 'webrtc', scale: 1, desktop: 'gnome-clipboard', eis: true },
    // The registry's `wayland` case runs the default block, as the suite runs with no selector.
    wayland: { mode: 'websockets', scale: 1, desktop: 'kde', eis: true },
};

for (const [which, run_] of Object.entries(RUNS)) {
    test(which, async () => {
        const { mode, scale, desktop, eis, grow = false, lone = false, restart = false, late = false } = run_;
        const res = new Checks(`wl-host-portal-${mode}${desktop !== 'kde' ? `-${desktop}` : ''}${scale !== 1 ? `-scale${scale}` : ''}${eis ? '' : '-noeis'}${grow ? '-grow' : ''}${late ? '-late' : lone ? '-lone' : ''}${restart ? '-restart' : ''}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await (desktop.includes('-keys-') ? runLayoutKeys(host, res, mode, desktop.slice(desktop.indexOf('-keys-') + '-keys-'.length), desktop.startsWith('kde')) : desktop === 'gnome-headless-still' ? runStill(host, res) : desktop.startsWith('gnome-headless') ? runHeadless(host, res, mode, desktop === 'gnome-headless-clipboard' ? 'cross' : desktop === 'gnome-headless-clipboard-secret' ? 'secret' : null) : desktop === 'gnome-clipboard' ? runClipboard(host, res, mode) : run(host, res, mode, scale, desktop, eis, grow, lone, restart, late));
        } finally {
            await host.close();
        }
        res.finish();
    });
}
