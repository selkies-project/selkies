/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The host IME's composition opens at the remote text caret, and a toolkit
// application types as before: on Wayland (both transports, and with the
// session's windows placed and framed by the server's own window manager)
// and on X11 under the window manager (both transports).
//
// A GTK 3 window with one focused entry (tools/gtk_entry_probe.c) runs in the
// session with GTK's own input method context. On Wayland it binds
// zwp_text_input_v3 on the session's compositor, enables it on the focused
// entry and reports the entry's cursor rectangle; its protocol log
// (WAYLAND_DEBUG) shows that it did. On X11 it describes itself on the
// session's accessibility bus, which the suite runs as a desktop session
// does (a session bus of its own and the AT-SPI bus launcher on it), and the
// server, with atspi_caret on, follows its caret there. The page then types
// through every path a key takes (letters, shifted keys and punctuation,
// Backspace, characters off the US layout, and an IME composition committed
// through CDP, as Chromium's own IME bridge commits), and the entry has to
// hold exactly that text.
//
// The page places its overlay's caret where the server says the entry's caret
// is. The check goes back the other way: the pointer moved to the overlay's
// caret has to land, in the probe's own window coordinates, on the caret the
// entry draws. Under the window manager on Wayland both probes keep their size
// and float, framed by GTK's own shadows, and a first one takes the free
// corner, so the one typed into lies away from the layout's origin and the
// caret has to be moved by where its window and its shadow lie; on X11 the
// one probe floats inside the window manager's frame. A page that connects while the caret stands still is told it at
// once, and places its overlay's caret there without a click. On X11 a window
// that is no accessible application (GTK with its bridge off) then takes the
// focus, and the caret is withdrawn (`caret,none`), so the page's clicks place
// the composition again; it comes back where it was with the entry's focus. Last,
// a Chromium editor, whose caret moves come from a paragraph inside the focused
// element, is followed as well (`runEditor`).
import { spawn, spawnSync, type ChildProcess, type ChildProcessByStdio } from 'node:child_process';
import { createWriteStream, existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import type { Readable } from 'node:stream';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { fields, numberOr, stringOr } from '../../web/selkies-web-core/lib/narrow.ts';
import { BROWSER_ARGS, launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf, WORKDIR } from '../lib/env.ts';
import { Host, runtimeDir } from '../lib/host.ts';
import { onPath } from '../lib/desktop.ts';
import { builtTool } from '../lib/keys.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const WL_SOCKET = 'wayland-1';

/** One line the probe printed. */
interface ProbeLine {
    kind: string;
    text?: string;
    caret?: number[];
    x?: number;
    y?: number;
}

/** The GTK probe on the server's compositor, its lines kept as they come. */
class Probe {
    readonly lines: ProbeLine[] = [];
    readonly protocolLog: string;
    private readonly child: ChildProcessByStdio<null, Readable, Readable>;

    /**
     * @param where Where it runs: the server's runtime directory, where its Wayland socket
     *   is, or the accessibility bus of an X11 session.
     * @param tag Names the protocol log.
     * @param fixed Whether the window keeps its size, which a window manager does not maximize.
     * @param accessible Whether it describes itself on an X11 session's accessibility bus.
     */
    constructor(where: string | A11yBus, tag: string, fixed: boolean, accessible = true) {
        this.protocolLog = join(WORKDIR, `gtk_entry_probe-${tag}.${typeof where === 'string' ? 'wayland' : 'x11'}.log`);
        const env: Record<string, string> = {};
        for (const key of ['PATH', 'HOME', 'LANG', 'XDG_DATA_DIRS']) {
            const value = process.env[key];
            if (value !== undefined) env[key] = value;
        }
        if (typeof where === 'string') {
            Object.assign(env, { XDG_RUNTIME_DIR: where, WAYLAND_DISPLAY: WL_SOCKET, GDK_BACKEND: 'wayland', WAYLAND_DEBUG: '1', NO_AT_BRIDGE: '1' });
        } else {
            Object.assign(env, { DISPLAY: where.display, GDK_BACKEND: 'x11', DBUS_SESSION_BUS_ADDRESS: where.session });
            if (!accessible) env.NO_AT_BRIDGE = '1';
        }
        this.child = spawn(builtTool('gtk_entry_probe', ['gtk+-3.0']), fixed ? ['fixed'] : [], { env, stdio: ['ignore', 'pipe', 'pipe'] });
        this.child.stderr.pipe(createWriteStream(this.protocolLog));
        createInterface({ input: this.child.stdout }).on('line', (line) => {
            let parsed: unknown;
            try {
                parsed = JSON.parse(line);
            } catch {
                return;
            }
            const f = fields(parsed);
            const kind = stringOr(f.kind);
            if (kind === undefined) return;
            this.lines.push({ kind, text: stringOr(f.text), caret: Array.isArray(f.caret) ? f.caret.map(Number) : undefined, x: numberOr(f.x), y: numberOr(f.y) });
        });
    }

    /**
     * The first line from `from` on that `match` takes, waited for.
     * @param match Takes the line wanted.
     * @param timeoutS How long to wait.
     * @param from The first line looked at.
     * @returns The line, or null when none came.
     */
    async wait(match: (line: ProbeLine) => boolean, timeoutS: number, from = 0): Promise<ProbeLine | null> {
        const deadline = Date.now() + timeoutS * 1000;
        while (Date.now() < deadline) {
            const line = this.lines.slice(from).find(match);
            if (line) return line;
            await sleep(50);
        }
        return null;
    }

    /** @returns The entry's last text line. */
    lastText(): ProbeLine | undefined {
        return this.lines.filter((l) => l.kind === 'text').pop();
    }

    /**
     * Have the window manager activate its window, as a taskbar does (`_NET_ACTIVE_WINDOW`),
     * once it is mapped.
     * @param display The X display.
     * @returns Whether the window was found and made active.
     */
    async activate(display: string): Promise<boolean> {
        const pid = this.child.pid;
        if (pid === undefined) return false;
        for (const until = Date.now() + 10_000; Date.now() < until; await sleep(100)) {
            const id = spawnSync('xdotool', ['search', '--onlyvisible', '--pid', String(pid)], { encoding: 'utf8', env: { ...process.env, DISPLAY: display } }).stdout?.trim().split('\n').pop();
            if (id) return spawnSync('xdotool', ['windowactivate', '--sync', id], { env: { ...process.env, DISPLAY: display }, timeout: 5000 }).status === 0;
        }
        return false;
    }

    stop(): void {
        this.child.kill('SIGTERM');
    }
}

/**
 * A session bus of the suite's own and the accessibility bus on it, as a desktop
 * session runs them: the AT-SPI bus launcher, started on the session bus and the
 * X display, publishes the accessibility bus on both, where GTK and the server
 * find it.
 */
class A11yBus {
    readonly session: string;
    readonly display: string;
    private readonly children: ChildProcess[] = [];

    private constructor(session: string, display: string) {
        this.session = session;
        this.display = display;
    }

    /**
     * Start both buses.
     * @param tag Names the session bus's socket.
     * @returns The buses, or why they could not start.
     */
    static async start(tag: string): Promise<A11yBus | string> {
        const display = process.env.E2E_DISPLAY;
        if (!display) return 'E2E_DISPLAY is not set';
        const launcher = ['at-spi-bus-launcher', '/usr/libexec/at-spi-bus-launcher', '/usr/lib/at-spi2-core/at-spi-bus-launcher']
            .map((p) => (p.startsWith('/') ? (existsSync(p) ? p : null) : onPath(p))).find((p) => p !== null);
        if (!launcher) return 'no at-spi-bus-launcher (at-spi2-core)';
        const daemon = onPath('dbus-daemon');
        if (!daemon) return 'no dbus-daemon';
        const socket = join(WORKDIR, `text-caret-bus-${tag}`);
        const bus = new A11yBus(`unix:path=${socket}`, display);
        const env = { PATH: process.env.PATH ?? '', HOME: process.env.HOME ?? '', DISPLAY: display, DBUS_SESSION_BUS_ADDRESS: bus.session };
        bus.children.push(spawn(daemon, ['--session', '--nofork', '--nopidfile', `--address=${bus.session}`], { env, stdio: 'ignore', detached: true }));
        for (const until = Date.now() + 10_000; !existsSync(socket) && Date.now() < until;) await sleep(50);
        bus.children.push(spawn(launcher, ['--launch-immediately'], { env, stdio: 'ignore', detached: true }));
        for (const until = Date.now() + 10_000; Date.now() < until; await sleep(100)) {
            const prop = spawnSync('xprop', ['-display', display, '-root', 'AT_SPI_BUS'], { encoding: 'utf8' });
            if (/AT_SPI_BUS\(STRING\) = "/.test(prop.stdout ?? '')) return bus;
        }
        bus.stop();
        return 'the accessibility bus did not start';
    }

    /** End the launcher, its bus, and the session bus, each with its process group. */
    stop(): void {
        for (const child of this.children.reverse()) {
            if (child.pid === undefined) continue;
            try {
                process.kill(-child.pid, 'SIGTERM');
            } catch {
                // Already gone.
            }
        }
    }
}

/**
 * Where the page's overlay puts its caret: the left of its line, the line's
 * top, and its height, in CSS pixels.
 * @param page The page.
 * @returns The three, or null without an overlay.
 */
function overlayCaret(page: Page): Promise<number[] | null> {
    return within(page.evaluate((): number[] | null => {
        const el = document.getElementById('overlayInput');
        if (!el) return null;
        const r = el.getBoundingClientRect();
        const cs = getComputedStyle(el);
        // An overlay nothing placed has a `normal` line, which reads as none.
        return [r.left + (parseFloat(cs.paddingLeft) || 0), r.top + (parseFloat(cs.paddingTop) || 0), parseFloat(cs.lineHeight) || 0];
    }));
}

/**
 * A page of the session, its video flowing.
 * @param browser The browser.
 * @param url The server.
 * @param mode Its transport.
 * @returns The page, and whether its video flows.
 */
async function openPage(browser: Browser, url: string, mode: string): Promise<[BrowserContext, Page, boolean]> {
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 } });
    await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
    const page = await ctx.newPage();
    await page.goto(`${url}/`, { waitUntil: 'load' });
    return [ctx, page, Boolean(mode === 'websockets' ? await waitWsVideo(page) : await waitWrVideo(page))];
}

