/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Selkies' web client on real browsers BrowserStack runs: each case opens the page a server on
// this machine serves over HTTPS through the BrowserStack Local tunnel (iOS Safari, which takes
// no certificate of the run's own, through a public Cloudflare one), waits for the stream,
// then presses a button over the middle of the page and, on a desktop, a key, and checks the X
// display received them where they were made. One server and display per transport, and one
// browser on each at a time, so the input a case reads back is its own.
//
//   BROWSERSTACK_USERNAME=... BROWSERSTACK_ACCESS_KEY=... BROWSERSTACK_LOCAL=/path/to/BrowserStackLocal \
//     node tests/browserstack/smoke.ts
//
// CLOUDFLARED names the public tunnel's binary, which only the iOS case needs. SELKIES_TEST_SERVER
// names the server (`selkies` on PATH otherwise), SELKIES_WEB_ROOT a web client
// it serves in place of its own (scripts/ci/build-web.sh writes dist/web), BROWSERSTACK_DISPLAYS the X
// displays the WebSockets and WebRTC servers capture (":99,:98"), BROWSERSTACK_CASES a subset of
// the cases ("websockets:edge-windows,..."), and BROWSERSTACK_OUT where the report, the
// screenshots and the server logs go (browserstack-out).

import type { ChildProcess } from 'node:child_process';
import { appendFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { remote } from 'webdriverio';
import { fields, numberOr } from '../../web/selkies-web-core/lib/narrow.ts';
import * as stack from './stack.ts';

type Mode = 'websockets' | 'webrtc';

interface Platform {
  caps: WebdriverIO.Capabilities;
  // The session drives a touch screen, and has no keyboard to type with
  touch: boolean;
  // Safari takes the self-signed certificate only through BrowserStack's own command, after
  // the warning has loaded
  safari: boolean;
  // Reached through the public tunnel: iOS Safari stops at the self-signed certificate's warning,
  // which no capability or tap gets past
  public?: boolean;
  // Taps at screen points through the driver's own tap: iOS's driver runs W3C actions only in the
  // native context, where a page's element is unknown, and its translation of a page's points into
  // the screen's misses by the toolbar below the page
  nativeTap?: boolean;
}

const PLATFORMS: Record<string, Platform> = {
  'edge-windows': {
    caps: { browserName: 'MicrosoftEdge', browserVersion: 'latest', 'bstack:options': { os: 'Windows', osVersion: '11' } },
    touch: false,
    safari: false,
  },
  'safari-macos': {
    caps: { browserName: 'safari', 'bstack:options': { os: 'OS X', osVersion: 'Golden Gate' } },
    touch: false,
    safari: true,
  },
  'chrome-android': {
    caps: { browserName: 'chrome', 'bstack:options': { deviceName: 'Google Pixel 11', osVersion: '17.0', realMobile: true } },
    touch: true,
    safari: false,
  },
  'safari-ios': {
    caps: { browserName: 'safari', 'bstack:options': { deviceName: 'iPhone 17', osVersion: '26', realMobile: true } },
    touch: true,
    safari: false,
    public: true,
    nativeTap: true,
  },
  // Samsung Keyboard, which on a Galaxy Z Fold leaves a field on the VirtualKeyboard API's manual policy down
  'chrome-samsung': {
    caps: { browserName: 'chrome', 'bstack:options': { deviceName: 'Samsung Galaxy S24', osVersion: '14.0', realMobile: true } },
    touch: true,
    safari: false,
  },
};

// WebRTC runs with the server's default ICE servers and no relay, so a case needs a direct path
// between the runner and the browser's network, which no session on BrowserStack's Pixel found
const CASES: { mode: Mode; platform: string }[] = [
  { mode: 'websockets', platform: 'edge-windows' },
  { mode: 'websockets', platform: 'safari-macos' },
  { mode: 'websockets', platform: 'chrome-android' },
  { mode: 'websockets', platform: 'chrome-samsung' },
  { mode: 'websockets', platform: 'safari-ios' },
  { mode: 'webrtc', platform: 'edge-windows' },
  { mode: 'webrtc', platform: 'safari-macos' },
  { mode: 'webrtc', platform: 'safari-ios' },
];

const PORTS: Record<Mode, number> = { websockets: 8443, webrtc: 8444 };
// From the page load: the WebRTC server waits 5 s for a relay candidate before it answers
const STREAM_MS = 60_000;
const INPUT_MS = 8_000;
// How long an on-screen keyboard takes to come up or go down, and how much of the viewport it takes at least
const KEYBOARD_MS = 1_500;
const KEYBOARD_PX = 100;
// How far from the middle of the screen a press made over the middle of the page may land
const CENTER_SLACK = 0.05;
// The client's long press (LONG_PRESS_MS in web/selkies-web-core/lib/input.ts): a lift its page
// handles this long after the touch comes after the long press's right click (#565)
const LONG_PRESS_MS = 750;

// A plain script, not a promise: Safari's driver returns one unresolved. The first read starts a
// trail of what the player did, which a press of Play Stream that did not hold is read from.
const STATE = `if (!window.__smokePlayer) { window.__smokePlayer = [];
  for (const t of ['play', 'playing', 'pause', 'waiting', 'loadedmetadata'])
    document.addEventListener(t, () => window.__smokePlayer.push(Math.round(performance.now()) + ' ' + t), true);
  document.addEventListener('click', (e) => window.__smokePlayer.push(Math.round(performance.now()) + ' click '
    + (e.target.id || e.target.tagName) + (e.isTrusted ? '' : ' untrusted')), true); }
const v = document.querySelector('#videoStream') || document.querySelector('video');
return { secure: window.isSecureContext, decoder: typeof VideoDecoder,
  chunks: typeof window.videoChunksReceived === 'number' ? window.videoChunksReceived : null,
  fps: window.fps || 0, video: v ? [v.readyState, v.videoWidth, v.videoHeight] : null,
  paused: v ? v.paused : null, time: v ? v.currentTime : null,
  play: (b => !!b && !b.classList.contains('hidden') && b.offsetParent !== null)(document.querySelector('#playButton')) };`;

// What a failed case reports from the page: the client's status, whether its Play Stream button
// is up, the video's source, and what a script's own play() of the video gets
const DIAGNOSE = `const v = document.querySelector('#videoStream') || document.querySelector('video');
const b = document.querySelector('#playButton');
if (v && !window.__smokePlay) { window.__smokePlay = 'pending';
  v.play().then(() => { window.__smokePlay = 'played'; }, (e) => { window.__smokePlay = e.name; }); }
return { status: (document.querySelector('#status') || {}).textContent || null,
  playButton: b ? b.className || 'shown' : 'none', muted: v ? v.muted : null,
  tracks: v && v.srcObject ? v.srcObject.getTracks().map((t) => t.kind + ':' + t.readyState).join(' ') : null,
  play: window.__smokePlay || null, player: (window.__smokePlayer || []).slice(-20) };`;

const VIEWPORT_HEIGHT = 'return window.visualViewport ? window.visualViewport.height : window.innerHeight;';

// A button over the stream whose tap gives a hidden field the VirtualKeyboard API's manual policy,
// focuses it and asks for the keyboard
const MANUAL_KEYBOARD = `const field = document.createElement('input');
field.type = 'search';
field.style.cssText = 'position:absolute;left:-9999px;top:-9999px;width:1px;height:1px;opacity:0';
field.setAttribute('virtualkeyboardpolicy', 'manual');
const button = document.createElement('button');
button.id = 'smoke-manual-keyboard';
button.textContent = 'Keyboard';
button.style.cssText = 'position:fixed;left:16px;top:16px;width:120px;height:56px;z-index:9999';
button.addEventListener('click', () => { field.focus({ preventScroll: true }); navigator.virtualKeyboard?.show(); });
field.addEventListener('blur', () => navigator.virtualKeyboard?.hide());
document.body.append(field, button);`;

// How often a case presses Play Stream: Safari can pause a player again after the press that
// started it, and the button is then up for the user to press again
const PLAY_PRESSES = 3;

// Counts of the events the page gets while the case presses, so a press that reaches the page
// but not the display reads apart from one the driver never made
const COUNT_INPUT = `window.__smokeInput = {};
for (const t of ['touchstart', 'touchend', 'pointerdown', 'pointerup', 'mousedown', 'keydown'])
  document.addEventListener(t, (e) => { window.__smokeInput[t] = (window.__smokeInput[t] || 0) + 1;
    if (t === 'touchstart' || t === 'mousedown') { window.__smokeTouchAt = e.timeStamp; window.__smokeTouchWall = Date.now();
      const el = e.target; window.__smokeInput.target = el.id || String(el.className || '').slice(0, 40) || el.tagName; }
    if (t === 'touchend') { window.__smokeInput.heldMs = Math.round(e.timeStamp - window.__smokeTouchAt);
      window.__smokeInput.handledMs = Date.now() - window.__smokeTouchWall; } }, true);`;
const INPUT_COUNTS = `return JSON.stringify(window.__smokeInput || {});`;

interface State {
  secure: boolean;
  decoder: string;
  chunks: number | null;
  fps: number;
  video: [number, number, number] | null;
  paused: boolean | null;
  time: number | null;
  // The client's Play Stream button, over the page while playback waits for a gesture
  play: boolean;
}

/** A number, or null where the page had none. */
const numberOrNull = (value: unknown): number | null => numberOr(value) ?? null;
/** A boolean, or null where the page had none. */
const booleanOrNull = (value: unknown): boolean | null => typeof value === 'boolean' ? value : null;

/**
 * What STATE returned, checked field by field.
 * @param value The script's result.
 * @returns The page's state.
 * @throws Error where the script returned no state.
 */
function readState(value: unknown): State {
  const f = fields(value);
  if (typeof f.secure !== 'boolean' || typeof f.decoder !== 'string' || typeof f.play !== 'boolean') {
    throw new Error(`the page returned no state: ${JSON.stringify(value)}`);
  }
  const video = Array.isArray(f.video) ? f.video.map(numberOrNull) : null;
  return {
    secure: f.secure,
    decoder: f.decoder,
    chunks: numberOrNull(f.chunks),
    fps: numberOr(f.fps) ?? 0,
    video: video && video.length === 3 && video.every((n) => n !== null) ? [video[0], video[1], video[2]] : null,
    paused: booleanOrNull(f.paused),
    time: numberOrNull(f.time),
    play: f.play,
  };
}

interface Result {
  mode: Mode;
  platform: string;
  ok: boolean;
  stream: string;
  input: string;
  keyboard: string;
  note: string;
}

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set`);
  return value;
}

const pause = (ms: number) => new Promise((r) => setTimeout(r, ms));

function streaming(mode: Mode, prev: State | undefined, now: State): boolean {
  if (!now.secure || now.fps <= 0) return false;
  if (mode === 'websockets') return prev?.chunks != null && now.chunks != null && now.chunks > prev.chunks;
  return now.video !== null && now.video[0] >= 2 && now.video[1] > 0 && now.paused === false
    && prev?.time != null && now.time != null && now.time > prev.time;
}

function describe(s: State | undefined): string {
  if (!s) return 'no page state';
  const video = s.video ? `video ${s.video[1]}x${s.video[2]} readyState ${s.video[0]}${s.paused ? ' paused' : ''}` : 'no video element';
  return `secure ${s.secure}, VideoDecoder ${s.decoder}, ${s.fps} fps, chunks ${s.chunks}, ${video}`;
}

function centered(e: stack.XEvent, size: [number, number]): boolean {
  return Math.abs(e.x - size[0] / 2) <= size[0] * CENTER_SLACK && Math.abs(e.y - size[1] / 2) <= size[1] * CENTER_SLACK;
}

async function runCase(mode: Mode, name: string, server: stack.Server, watcher: stack.XWatcher,
  ctx: { user: string; key: string; id: string; out: string; build: string; cloudflared?: string }): Promise<Result> {
  const platform = PLATFORMS[name];
  const result: Result = { mode, platform: name, ok: false, stream: '-', input: '-', keyboard: '-', note: '' };
  const logFrom = stack.logSize(server.log);
  const caps: WebdriverIO.Capabilities = {
    ...platform.caps,
    acceptInsecureCerts: true,
    'bstack:options': {
      ...platform.caps['bstack:options'],
      ...(platform.public ? {} : { local: true, localIdentifier: ctx.id }),
      projectName: 'selkies',
      buildName: ctx.build,
      sessionName: `${mode} ${name}`,
      idleTimeout: 120,
    },
  };
  let browser: WebdriverIO.Browser | undefined;
  let tunnel: ChildProcess | undefined;
  try {
    let origin = `https://${stack.HOST}:${server.port}`;
    if (platform.public) {
      if (!ctx.cloudflared) throw new Error('CLOUDFLARED is not set');
      ({ url: origin, proc: tunnel } = await stack.publicTunnel(ctx.cloudflared, server.port, ctx.out));
    }
    browser = await remote({ protocol: 'https', hostname: 'hub-cloud.browserstack.com', port: 443, path: '/wd/hub',
      user: ctx.user, key: ctx.key, capabilities: caps, logLevel: 'warn', connectionRetryTimeout: 300_000 });
    await browser.url(`${origin}/#token=${server.token}`);
    if (platform.safari) {
      await pause(2000);
      await browser.execute('browserstack_executor: {"action": "acceptSsl"}');
      await pause(3000);
    }

    const deadline = Date.now() + STREAM_MS;
    let prev: State | undefined;
    let now: State | undefined;
    let presses = 0;
    for (;;) {
      await pause(2000);
      prev = now;
      now = readState(await browser.execute(STATE));
      // Where the browser's autoplay policy holds playback for a gesture, the user's is a press
      // of the button the client shows for it
      if (now.play && presses < PLAY_PRESSES) {
        presses++;
        await (await browser.$('#playButton')).click();
        continue;
      }
      if (streaming(mode, prev, now)) break;
      if (Date.now() > deadline) {
        result.stream = `no stream in ${STREAM_MS / 1000} s: ${describe(now)}`;
        await browser.execute(DIAGNOSE);
        await pause(1500);
        result.stream += `; page ${JSON.stringify(await browser.execute(DIAGNOSE))}`;
        if (mode === 'webrtc') {
          const log = stack.logSince(server.log, logFrom);
          result.note = /rides (udp|tcp)/.test(log) ? 'an ICE path was found' : 'no ICE path between the runner and the browser';
        }
        return result;
      }
    }
    result.stream = describe(now) + (presses ? `, after ${presses === 1 ? 'the Play Stream gesture' : `${presses} Play Stream gestures`}` : '');

    const offset = platform.nativeTap ? await screenOffset(browser) : null;
    const overlay = await browser.$('#overlayInput');
    await browser.execute(COUNT_INPUT);
    const since = Date.now();
    // BrowserStack's driver holds a short tap anywhere from tens of milliseconds to a second
    if (platform.touch) {
      await tap(browser, offset, overlay);
    } else {
      await overlay.click();
    }
    const press = await watcher.wait(since, (e) => e.kind === 'ButtonPress' && (e.button === 1 || platform.touch), INPUT_MS);
    const size = await stack.screenSize(server.display);
    const counts = fields(JSON.parse(String(await browser.execute(INPUT_COUNTS))));
    const seen = { heldMs: numberOr(counts.heldMs), handledMs: numberOr(counts.handledMs) };
    const held = platform.touch ? `, a tap held ${seen.heldMs} ms and handled ${seen.handledMs} ms apart` : '';
    if (!press) {
      result.input = `no button press reached the display (${size[0]}x${size[1]}); the page got ${JSON.stringify(counts)}`;
      return result;
    }
    if (!centered(press, size)) {
      result.input = `button ${press.button} at ${press.x},${press.y}, not the middle of ${size[0]}x${size[1]}${held}`;
      return result;
    }
    result.input = `button ${press.button} at ${press.x},${press.y} of ${size[0]}x${size[1]}${held}`;
    if (press.button !== 1) {
      // A long press's right click, from a tap held or handled past the long press
      if (!(platform.touch && press.button === 3
        && Math.max(seen.heldMs ?? 0, seen.handledMs ?? 0) >= LONG_PRESS_MS)) return result;
      result.note = (seen.heldMs ?? 0) >= LONG_PRESS_MS ? 'a long press: the driver held the tap past it'
        : 'a long press: the page handled the lift past it (#565)';
    }
    if (!platform.touch) {
      const typed = Date.now();
      await browser.keys('q');
      // Xvfb repeats an XTEST press held past its delay, so one press or more
      const key = await watcher.wait(typed, (e) => e.kind === 'KeyPress', INPUT_MS);
      if (!key || key.keysym !== 'q') {
        result.input += key ? `; typed q, the display got ${key.keysym}`
          : `; typed q, no key reached the display; the page got ${String(await browser.execute(INPUT_COUNTS))}`;
        return result;
      }
      result.input += '; key q';
    } else {
      result.keyboard = await keyboard(browser, offset);
      if (!result.keyboard.startsWith('raised')) return result;
    }
    result.ok = true;
    return result;
  } catch (e) {
    result.note = String(e).split('\n')[0].slice(0, 300);
    return result;
  } finally {
    if (browser) {
      await browser.saveScreenshot(join(ctx.out, `${mode}-${name}.png`)).catch(() => undefined);
      const status = { status: result.ok ? 'passed' : 'failed', reason: result.ok ? 'streamed and took input' : `${result.stream} ${result.input} ${result.note}`.slice(0, 250) };
      await browser.execute(`browserstack_executor: ${JSON.stringify({ action: 'setSessionStatus', arguments: status })}`).catch(() => undefined);
      await browser.deleteSession().catch(() => undefined);
    }
    if (tunnel) stack.stop(tunnel);
  }
}

