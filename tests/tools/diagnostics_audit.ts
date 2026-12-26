/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Verifies client-side session diagnostics collection and redaction:
 * credentials, tokens, URL userinfo, and TURN/STUN server URIs are scrubbed
 * from free-form text and captured console warnings/errors; the console ring
 * buffer stays bounded and idempotent; and `collectDiagnosticsBundle` merges
 * server JSON, transport diagnostics, decoder probes, and existing page stats
 * while tolerating HTTP failures, a server that never answers, or missing hooks.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { StreamClient, StreamInfo, StreamSample } from '../../web/selkies-web-core/lib/stream-stats.ts';
import { type StandIn, standIn } from './stand_in.ts';

const originalWarn = console.warn;
const originalError = console.error;
const forwardedWarnings: unknown[][] = [];
const forwardedErrors: unknown[][] = [];

console.warn = (...args: unknown[]): void => {
  forwardedWarnings.push(args);
};
console.error = (...args: unknown[]): void => {
  forwardedErrors.push(args);
};

const listeners = new Map<string, EventListener>();
const samples: StreamSample[] = [];
for (let i = 0; i < 45; i++) {
  samples.push({ fps: 60 - (i % 5), mbps: 4.5, rtt_ms: 12 });
}

const store = { length: 0, getItem: () => null, setItem: () => undefined, removeItem: () => undefined };
const mockWindow: StandIn<Window> = {
  localStorage: store,
  sessionStorage: store,
  location: standIn<Location>({ pathname: '/selkies/', hash: '' }),
  devicePixelRatio: 2,
  innerWidth: 1920,
  innerHeight: 1080,
  stream_info: standIn<StreamInfo>({ backend: 'wayland', capture: 'dmabuf', encoder: 'nvh264enc' }),
  stream_client: standIn<StreamClient>({ codec: 'h264', decoder: 'hardware', resolution: '1920x1080' }),
  stream_stats: {
    open: true,
    latest: samples[samples.length - 1],
    history: samples,
  },
  selkiesCollectTransportDiagnostics: () => Promise.resolve({
    transport: 'webrtc',
    connection_state: 'connected',
    selected_candidate_pair: { local_type: 'host', remote_type: 'srflx', current_round_trip_time_ms: 14.2 },
  }),
  addEventListener: (type: string, listener: EventListenerOrEventListenerObject) => {
    if (typeof listener === 'function') listeners.set(type, listener);
  },
};

Object.assign(globalThis, {
  window: mockWindow,
  sessionStorage: store,
});

