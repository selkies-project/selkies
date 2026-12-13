/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The runner's half of the BrowserStack smoke: the certificate the page is served with, an X
// display and a server per transport, a window on each display that records the input the
// server injects, the BrowserStack Local tunnel the remote browsers reach the servers by, and a
// public one for a device that trusts no certificate of the run's own.

import { execFile, execFileSync, spawn, type ChildProcess } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { appendFileSync, mkdirSync, openSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { request } from 'node:https';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { fields, oneOf, stringOr } from '../../web/selkies-web-core/lib/narrow.ts';

const run = promisify(execFile);
export const ROOT = fileURLToPath(new URL('../..', import.meta.url));
// BrowserStack sends Safari and iOS requests for localhost to this name, which resolves to the
// loopback address; the certificate names both
export const HOST = 'bs-local.com';

export async function certificate(dir: string): Promise<{ cert: string; key: string }> {
  const cert = join(dir, 'cert.pem');
  const key = join(dir, 'key.pem');
  await run('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes',
    '-days', '2', '-subj', `/CN=${HOST}`, '-addext', `subjectAltName=DNS:${HOST},DNS:localhost,IP:127.0.0.1`,
    '-keyout', key, '-out', cert]);
  return { cert, key };
}

// The sound server's address, which the servers' runtime directories of their own would hide
async function pulseServer(): Promise<string | undefined> {
  if (process.env.PULSE_SERVER) return process.env.PULSE_SERVER;
  const { stdout } = await run('pactl', ['info']);
  return /^Server String:\s*(.+)$/m.exec(stdout)?.[1];
}

export async function display(name: string): Promise<void> {
  await run(join(ROOT, 'scripts/ci/test-stack.sh'), [], { env: { ...process.env, E2E_DISPLAY: name } });
}

export async function screenSize(name: string): Promise<[number, number]> {
  const { stdout } = await run('xdpyinfo', ['-display', name]);
  const m = /dimensions:\s+(\d+)x(\d+) pixels/.exec(stdout);
  if (!m) throw new Error(`xdpyinfo gave no dimensions for ${name}`);
  return [Number(m[1]), Number(m[2])];
}

export interface Server {
  mode: string;
  port: number;
  display: string;
  log: string;
  proc: ChildProcess;
  // The run's controller token, which the page takes from its URL's fragment
  token: string;
}

// Over the run's own certificate, which names the loopback address
function answers(port: number, ca: string): Promise<boolean> {
  return new Promise((resolve) => {
    const req = request({ host: '127.0.0.1', port, path: '/api/status', ca, timeout: 2000 },
      (res) => { res.resume(); resolve(res.statusCode === 200); });
    req.on('error', () => resolve(false));
    req.on('timeout', () => { req.destroy(); resolve(false); });
    req.end();
  });
}

// A server from a clean environment, as the e2e tier starts one, so nothing the shell running
// the smoke sets reconfigures it, in secure mode with a controller token of the run's own, which
// is all a public tunnel to it lets in
export async function server(binary: string, mode: string, port: number, displayName: string,
  tls: { cert: string; key: string }, dir: string, logDir: string): Promise<Server> {
  const home = join(dir, `home-${mode}`);
  const runtime = join(dir, `run-${mode}`);
  mkdirSync(home, { recursive: true });
  mkdirSync(runtime, { recursive: true, mode: 0o700 });
  const token = randomBytes(24).toString('base64url');
  const tokens = join(dir, `tokens-${mode}.json`);
  writeFileSync(tokens, JSON.stringify({ [token]: { role: 'controller', slot: 1 } }), { mode: 0o600 });
  const pulse = await pulseServer();
  const env: Record<string, string> = {
    PATH: process.env.PATH ?? '/usr/bin:/bin',
    HOME: home,
    XDG_RUNTIME_DIR: runtime,
    DISPLAY: displayName,
    ...(pulse ? { PULSE_SERVER: pulse } : {}),
    SELKIES_PORT: String(port),
    SELKIES_MODE: mode,
    SELKIES_ENABLE_BASIC_AUTH: 'false',
    SELKIES_MASTER_TOKEN: randomBytes(24).toString('base64url'),
    SELKIES_TOKENS_FILE: tokens,
    // The page needs a secure context for WebCodecs
    SELKIES_ENABLE_HTTPS: 'true',
    SELKIES_HTTPS_CERT: tls.cert,
    SELKIES_HTTPS_KEY: tls.key,
    // Every frame encoded, so a still test screen still streams
    SELKIES_VIDEO_STREAMING_MODE: 'true',
    // A web client build of the tree's own in place of the one the server embeds
    ...(process.env.SELKIES_WEB_ROOT ? { SELKIES_WEB_ROOT: process.env.SELKIES_WEB_ROOT } : {}),
  };
  const log = join(logDir, `server-${mode}.log`);
  const out = openSync(log, 'w');
  // Any argument runs the server alone; a bare selkies is the standalone desktop
  const proc = spawn(binary, [`--mode=${mode}`], { env, stdio: ['ignore', out, out], detached: true });
  const ca = readFileSync(tls.cert, 'utf8');
  const deadline = Date.now() + 75_000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) throw new Error(`the ${mode} server exited during startup; see ${log}`);
    if (await answers(port, ca)) return { mode, port, display: displayName, log, proc, token };
    await new Promise((r) => setTimeout(r, 500));
  }
  proc.kill('SIGTERM');
  throw new Error(`the ${mode} server did not come up in time; see ${log}`);
}

export function stop(proc: ChildProcess): void {
  if (proc.exitCode === null && proc.pid) {
    try {
      process.kill(proc.pid, 'SIGTERM');
    } catch {
      // gone already
    }
  }
}

export function logSize(path: string): number {
  return statSync(path).size;
}