/**
 * Where the page sits among the screen's points, which the driver's own tap takes: a tap at the
 * middle of the screen and the position the page's pointerdown reports for it. The session gets a
 * press there.
 * @param browser The case's session.
 * @returns The screen point of the page's origin.
 */
async function screenOffset(browser: WebdriverIO.Browser): Promise<[number, number]> {
  await browser.execute('window.__smokeAt = null; document.addEventListener("pointerdown", (e) => { window.__smokeAt = { x: e.clientX, y: e.clientY }; }, { capture: true, once: true });');
  const screen = point(await browser.execute('return { x: screen.width / 2, y: screen.height / 2 };'));
  if (!screen) throw new Error('the page reported no screen size');
  await browser.execute('mobile: tap', { x: screen[0], y: screen[1] });
  await pause(1000);
  const at = point(await browser.execute('return window.__smokeAt;'));
  if (!at) throw new Error('a tap at the middle of the screen reached no page');
  return [screen[0] - at[0], screen[1] - at[1]];
}

/**
 * A page's `{ x, y }`.
 * @param value What the page returned.
 * @returns The point, or null where the page gave none.
 */
function point(value: unknown): [number, number] | null {
  const f = fields(value);
  const x = numberOr(f.x), y = numberOr(f.y);
  return x === undefined || y === undefined ? null : [x, y];
}

