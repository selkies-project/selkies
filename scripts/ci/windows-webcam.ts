/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The webcam from end to end on a machine that has none: one browser plays four
 * fields of color as its webcam and sends it to the server's page, and another
 * one, an application like any, opens the camera the server makes of it and
 * looks at the fields. Once the page is closed, the camera has to go.
 *
 * An opening that gets no answer is given up after a while and tried anew, first
 * by another page of the application and then by another application, so that the
 * log says who gets one. The second page's counts, with a warning; the other
 * application's does not.
 *
 * Nothing but Node and the browser is needed, and no other file of ours: the
 * machine it runs on has the scripts of this folder alone.
 *
 * Usage: node windows-webcam.ts <browser> <address of the page> <name of the camera> <new picture>
 *   WEBCAM_CHECK_USER, WEBCAM_CHECK_PASSWORD: the page's
 * @module
 */
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [program, address, camera, picture] = process.argv.slice(2);
if (!picture) throw new Error('usage: node windows-webcam.ts <browser> <address> <camera> <picture>');

const WIDTH = 1280;
const HEIGHT = 720;
// Each field as the webcam has it (BT.601, 16 to 235), and as a screen shows it
const FIELDS = [
    { name: 'red', at: [0.25, 0.25], yuv: [81, 90, 240], rgb: [255, 0, 0] },
    { name: 'green', at: [0.75, 0.25], yuv: [145, 54, 34], rgb: [0, 255, 0] },
    { name: 'blue', at: [0.25, 0.75], yuv: [41, 240, 110], rgb: [0, 0, 255] },
    { name: 'yellow', at: [0.75, 0.75], yuv: [210, 16, 146], rgb: [255, 255, 0] },
];
// What two encodings and a scaling may take from a color; the fields are 255 apart
const NEAR = 40;
// The seconds one opening of the camera may take
const PATIENCE = 20;

const folder = mkdtempSync(join(tmpdir(), 'selkies-webcam-'));
const closers: (() => Promise<void> | void)[] = [];
const sleep = (ms: number): Promise<null> => new Promise((done) => { setTimeout(() => done(null), ms).unref(); });
/** What the page has written to its console. */
let said: string[] = [];

/** The member `name` of a value whose shape is not known. */
const member = (value: unknown, name: string): unknown => (typeof value === 'object' && value !== null ? Reflect.get(value, name) : undefined);
const list = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);
const text = (value: unknown): string => (typeof value === 'string' ? value : JSON.stringify(value) ?? '');

/** What `found` finds, asked for until it is there. */
async function waitFor<T>(what: string, seconds: number, found: () => Promise<T> | T): Promise<NonNullable<T>> {
    const until = Date.now() + seconds * 1000;
    for (;;) {
        // What a browser is asked may never be answered, as by a camera without a picture
        const asked = Promise.resolve(found());
        asked.catch(() => {});
        const got = await Promise.race([asked, sleep(Math.max(until - Date.now(), 1000))]);
        if (got) return got;
        if (Date.now() > until) throw new Error(`not within ${seconds} s: ${what}`);
        await sleep(250);
    }
}

/** A webcam's film of the fields: two frames, which the browser plays over and over. */
function film(): string {
    const plane = (width: number, height: number, part: number): Buffer => {
        const bytes = Buffer.alloc(width * height);
        for (let y = 0; y < height; y++) {
            const row = y < height / 2 ? 0 : 2;
            bytes.fill(FIELDS[row].yuv[part], y * width, y * width + width / 2);
            bytes.fill(FIELDS[row + 1].yuv[part], y * width + width / 2, (y + 1) * width);
        }
        return bytes;
    };
    const frame = [Buffer.from('FRAME\n'), plane(WIDTH, HEIGHT, 0), plane(WIDTH / 2, HEIGHT / 2, 1), plane(WIDTH / 2, HEIGHT / 2, 2)];
    const file = join(folder, 'fields.y4m');
    writeFileSync(file, Buffer.concat([Buffer.from(`YUV4MPEG2 W${WIDTH} H${HEIGHT} F30:1 Ip A1:1 C420jpeg\n`), ...frame, ...frame]));
    return file;
}

/** One page of a browser, over the browser's own protocol. */
interface Tab {
    send: (method: string, params?: Record<string, unknown>) => Promise<unknown>;
    /** What an expression comes to in the page. */
    evaluate: (expression: string) => Promise<unknown>;
    log: string[];
}