export function logSince(path: string, offset: number): string {
  return readFileSync(path).subarray(offset).toString();
}

export interface XEvent {
  at: number;
  kind: 'KeyPress' | 'ButtonPress';
  x: number;
  y: number;
  keysym?: string;
  button?: number;
}

// A window over the whole screen, mapped without a window manager: it gets the buttons pressed
// over it and, the focus following the pointer, the keys, each decoded the way an application
// decodes it
export class XWatcher {
  events: XEvent[] = [];
  private proc: ChildProcess;

  constructor(displayName: string) {
    this.proc = spawn('stdbuf', ['-oL', 'xev', '-display', displayName, '-geometry', '8192x4096+0+0',
      '-event', 'keyboard', '-event', 'button'], { stdio: ['ignore', 'pipe', 'ignore'] });
    let block: string[] = [];
    createInterface({ input: this.proc.stdout! }).on('line', (line) => {
      if (line.trim()) {
        block.push(line);
        return;
      }
      this.parse(block.join(' '));
      block = [];
    });
  }

  private parse(text: string): void {
    const kind = oneOf(/^(KeyPress|ButtonPress) event/.exec(text)?.[1], ['KeyPress', 'ButtonPress'] as const);
    const root = /root:\((-?\d+),(-?\d+)\)/.exec(text);
    if (!kind || !root) return;
    const keysym = /\(keysym 0x[0-9a-f]+, ([^)]+)\)/.exec(text)?.[1];
    const button = /button (\d+)/.exec(text)?.[1];
    this.events.push({ at: Date.now(), kind, x: Number(root[1]), y: Number(root[2]), keysym,
      button: button ? Number(button) : undefined });
  }

  async wait(since: number, match: (e: XEvent) => boolean, ms: number): Promise<XEvent | undefined> {
    const deadline = Date.now() + ms;
    for (;;) {
      const hit = this.events.find((e) => e.at >= since && match(e));
      if (hit || Date.now() > deadline) return hit;
      await new Promise((r) => setTimeout(r, 100));
    }
  }

  close(): void {
    this.proc.kill('SIGTERM');
  }
}

// The tunnel, taking the key from a file only this user reads so it stays off the command line,
// and reaching the servers' ports and nothing else
export async function tunnel(binary: string, key: string, id: string, ports: number[], dir: string): Promise<void> {
  const config = join(dir, 'tunnel.yml');
  writeFileSync(config, `key: ${JSON.stringify(key)}\n`, { mode: 0o600 });
  const only = ports.flatMap((p) => [HOST, String(p), '1', 'localhost', String(p), '1']).join(',');
  try {
    const { stdout } = await run(binary, ['--config-file', config, '--local-identifier', id, '--only', only,
      '--disable-dashboard', '--log-file', join(dir, 'tunnel.log'), '--daemon', 'start'], { timeout: 120_000 });
    const state = fields(JSON.parse(stdout.trim().split('\n').pop() ?? '{}'));
    if (state.state !== 'connected') {
      throw new Error(`the tunnel did not connect: ${stringOr(fields(state.message).message) ?? stdout}`);
    }
  } finally {
    rmSync(config, { force: true });
  }
}

export async function tunnelStop(binary: string, id: string): Promise<void> {
  await run(binary, ['--local-identifier', id, '--daemon', 'stop'], { timeout: 60_000 }).catch(() => undefined);
}

export function tunnelStopSync(binary: string, id: string): void {
  try {
    execFileSync(binary, ['--local-identifier', id, '--daemon', 'stop'], { timeout: 30_000, stdio: 'ignore' });
  } catch {
    // stopped already, or never started
  }
}

// A public hostname with a certificate from a public CA for a server, through a Cloudflare quick
// tunnel (no account), and the tunnel's process. Its log goes to `logDir`.
export async function publicTunnel(binary: string, port: number, logDir: string): Promise<{ url: string; proc: ChildProcess }> {
  const log = join(logDir, `cloudflared-${port}.log`);
  // Cloudflare refuses quick tunnels for a while to an address that asked for many (HTTP 429), as a runner's shared
  // address can have: a refusal is asked again after a pause that grows.
  let started: { url: string; proc: ChildProcess } | undefined;
  for (let attempt = 1; !started; attempt++) {
    const proc = spawn(binary, ['tunnel', '--no-autoupdate', '--url', `https://localhost:${port}`, '--no-tls-verify'],
      { stdio: ['ignore', 'ignore', 'pipe'], detached: true });
    let url: string | undefined;
    const registered = await new Promise<boolean>((resolve) => {
      createInterface({ input: proc.stderr }).on('line', (line) => {
        appendFileSync(log, `${line}\n`);
        url ??= /https:\/\/[a-z0-9-]+\.trycloudflare\.com/.exec(line)?.[0];
        if (url && /Registered tunnel connection/.test(line)) resolve(true);
      });
      proc.once('exit', () => resolve(false));
      setTimeout(() => resolve(false), 60_000);
    });
    if (registered && url) {
      started = { url, proc };
    } else {
      stop(proc);
      if (attempt === 4) throw new Error(`cloudflared gave no tunnel in ${attempt} attempts; see ${log}`);
      await new Promise((r) => setTimeout(r, attempt * 30_000));
    }
  }
  const { url, proc } = started;
  // The new name can take a while to resolve
  for (const deadline = Date.now() + 90_000; Date.now() < deadline;) {
    const ok = await fetch(`${url}/api/status`, { signal: AbortSignal.timeout(5000) }).then((r) => r.ok, () => false);
    if (ok) return { url, proc };
    await new Promise((r) => setTimeout(r, 3000));
  }
  stop(proc);
  throw new Error(`${url} did not answer in 90 s; see ${log}`);
}