const diag = await import('../../web/selkies-web-core/lib/diagnostics.ts');
const {
  redactDiagnosticText,
  installConsoleDiagnostics,
  getRecentConsoleIssues,
  clearConsoleDiagnosticsForTest,
  collectDiagnosticsBundle,
  formatDiagnosticsBundle,
} = diag;

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [diagnostics] ${label}  ${String(detail)}`);
}

// 1. Redaction of credentials, tokens, URL userinfo, and TURN/STUN URIs.
{
  const raw = [
    'Failed connecting to https://alice:SuperSecret@example.com/ws?token=tok_abc123&password=pw_999',
    'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secretpayload',
    'Proxy-Authorization: Basic dXNlcjpwYXNz',
    'ICE failed for turn:relay.internal.corp:3478?transport=tcp and turns:relay2.corp:5349',
    'STUN probe stun:stun.internal.corp:19302 timed out (api_key=key_xyz secret=shh)',
  ].join(' | ');
  const scrubbed = redactDiagnosticText(raw);
  check('URL userinfo is redacted', !scrubbed.includes('alice:SuperSecret') && scrubbed.includes('https://[redacted]@example.com'), scrubbed);
  check('query tokens and passwords are redacted',
    !scrubbed.includes('tok_abc123') && !scrubbed.includes('pw_999') && !scrubbed.includes('key_xyz') && !scrubbed.includes('shh'),
    scrubbed);
  check('Bearer and Basic headers are redacted',
    !scrubbed.includes('eyJhbGciOiJIUzI1NiJ9') && !scrubbed.includes('dXNlcjpwYXNz') && scrubbed.includes('Bearer [redacted]') && scrubbed.includes('Basic [redacted]'),
    scrubbed);
  check('TURN and STUN URIs are redacted',
    !scrubbed.includes('relay.internal.corp') && !scrubbed.includes('relay2.corp') && !scrubbed.includes('stun.internal.corp'),
    scrubbed);
}

// 2. Console hook is idempotent, forwards calls, scrubs secrets, and stays bounded.
{
  installConsoleDiagnostics();
  installConsoleDiagnostics();
  clearConsoleDiagnosticsForTest();

  console.warn('TURN error on turn:secret.turn.local:3478 with token=should_not_leak');
  console.error(new Error('Authorization Bearer topsecret_bearer_val'));

  const issues = getRecentConsoleIssues();
  check('console hook captures warn and error entries', issues.length === 2 && issues[0].level === 'warn' && issues[1].level === 'error',
    JSON.stringify(issues));
  check('console hook forwards to underlying warn/error', forwardedWarnings.length === 1 && forwardedErrors.length === 1);
  check('captured console entries scrub secrets and TURN URIs',
    !issues[0].message.includes('secret.turn.local') && !issues[0].message.includes('should_not_leak')
    && !issues[1].message.includes('topsecret_bearer_val'),
    JSON.stringify(issues));

  for (let i = 0; i < 65; i++) {
    console.warn(`flood-${i}`);
  }
  const bounded = getRecentConsoleIssues();
  check('console ring buffer stays capped at 50 entries', bounded.length === 50 && bounded[0].message === 'flood-15' && bounded[49].message === 'flood-64',
    `len=${bounded.length} first=${bounded[0]?.message} last=${bounded[bounded.length - 1]?.message}`);

  clearConsoleDiagnosticsForTest();
  const errorListener = listeners.get('error');
  check('window error listener is registered', typeof errorListener === 'function');
  if (errorListener) {
    errorListener(standIn<ErrorEvent>({ message: 'Uncaught failure with password=hidden_pw' }));
  }
  const afterWinErr = getRecentConsoleIssues();
  check('window error listener captures scrubbed errors',
    afterWinErr.length === 1 && !afterWinErr[0].message.includes('hidden_pw') && afterWinErr[0].message.includes('password=[redacted]'),
    JSON.stringify(afterWinErr));
}

// 3. collectDiagnosticsBundle merges server, transport, and browser state.
{
  clearConsoleDiagnosticsForTest();
  console.warn('sample warning');
  let fetchedUrl = '';
  let fetchedAccept = '';
  const serverPayload = {
    version: '2.3.1',
    transport: 'webrtc',
    settings: { encoder: 'nvh264enc' },
    server_log: ['[INFO] server: Selkies server running on 0.0.0.0:8081'],
  };
  const bundle = await collectDiagnosticsBundle({
    fetchFn: (input: string, init?: RequestInit): Promise<Response> => {
      fetchedUrl = input;
      if (init?.headers && typeof init.headers === 'object' && !Array.isArray(init.headers) && !(init.headers instanceof Headers)) {
        fetchedAccept = init.headers['Accept'] ?? '';
      }
      return Promise.resolve(new Response(JSON.stringify(serverPayload), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      }));
    },
  });

  check('requests /api/diagnostics under route prefix', fetchedUrl === '/selkies/api/diagnostics' && fetchedAccept === 'application/json',
    `${fetchedUrl} (${fetchedAccept})`);
  check('includes server payload verbatim',
    typeof bundle.server === 'object' && bundle.server !== null && 'version' in bundle.server,
    JSON.stringify(bundle.server));
  check('includes transport client diagnostics',
    bundle.transport_client !== null && bundle.transport_client['transport'] === 'webrtc',
    JSON.stringify(bundle.transport_client));
  check('caps stream_stats_samples to the newest 30 entries',
    bundle.browser.stream_stats_samples.length === 30 && bundle.browser.viewport.width === 1920 && bundle.browser.device_pixel_ratio === 2,
    `samples=${bundle.browser.stream_stats_samples.length}`);
  check('formats cleanly as indented JSON', formatDiagnosticsBundle(bundle).startsWith('{\n  "generated_at":'));
}

// 4. Error resilience on HTTP 403 and failing transport hook.
{
  mockWindow.selkiesCollectTransportDiagnostics = () => Promise.reject(new Error('ICE probe failed token=leak_me'));
  const bundle = await collectDiagnosticsBundle({
    fetchFn: (): Promise<Response> => Promise.resolve(new Response('forbidden', { status: 403 })),
  });
  const serverJson = JSON.stringify(bundle.server);
  const transportJson = JSON.stringify(bundle.transport_client);
  check('HTTP 403 is recorded as a structured server error', serverJson === '{"error":"HTTP 403"}', serverJson);
  check('failing transport hook is scrubbed and does not abort export',
    !transportJson.includes('leak_me') && transportJson.includes('token=[redacted]'),
    transportJson);
}

// 5. A server that never answers ends at the request's own time limit.
{
  mockWindow.selkiesCollectTransportDiagnostics = undefined;
  const limits: number[] = [];
  AbortSignal.timeout = (ms: number): AbortSignal => { limits.push(ms); return AbortSignal.abort(new DOMException('signal timed out', 'TimeoutError')); };
  const never = (_input: string, init?: RequestInit): Promise<Response> => new Promise((_resolve, reject) => {
    if (init?.signal?.aborted) reject(new Error(String(init.signal.reason)));
  });
  const bundle = await Promise.race([collectDiagnosticsBundle({ fetchFn: never }),
    new Promise<null>((resolve) => { setTimeout(() => resolve(null), 200); })]);
  check('a server that never answers does not hold the export', bundle !== null && JSON.stringify(bundle.server).includes('TimeoutError')
    && limits.length === 1 && limits[0] >= 5000, JSON.stringify([bundle?.server, limits]));
}

// 6. An engine without AbortSignal.timeout (Chrome before 103) has the server's half too.
{
  Reflect.deleteProperty(AbortSignal, 'timeout');
  const bundle = await collectDiagnosticsBundle({ fetchFn: (): Promise<Response> => Promise.resolve(new Response('{"version":"1"}')) });
  check("an engine without AbortSignal.timeout has the server's half", JSON.stringify(bundle.server) === '{"version":"1"}', JSON.stringify(bundle.server));
}

console.warn = originalWarn;
console.error = originalError;

if (failed > 0) {
  console.error(`diagnostics_audit: ${failed} check(s) failed`);
  process.exit(1);
}