/** The page whose protocol is served at `url`. */
async function connect(url: string): Promise<Tab> {
    const socket = new WebSocket(url);
    await new Promise<void>((done, failed) => {
        socket.onopen = () => done();
        socket.onerror = () => failed(new Error(`no answer at ${url}`));
    });
    const waiting = new Map<unknown, { done: (result: unknown) => void; failed: (error: Error) => void }>();
    const log: string[] = [];
    let last = 0;
    socket.onmessage = ({ data }) => {
        const message: unknown = JSON.parse(text(data));
        if (member(message, 'method') === 'Runtime.consoleAPICalled') {
            const words = list(member(member(message, 'params'), 'args'));
            log.push(words.map((word) => text(member(word, 'value') ?? member(word, 'description') ?? '')).join(' '));
        }
        const id = member(message, 'id');
        const answer = waiting.get(id);
        waiting.delete(id);
        const error = member(message, 'error');
        if (error) answer?.failed(new Error(text(member(error, 'message'))));
        else answer?.done(member(message, 'result'));
    };
    socket.onclose = () => { for (const { failed } of waiting.values()) failed(new Error('the browser is gone')); };
    const send: Tab['send'] = (method, params = {}) => new Promise((done, failed) => {
        waiting.set(++last, { done, failed });
        socket.send(JSON.stringify({ id: last, method, params }));
    });
    const evaluate: Tab['evaluate'] = async (expression) => {
        const answer = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
        const thrown = member(answer, 'exceptionDetails');
        if (thrown) throw new Error(text(member(member(thrown, 'exception'), 'description') ?? member(thrown, 'text')));
        return member(member(answer, 'result'), 'value');
    };
    return { send, evaluate, log };
}

/** A running browser. */
interface Browser {
    page: Tab;
    /** Close its page, and open another one at `url`. */
    renew: (url: string) => Promise<Tab>;
    close: () => Promise<void>;
}

/** A browser of its own profile, which says yes where a user is asked for a camera. */
async function browser(name: string, args: string[] = []): Promise<Browser> {
    const profile = join(folder, name);
    const child = spawn(program, [
        '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run',
        '--no-default-browser-check', '--do-not-de-elevate', '--ignore-certificate-errors',
        '--use-fake-ui-for-media-stream', '--autoplay-policy=no-user-gesture-required', ...args, 'about:blank',
    ], { stdio: 'ignore' });
    const ended = new Promise<void>((done) => {
        child.once('exit', () => done());
        child.once('error', () => done());
    });
    const tabs: Tab[] = [];
    const close = async (): Promise<void> => {
        tabs[0]?.send('Browser.close').catch(() => {});
        await Promise.race([ended, sleep(5000)]);
        child.kill('SIGKILL');
    };
    closers.push(close);
    const port = await waitFor(`${name} starts`, 60, () => {
        try { return readFileSync(join(profile, 'DevToolsActivePort'), 'utf8').split('\n')[0]; } catch { return null; }
    });
    const answer = await fetch(`http://127.0.0.1:${port}/json/list`);
    const target = list(await answer.json()).find((one) => member(one, 'type') === 'page');
    let shown = member(target, 'id');
    const take = async (one: unknown): Promise<Tab> => {
        const page = await connect(text(member(one, 'webSocketDebuggerUrl')));
        tabs.unshift(page);
        await page.send('Runtime.enable');
        return page;
    };
    const renew = async (url: string): Promise<Tab> => {
        // The new one first: a browser ends with its last page
        const made = await fetch(`http://127.0.0.1:${port}/json/new?${encodeURIComponent(url)}`, { method: 'PUT' });
        const next: unknown = await made.json();
        await fetch(`http://127.0.0.1:${port}/json/close/${text(shown)}`);
        shown = member(next, 'id');
        return take(next);
    };
    return { page: await take(target), renew, close };
}

// What the application runs in its page

/** The names of the cameras there are. */
const CAMERAS = `navigator.mediaDevices.enumerateDevices().then((all) => all.filter((d) => d.kind === 'videoinput').map((d) => d.label))`;

/** Open the camera whose name starts with `name`, and play it. What it waits in is the page's \`waits\`. */
const OPEN = `async (name) => {
    window.waits = 'enumerateDevices';
    const device = (await navigator.mediaDevices.enumerateDevices()).find((d) => d.kind === 'videoinput' && d.label.startsWith(name));
    if (!device) return false;
    waits = 'getUserMedia';
    const stream = await navigator.mediaDevices.getUserMedia({ video: { deviceId: { exact: device.deviceId } } });
    window.track = stream.getVideoTracks()[0];
    window.film = document.createElement('video');
    film.muted = true;
    film.srcObject = stream;
    waits = 'play';
    await film.play();
    waits = 'nothing';
    const { width, height, frameRate } = track.getSettings();
    return device.label + ', ' + width + 'x' + height + ' at ' + Math.round(frameRate);
}`;

/** Where an opening without an answer stands. */
const WAITS = `waits + (window.track ? ', its track ' + track.readyState + (track.muted ? ' and muted' : '') + ', ' + film.getVideoPlaybackQuality().totalVideoFrames + ' pictures' : '')`;

/** The colors at the places `at` of what plays, and the whole as a picture. */
const LOOK = `async (at) => {
    const canvas = new OffscreenCanvas(film.videoWidth, film.videoHeight);
    const pen = canvas.getContext('2d');
    pen.drawImage(film, 0, 0);
    const colors = at.map(([x, y]) => [...pen.getImageData(Math.floor(x * canvas.width), Math.floor(y * canvas.height), 1, 1).data].slice(0, 3));
    const bytes = new Uint8Array(await (await canvas.convertToBlob()).arrayBuffer());
    let text = '';
    for (const byte of bytes) text += String.fromCharCode(byte);
    return { colors, png: btoa(text) };
}`;