/**
 * Wait for a window manager on an X display: the supporting check window the root names,
 * naming itself, since a manager that exited leaves the root's property behind.
 * @param display The display.
 * @param timeoutS How long to wait.
 * @returns Whether one runs.
 */
async function windowManager(display: string, timeoutS: number): Promise<boolean> {
    const check = (...args: string[]): string | undefined =>
        /window id # (0x[0-9a-f]+)/.exec(spawnSync('xprop', ['-display', display, ...args, '_NET_SUPPORTING_WM_CHECK'], { encoding: 'utf8' }).stdout ?? '')?.[1];
    for (const until = Date.now() + timeoutS * 1000; Date.now() < until; await sleep(100)) {
        const id = check('-root');
        if (id !== undefined && check('-id', id) === id) return true;
    }
    return false;
}

/**
 * The remote caret the page holds (`onCaret`), or null once the session withdrew it.
 * @param page The page.
 * @returns The caret, null, or undefined without an input handler.
 */
function serverCaret(page: Page): Promise<unknown> {
    return within(page.evaluate((): unknown => {
        const input: unknown = Reflect.get(window, 'webrtcInput');
        return input !== null && typeof input === 'object' ? Reflect.get(input, '_serverCaret') ?? null : undefined;
    }));
}

/**
 * @param res The checks.
 * @param host The server's host.
 * @param mode The transport.
 * @param wm Whether the server's window manager places the windows.
 * @param x11 Whether the session is X11, whose caret comes off the accessibility bus.
 */