/**
 * A finger's tap on `target`.
 * @param browser The case's session.
 * @param offset The page's origin among the screen's points (`screenOffset`), where taps are at those points.
 * @param target What is tapped.
 */
async function tap(browser: WebdriverIO.Browser, offset: [number, number] | null, target: WebdriverIO.Element): Promise<void> {
  if (offset) {
    const at = point(await browser.execute('const r = arguments[0].getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 };', target));
    if (!at) throw new Error('the page gave no position for the tapped element');
    await browser.execute('mobile: tap', { x: at[0] + offset[0], y: at[1] + offset[1] });
    return;
  }
  await browser.action('pointer', { parameters: { pointerType: 'touch' } })
    .move({ origin: target }).down().pause(60).up().perform();
}

/**
 * Taps the dashboard's keyboard button and reads whether the on-screen keyboard came up, as the
 * visible viewport shrinking under it. The sequence of the VirtualKeyboard API's manual policy,
 * focus and `show()` is then tapped on a field of its own, for the engines where the button
 * leaves it out.
 * @param browser The case's session.
 * @param offset Where taps are at the screen's points, the page's origin among them (`tap`).
 * @returns What came up.
 */
async function keyboard(browser: WebdriverIO.Browser, offset: [number, number] | null): Promise<string> {
  const shrink = async (target: WebdriverIO.Element): Promise<number> => {
    const height = async (): Promise<number> => Number(await browser.execute(VIEWPORT_HEIGHT));
    const before = await height();
    await tap(browser, offset, target);
    await pause(KEYBOARD_MS);
    const after = await height();
    await browser.execute('if (document.activeElement) document.activeElement.blur();');
    await pause(KEYBOARD_MS);
    return Math.round(before - after);
  };
  const button = await browser.$('[data-virtual-keyboard-button]');
  if (!(await button.isExisting())) return 'no keyboard button';
  const shown = await shrink(button);
  await browser.execute(MANUAL_KEYBOARD);
  const manual = await shrink(await browser.$('#smoke-manual-keyboard'));
  return `${shown >= KEYBOARD_PX ? 'raised' : 'not raised'} by the button (viewport ${-shown} px); `
    + `the manual policy and show() ${manual >= KEYBOARD_PX ? 'raise it' : 'do not'} (${-manual} px)`;
}