/** The time as the log of the camera's source has it. */
const clock = (): string => new Date().toISOString().slice(11, 23);

/** What the camera is that `tab` of `who` opens, or null where it has no answer in time. */
async function open(tab: Tab, who: string): Promise<string | null> {
    console.log(`${clock()} ${who} opens the camera`);
    const asked = tab.evaluate(`(${OPEN})(${JSON.stringify(camera)})`);
    asked.catch(() => {});
    const answer = await Promise.race([asked, sleep(PATIENCE * 1000)]);
    if (answer === false) throw new Error(`the camera went before ${who} opened it`);
    if (answer !== null) {
        console.log(`${clock()} ${who} has it`);
        return text(answer);
    }
    const waits = await Promise.race([tab.evaluate(WAITS), sleep(2000)]).catch((error: unknown) => member(error, 'message'));
    console.log(`${clock()} ${who} has no answer within ${PATIENCE} s; it waits in ${text(waits ?? 'a page that does not answer')}`);
    return null;
}

async function run(): Promise<void> {
    const sender = await browser('sender', ['--use-fake-device-for-media-stream', `--use-file-for-fake-video-capture=${film()}`]);
    said = sender.page.log;
    const page = new URL(address);
    page.username = encodeURIComponent(process.env.WEBCAM_CHECK_USER ?? '');
    page.password = encodeURIComponent(process.env.WEBCAM_CHECK_PASSWORD ?? '');
    await sender.page.send('Page.navigate', { url: page.href });

    // A page may ask for a camera where it comes from this computer
    const room = createServer((_, answer) => { answer.setHeader('Content-Type', 'text/html').end('<!doctype html><title>An application</title>'); });
    await new Promise<void>((done) => { room.listen(0, '127.0.0.1', done); });
    closers.push(() => { room.close(); });
    const place = `http://127.0.0.1:${text(member(room.address(), 'port'))}/`;
    const ready = (tab: Tab): Promise<unknown> => waitFor('the page of the application', 10, () => tab.evaluate('isSecureContext && document.title'));
    const application = await browser('application');
    let tab = application.page;
    await tab.send('Page.navigate', { url: place });
    await ready(tab);

    const began = Date.now();
    let seen: unknown[] = [];
    await waitFor('an application finds the camera', 60, async () => {
        seen = list(await tab.evaluate(CAMERAS));
        return seen.some((name) => text(name).startsWith(camera));
    }).catch((error: unknown) => { throw new Error(`${text(member(error, 'message'))}; it finds ${JSON.stringify(seen)}`); });
    console.log(`${clock()} the camera is in the list after ${((Date.now() - began) / 1000).toFixed(1)} s`);

    let opened = await open(tab, 'the application');
    if (!opened) {
        tab = await application.renew(place);
        await ready(tab);
        opened = await open(tab, 'a second page of the application');
        if (!opened) {
            const other = await browser('other');
            await other.page.send('Page.navigate', { url: place });
            await ready(other.page);
            const third = await open(other.page, 'another application');
            throw new Error(`neither page of an application gets an answer from the camera; another application ${third ? 'does' : 'gets none either'}`);
        }
        console.log('::warning::The first opening of the camera got no answer, and a second page opened it: the lines of the check say what the first one waited in');
    }
    console.log(`ok: an application opens the camera: ${opened}`);

    let shown: unknown;
    const color = (field: number): number[] => list(list(member(shown, 'colors'))[field]).map(Number);
    try {
        await waitFor('the fields are in its picture', 20, async () => {
            shown = await tab.evaluate(`(${LOOK})(${JSON.stringify(FIELDS.map((field) => field.at))})`);
            return FIELDS.every(({ rgb }, field) => rgb.every((part, i) => Math.abs(color(field)[i] - part) <= NEAR));
        });
    } finally {
        const png = member(shown, 'png');
        if (typeof png === 'string') writeFileSync(picture, Buffer.from(png, 'base64'));
        console.log(`its colors: ${FIELDS.map(({ name }, field) => `${name} ${color(field).join(',')}`).join('; ')}`);
    }
    console.log("ok: the page's webcam is in its picture");

    await sender.close();
    await waitFor('the camera goes with the page', 30, async () => !list(await tab.evaluate(CAMERAS)).some((name) => text(name).startsWith(camera)));
    console.log(`ok: the camera goes with the page; the application's track is ${text(await tab.evaluate('track.readyState'))}`);
}

try {
    await run();
} catch (error) {
    console.log(`not so: ${text(member(error, 'message'))}\nThe page says:\n${said.slice(-20).join('\n')}`);
    process.exitCode = 1;
} finally {
    for (const close of closers) await close();
    try { rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); } catch { /* a browser may hold a file yet */ }
}
process.exit();