async function run(res: Checks, host: Host, mode: string, wm: boolean, x11: boolean): Promise<void> {
    const label = `${x11 ? 'x11-' : ''}${mode}${wm ? '-wm' : ''}`;
    let bus: A11yBus | null = null;
    if (x11) {
        const started = await A11yBus.start(label);
        if (typeof started === 'string') {
            res.check('the session runs an accessibility bus', false, started);
            return;
        }
        bus = started;
    }
    const env: Record<string, string> = wm ? { SELKIES_WM: 'true', SELKIES_WM_MAXIMIZE: 'false' } : {};
    if (bus) Object.assign(env, { SELKIES_ATSPI_CARET: 'true', DBUS_SESSION_BUS_ADDRESS: bus.session });
    const { url, pid } = await host.start({ label, mode, wayland: !x11, env });
    const where = bus ?? runtimeDir(pid);
    // The X11 window manager claims the screen after the server starts; a window mapped
    // before it is never given the focus.
    if (bus) res.check('the window manager runs', await windowManager(bus.display, 20));
    // On X11 the probe floats in the window manager's frame, away from the origin by itself.
    const decoy = wm && !x11 ? new Probe(where, `${label}-first`, true) : null;
    if (decoy) res.check('a first window is mapped', await decoy.wait((l) => l.kind === 'ready', 20));
    const probe = new Probe(where, label, wm);
    const browser = await launchChromium();
    let other: Probe | null = null;
    try {
        const [ctx, page, flowing] = await openPage(browser, url, mode);
        res.check('video flowing', flowing);
        res.check('the GTK entry has the keyboard focus', await probe.wait((l) => l.kind === 'ready', 20), probe.lines.slice(-2));
        // Not a click, which could land on another window or the desktop where the window
        // manager places the probe.
        await page.focus('#overlayInput');
        await sleep(500);

        await page.keyboard.type('Hello, World!');
        await page.keyboard.press('Backspace');
        await page.keyboard.type('?');
        let want = 'Hello, World?';
        let got = await probe.wait((l) => l.kind === 'text' && l.text === want, 10);
        res.check('letters, shifted keys, punctuation, and Backspace reach the entry', got, probe.lastText()?.text);

        const cdp = await ctx.newCDPSession(page);
        await page.keyboard.type('äß');
        for (const stage of ['ㅎ', '한', '한ㄱ', '한글']) {
            await cdp.send('Input.imeSetComposition', { text: stage, selectionStart: stage.length, selectionEnd: stage.length });
            await sleep(80);
        }
        await cdp.send('Input.insertText', { text: '한글' });
        want = 'Hello, World?äß한글';
        got = await probe.wait((l) => l.kind === 'text' && l.text === want, 10);
        res.check('characters off the layout and an IME commit reach the entry once each', got, probe.lastText()?.text);

        if (!x11) {
            const protocol = readFileSync(probe.protocolLog, 'utf8');
            res.check('GTK enables zwp_text_input_v3 and reports its cursor rectangle',
                /zwp_text_input_v3#?@?\d*\.enable\(\)/.test(protocol) && /zwp_text_input_v3#?@?\d*\.set_cursor_rectangle\(/.test(protocol),
                protocol.split('\n').filter((l) => l.includes('zwp_text_input')).slice(-2));
        }

        await sleep(500);
        const caret = probe.lastText()?.caret ?? [];
        const overlay = await overlayCaret(page);
        if (!overlay) {
            res.check("the overlay's caret sits on the entry's caret", false, 'no overlay');
            return;
        }
        const [ox, oy, line] = overlay;
        // From elsewhere first, its report waited out: a pointer an earlier run left on the
        // same spot moves nowhere and reports nothing.
        const away = probe.lines.length;
        await page.mouse.move(ox + 41, oy + line / 2 + 41);
        await probe.wait((l) => l.kind === 'pointer', 2, away);
        await sleep(100);
        const from = probe.lines.length;
        await page.mouse.move(ox + 1, oy + line / 2);
        // Where the pointer came to rest: a crossing reports the move from elsewhere late.
        let at = await probe.wait((l) => l.kind === 'pointer', 5, from);
        await sleep(300);
        at = probe.lines.slice(from).filter((l) => l.kind === 'pointer').pop() ?? at;
        const [cx, cy, ch] = caret;
        const near = at !== null && Math.abs((at.x ?? -1e9) - cx) <= 3 && (at.y ?? -1e9) >= cy - 2 && (at.y ?? 1e9) <= cy + ch + 2;
        res.check("the pointer moved to the overlay's caret lands on the entry's caret", near,
            { pointer: at && [at.x, at.y], caret, overlay: overlay.map(Math.round) });
        // Where the window's surface lies: the caret drawn in it and the overlay's, a few
        // pixels apart where the surface sits at the origin, as GTK's line is taller than Pango's.
        if (wm) res.check("the window's surface lies away from the layout's origin", line > 0 && (Math.abs(ox - cx) > 10 || Math.abs(oy - cy) > 10), { caret, overlay: overlay.map(Math.round) });

        await ctx.close();
        const [, late] = await openPage(browser, url, mode);
        await sleep(1000);
        const joined = await overlayCaret(late);
        res.check("a page joining later puts its overlay's caret there too", joined !== null && joined[2] > 0 && Math.abs(joined[0] - ox) <= 1 && Math.abs(joined[1] - oy) <= 1,
            { joined: joined?.map(Math.round), overlay: overlay.map(Math.round) });

        if (bus) {
            res.check('the page holds the caret while the entry has the focus', Boolean(await serverCaret(late)));
            other = new Probe(bus, `${label}-inaccessible`, true, false);
            // The window manager gives a window that maps the focus.
            res.check('a window that is no accessible application takes the focus', await other.wait((l) => l.kind === 'ready', 10));
            let held: unknown = true;
            for (const until = Date.now() + 5000; held && Date.now() < until; await sleep(100)) held = await serverCaret(late);
            res.check('the caret is withdrawn as the entry loses the focus', held === null, held);
            const back = probe.lines.length;
            res.check('the entry takes the focus back', await probe.activate(bus.display) && await probe.wait((l) => l.kind === 'ready', 10, back));
            let again: number[] | null = null;
            for (const until = Date.now() + 5000; Date.now() < until; await sleep(100)) {
                if (await serverCaret(late)) {
                    again = await overlayCaret(late);
                    break;
                }
            }
            res.check("the caret comes back with the focus, where it was", again !== null && Math.abs(again[0] - ox) <= 1 && Math.abs(again[1] - oy) <= 1,
                { again: again?.map(Math.round), overlay: overlay.map(Math.round) });
        }
    } finally {
        other?.stop();
        probe.stop();
        decoy?.stop();
        await browser.close();
        await host.stop();
        bus?.stop();
    }
}