function report(results: Result[], out: string): void {
  const rows = results.map((r) => `| ${r.mode} | ${r.platform} | ${r.ok ? 'pass' : 'FAIL'} | ${r.stream} | ${r.input} | ${r.keyboard} | ${r.note} |`);
  const table = ['| Transport | Browser | Result | Stream | Input | Keyboard | Note |', '| --- | --- | --- | --- | --- | --- | --- |', ...rows].join('\n');
  console.log(table);
  writeFileSync(join(out, 'report.json'), JSON.stringify(results, null, 1));
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `## BrowserStack\n\n${table}\n`);
}

async function main(): Promise<number> {
  const user = need('BROWSERSTACK_USERNAME');
  const key = need('BROWSERSTACK_ACCESS_KEY');
  const tunnelBinary = need('BROWSERSTACK_LOCAL');
  const binary = process.env.SELKIES_TEST_SERVER || 'selkies';
  const picked = process.env.BROWSERSTACK_CASES?.split(',').map((s) => s.trim()).filter(Boolean);
  const cases = CASES.filter((c) => !picked?.length || picked.includes(`${c.mode}:${c.platform}`));
  if (!cases.length) throw new Error(`BROWSERSTACK_CASES matches none of ${CASES.map((c) => `${c.mode}:${c.platform}`).join(', ')}`);
  const [wsDisplay, wrDisplay] = (process.env.BROWSERSTACK_DISPLAYS ?? ':99,:98').split(',');
  const displays: Record<Mode, string> = { websockets: wsDisplay, webrtc: wrDisplay };
  const out = resolve(process.env.BROWSERSTACK_OUT ?? 'browserstack-out');
  mkdirSync(out, { recursive: true });
  // The certificate's key and the tunnel's key file and log stay out of `out`, which CI uploads
  const work = mkdtempSync(join(tmpdir(), 'selkies-browserstack-'));
  const id = `selkies-${process.env.GITHUB_RUN_ID ?? 'local'}-${process.pid}-${Date.now()}`;
  const build = `selkies ${process.env.GITHUB_RUN_ID ? `run ${process.env.GITHUB_RUN_ID}` : 'local'}`;
  const modes = [...new Set(cases.map((c) => c.mode))];
  const servers: stack.Server[] = [];
  const watchers: stack.XWatcher[] = [];
  let tunnelUp = false;
  const cleanup = () => {
    watchers.forEach((w) => w.close());
    servers.forEach((s) => stack.stop(s.proc));
  };
  const abort = () => {
    if (tunnelUp) stack.tunnelStopSync(tunnelBinary, id);
    cleanup();
    rmSync(work, { recursive: true, force: true });
    process.exit(1);
  };
  process.once('SIGTERM', abort);
  process.once('SIGINT', abort);
  try {
    const tls = await stack.certificate(work);
    const ready: Partial<Record<Mode, [stack.Server, stack.XWatcher]>> = {};
    for (const mode of modes) {
      await stack.display(displays[mode]);
      const watcher = new stack.XWatcher(displays[mode]);
      watchers.push(watcher);
      const server = await stack.server(binary, mode, PORTS[mode], displays[mode], tls, work, out);
      servers.push(server);
      ready[mode] = [server, watcher];
    }
    await stack.tunnel(tunnelBinary, key, id, modes.map((m) => PORTS[m]), work);
    tunnelUp = true;
    const ctx = { user, key, id, out, build, cloudflared: process.env.CLOUDFLARED };
    const results: Result[] = [];
    // The transports side by side, each one's browsers in turn
    await Promise.all(modes.map(async (mode) => {
      const [server, watcher] = ready[mode]!;
      for (const c of cases.filter((k) => k.mode === mode)) {
        const r = await runCase(mode, c.platform, server, watcher, ctx);
        console.log(`${r.ok ? 'PASS' : 'FAIL'} ${mode} ${c.platform}: ${r.stream}; ${r.input}${r.note ? `; ${r.note}` : ''}`);
        results.push(r);
      }
    }));
    results.sort((a, b) => CASES.findIndex((c) => c.mode === a.mode && c.platform === a.platform)
      - CASES.findIndex((c) => c.mode === b.mode && c.platform === b.platform));
    report(results, out);
    const failed = results.filter((r) => !r.ok).length;
    console.log(`${results.length - failed} passed, ${failed} failed`);
    return failed ? 1 : 0;
  } finally {
    if (tunnelUp) await stack.tunnelStop(tunnelBinary, id);
    cleanup();
    rmSync(work, { recursive: true, force: true });
  }
}

process.exitCode = await main().catch((e) => {
  console.error(String(e));
  return 1;
});