/**
 * A Chromium `contenteditable` editor in an X11 session. The focus stays on the editable root
 * and the caret moves come from the paragraph the caret is in, so the caret the page holds is
 * compared with the one the editor draws in the first paragraph, on a line of its own, and in
 * a second paragraph. A server started again under the editor hears of no focus, which the
 * editor already has, and follows its caret as well.
 * @param res The checks.
 * @param host The server's host.
 */
async function runEditor(res: Checks, host: Host): Promise<void> {
    const bus = await A11yBus.start('x11-editor');
    if (typeof bus === 'string') {
        res.check('the session runs an accessibility bus', false, bus);
        return;
    }
    const env = { ...process.env, DISPLAY: bus.display, DBUS_SESSION_BUS_ADDRESS: bus.session };
    spawnSync('dbus-send', ['--session', '--print-reply', '--dest=org.a11y.Bus', '/org/a11y/bus', 'org.freedesktop.DBus.Properties.Set',
        'string:org.a11y.Status', 'string:IsEnabled', 'variant:boolean:true'], { env, timeout: 5000 });
    const app = await chromium.launch({
        headless: false, executablePath: process.env.E2E_CHROME || undefined, env,
        args: [...BROWSER_ARGS, '--force-renderer-accessibility', '--ozone-platform=x11', '--window-position=40,60', '--window-size=800,500'],
    });
    let browser: Browser | null = null;
    try {
        const editor = await (await app.newContext({ viewport: null })).newPage();
        await editor.setContent('<title>pn-editor</title><body style="margin:60px;font:20px monospace"><div contenteditable style="outline:0"><p>x</p></div>');
        const found = spawnSync('xdotool', ['search', '--sync', '--onlyvisible', '--name', 'pn-editor'], { encoding: 'utf8', env, timeout: 10_000 }).stdout?.trim().split('\n').pop();
        res.check('the editor is on the display', found);
        spawnSync('xdotool', ['windowfocus', '--sync', found ?? ''], { env, timeout: 5000 });
        await editor.click('p');
        await sleep(500);

        let page: Page | null = null;
        for (const [where, keys, text, want] of [
            ['in its first paragraph', [], 'abc', 'xabc'],
            ['on a new line of it', ['Shift+Enter'], 'de', 'xabc\nde'],
            ['in a second paragraph', ['Enter'], 'fgh', 'xabc\nde\n\nfgh'],
            ['once the server started again', null, 'ij', 'xabc\nde\n\nfghij'],
        ] as const) {
            if (!page || !keys) {
                await browser?.close();
                await host.stop();
                const { url } = await host.start({ label: 'x11-editor', env: { SELKIES_ATSPI_CARET: 'true', DBUS_SESSION_BUS_ADDRESS: bus.session } });
                browser = await launchChromium();
                const [, opened, flowing] = await openPage(browser, url, 'websockets');
                res.check('video flowing', flowing);
                page = opened;
                await page.focus('#overlayInput');
                await sleep(500);
            }
            for (const key of keys ?? []) await page.keyboard.press(key);
            await page.keyboard.type(text, { delay: 60 });
            let drawn: unknown = null;
            let held: unknown = null;
            let near = false;
            for (const until = Date.now() + 5000; !near && Date.now() < until; await sleep(100)) {
                drawn = await editor.evaluate((): number[] | null => {
                    const range = getSelection()?.getRangeAt(0).cloneRange();
                    if (!range || range.startOffset === 0) return null;
                    range.setStart(range.startContainer, range.startOffset - 1);
                    const box = range.getBoundingClientRect();
                    return [screenX + (outerWidth - innerWidth) / 2 + box.right, screenY + outerHeight - innerHeight + box.top, box.height];
                });
                held = await serverCaret(page);
                const caret = fields(held);
                near = Array.isArray(drawn) && Math.abs((numberOr(caret.x) ?? -1e9) - Number(drawn[0])) <= 3 && Math.abs((numberOr(caret.y) ?? -1e9) - Number(drawn[1])) <= 4;
            }
            const typed = await editor.innerText('div');
            res.check(`the page holds the editor's caret ${where}`, near && typed.trimEnd() === want, { held, drawn, typed });
        }
    } finally {
        await app.close();
        await browser?.close();
        await host.stop();
        bus.stop();
    }
}

for (const which of ['ws', 'wr', 'wm', 'x11', 'x11-wr', 'x11-editor']) {
    test(which, async () => {
        const mode = which.endsWith('wr') ? 'webrtc' : 'websockets';
        const x11 = which.startsWith('x11');
        const res = new Checks(`${x11 ? 'x11' : 'wayland'}-text-caret-${which.replace(/^x11-?/, '') || 'ws'}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            if (which === 'x11-editor') await runEditor(res, host);
            else await run(res, host, mode, which === 'wm' || x11, x11);
        } finally {
            await host.close();
        }
        res.finish();
    });
}
