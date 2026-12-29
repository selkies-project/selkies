/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The microphone uplink end to end: a browser's microphone, switched on
// through the dashboard's pipeline control, must bring up the
// SelkiesVirtualMic on the server and feed it -- over the WebSocket (0x02
// Opus frames) and over WebRTC (the audio track on the reserved sendonly
// transceiver) -- through the shared in-process sound-server control plane:
// no `pactl` process is forked on either transport. Chromium's fake audio
// device stands in for a microphone. The dashboard's audio settings ask the
// browser for a microphone to name the devices, and for none where the session
// can never hear it. A page another one takes the place of lets go of the
// microphone, the webcam and the screen's wake lock, on either transport.
// Playback follows the output device picked in the audio settings and goes back
// to the default one.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { choices, control, sidebarSection } from '../lib/dashboard.ts';
import { isRust } from '../lib/rust-interface.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import {
    defaultSource, launchMic as launch, pcmfluxPlaybackSink, sinkIndex, statuses, toggle, unloadLeftoverVirtualMic, VIRTUAL_MIC, virtualMicSources, waitFor, waitStatus,
} from '../lib/microphone.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

async function transportBlock(host: Host, res: Checks, mode: string): Promise<void> {
    unloadLeftoverVirtualMic();
    try {
        const { url } = await host.start({ label: mode, mode });
        const [browser, page, errors] = await launch(url, mode);
        try {
            const video = mode === 'websockets' ? await waitWsVideo(page) : await waitWrVideo(page);
            res.check('stream up', Boolean(video), JSON.stringify(video).slice(0, 100));
            if (mode === 'webrtc' && video) res.check('audio track negotiated', (video.audio ?? 0) >= 1, video.audio ?? null);
            if (mode === 'webrtc') {
                // The WebRTC audio start validates the capture device through
                // the shared control plane before pcmflux opens it.
                res.check('wr: capture device resolved in-process', await host.saw("Configured audio device 'output.monitor' is valid.", 15), '');
            } else {
                res.check('ws: mic control connected at the handshake', await host.saw('Sound server control ready for the microphone (libpulse)', 10), '');
            }
            await toggle(page, true);
            res.check('client reports the microphone active', await waitStatus(page, true), JSON.stringify(await statuses(page)));
            res.check('virtual mic provisioned (server log)', await host.saw(`Virtual microphone '${VIRTUAL_MIC}' is ready`, 20), '');
            // Either router verdict: already on the monitor, or moved there.
            res.check('pcmflux capture routing verified in-process', (await host.saw("pcmflux correctly connected to 'output.monitor'", 20)) || (await host.saw("moving it to 'output.monitor'", 1)), '');
            res.check('virtual mic source appears', await waitFor(() => virtualMicSources().length > 0, 10), virtualMicSources());
            res.check('virtual mic is the default source', await waitFor(() => defaultSource().includes(VIRTUAL_MIC), 10), defaultSource());
            const inputSink = sinkIndex('input');
            res.check("pcmflux mic playback feeds the 'input' sink", await waitFor(() => pcmfluxPlaybackSink() === inputSink && inputSink !== null, 15), [pcmfluxPlaybackSink(), inputSink]);
            await toggle(page, false);
            res.check('client reports the microphone inactive', await waitStatus(page, false), JSON.stringify(await statuses(page)));
            res.check('no page errors', errors.length === 0, errors.join('; ').slice(0, 200));
        } finally {
            await browser.close();
        }
        if (mode === 'websockets') {
            // The socket that loaded the module unloads it when it goes away.
            res.check('ws: module unloaded on disconnect', (await host.saw('Unloading PulseAudio module', 10)) && (await waitFor(() => virtualMicSources().length === 0, 10)), virtualMicSources());
        }
        res.check('no pactl fallback engaged', !(await host.saw('pactl', 1)), '');
        res.check('no sound-server control failures', !(await host.saw('Sound server control failed', 1)) && !(await host.saw('Sound server did not answer', 1)), '');
    } finally {
        await host.stop();
    }
    if (mode === 'webrtc') {
        // The service unloads its module in the graceful shutdown SIGTERM triggers.
        res.check('webrtc: module unloaded at shutdown', await waitFor(() => virtualMicSources().length === 0, 10), virtualMicSources());
    }
    unloadLeftoverVirtualMic();
}

/** The same of the Rust interface, whose lists ask as they are opened: once, again where the user turned it down before, and never without sound. */
async function drawnAudioSettings(res: Checks, page: Page, setting: string, want: 'never' | 'granted' | 'refused', asked: () => Promise<number>): Promise<void> {
    await sleep(1000);
    res.check(`${setting}: the audio settings ask for no microphone before a list is opened`, (await asked()) === 0, await asked());
    const speakers = async (): Promise<number> => (await choices(page, '#audioOutputSelect')).length;
    if (want === 'refused') {
        await within(page.evaluate(() => { document.documentElement.dataset.deny = '1'; }));
        await speakers();
        const refused = await waitFor(async () => (await page.locator('html').getAttribute('data-deny')) === null, 5);
        await sleep(1000);
        res.check(`${setting}: opening the speakers' list asks, and once`, refused && (await asked()) === 0, [refused, await asked()]);
        await page.context().grantPermissions(['microphone']);
    }
    let named = await speakers();
    if (want === 'never') {
        await sleep(2000);
        res.check(`${setting}: nor as one is opened`, (await asked()) === 0, await asked());
        return;
    }
    await waitFor(async () => { named = await speakers(); return named > 1; }, 10);
    res.check(`${setting}: ${want === 'refused' ? 'opened again, it asks again' : 'opening the list asks once'} and names the speakers`, (await asked()) === 1 && named > 1, `asked=${await asked()} speakers=${named}`);
}

/**
 * Opening the audio settings asks the browser for a microphone, unless the
 * session can never hear it: the server has it locked off, where a button
 * asks when the user wants the speakers named, or has audio off, where no
 * speaker plays anything to name. There the page has no microphone permission
 * yet, and the user's yes to the prompt is a grant made as the button is
 * clicked; the no that comes first is a request failing as a refused one does.
 */
async function audioSettingsBlock(host: Host, res: Checks, mode: string): Promise<void> {
    for (const [name, value, asks] of [['microphone_enabled', 'false|locked', 0], ['audio_enabled', 'false', 0], ['microphone_enabled', 'false', 1]] as const) {
        if (asks && mode !== 'websockets') continue;
        const setting = `${name}=${value}`;
        const { url } = await host.start({ label: `${mode}-settings-${name}-${asks}`, mode, env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: 'default', [`SELKIES_${name.toUpperCase()}`]: value } });
        const [browser, page] = await launch(url, mode, asks === 1);
        try {
            await (mode === 'websockets' ? waitWsVideo(page) : waitWrVideo(page));
            await within(page.evaluate(() => {
                const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
                navigator.mediaDevices.getUserMedia = (want) => {
                    const html = document.documentElement;
                    if (html.dataset.deny) {
                        delete html.dataset.deny;
                        return Promise.reject(new DOMException('Permission denied', 'NotAllowedError'));
                    }
                    html.dataset.asked = `${html.dataset.asked ?? ''}x`;
                    return ask(want);
                };
            }));
            const shown = (await sidebarSection(page, 'Audio')) && (await (await control(page, '#audioOutputSelect')).count()) > 0;
            const askCount = async (): Promise<number> => (await page.locator('html').getAttribute('data-asked') ?? '').length;
            if (await isRust(page)) {
                await drawnAudioSettings(res, page, setting, name === 'audio_enabled' ? 'never' : asks ? 'granted' : 'refused', askCount);
                continue;
            }
            // A request is waited for; its absence can only be watched for a while.
            if (asks) await waitFor(async () => (await askCount()) >= asks, 10);
            else await sleep(2000);
            const asked = await askCount();
            res.check(`${setting}: the audio settings ask for a microphone ${asks ? 'once' : 'never, watched for 2 s'}`, shown && asked === asks, `shown=${shown} asked=${asked}`);
            const speakers = (): Promise<number> => page.locator('#audioOutputSelect option').count();
            const button = page.locator('#audioOutputsAsk');
            if (asks) {
                res.check(`${setting}: no button is needed to name the speakers`, (await button.count()) === 0 && (await speakers()) > 1, `speakers=${await speakers()}`);
                continue;
            }
            if (name === 'audio_enabled') {
                res.check(`${setting}: no button asks to name the speakers`, (await button.count()) === 0, `button=${await button.count()}`);
                continue;
            }
            const offered = (await button.count()) > 0;
            if (offered) {
                await within(page.evaluate(() => { document.documentElement.dataset.deny = '1'; }));
                await button.click();
                await waitFor(async () => (await page.locator('html').getAttribute('data-deny')) === null && (await button.count()) > 0, 5);
            }
            const again = (await button.count()) > 0;
            res.check(`${setting}: a request the user turned down leaves the button to ask again`, offered && again, `offered=${offered} again=${again}`);
            const before = await speakers();
            if (again) {
                await page.context().grantPermissions(['microphone']);
                await button.click();
            }
            await waitFor(async () => (await speakers()) > before, 10);
            const askedThen = await askCount();
            const after = await speakers();
            res.check(`${setting}: a button there asks once and names the speakers`, offered && askedThen === 1 && after > before && (await button.count()) === 0,
                `offered=${offered} asked=${askedThen} speakers ${before} -> ${after}`);
        } finally {
            await browser.close();
            await host.stop();
        }
    }
}

/**
 * Notes every device track the page opens, and counts the screen wake locks it
 * holds. What it holds as a dialog opens is what it holds for as long as the
 * dialog stays: nothing of the page runs until it is answered.
 */
const HELD_JS = `(() => {
  window.__tracks = [];
  const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
  navigator.mediaDevices.getUserMedia = async (want) => {
    const stream = await ask(want);
    window.__tracks.push(...stream.getTracks());
    return stream;
  };
  window.__awake = 0;
  Object.defineProperty(navigator, 'wakeLock', { configurable: true, value: { request: async () => {
    window.__awake++;
    const lock = new EventTarget();
    lock.release = async () => { window.__awake--; lock.dispatchEvent(new Event('release')); };
    return lock;
  } } });
  const dialog = window.alert.bind(window);
  window.alert = (text) => {
    window.__heldInDialog = { tracks: window.__tracks.map((t) => t.kind + ' ' + t.readyState), awake: window.__awake };
    dialog(text);
  };
})();`;

interface Held { tracks: string[]; awake: number }

/** What the page holds: its device tracks by state, and its wake locks. */
const holding = (page: Page): Promise<Held> => within(page.evaluate<Held>(
    "({ tracks: window.__tracks.map((t) => t.kind + ' ' + t.readyState), awake: window.__awake })"));

/** Whether a page that opened its devices holds none of them any more, and no wake lock. */
const letGo = (held: Held | null): boolean => held !== null && held.tracks.length > 0 && held.tracks.every((t) => t.endsWith('ended')) && held.awake === 0;

/** A page whose tab is opened again elsewhere (a duplicated tab names the same one) holds no device from then on. */
async function takenOverBlock(host: Host, res: Checks, mode: string): Promise<void> {
    const { url } = await host.start({ label: `${mode}-taken-over`, mode });
    const [browser, page] = await launch(url, mode);
    const streams = async (on: Page): Promise<boolean> => Boolean(await (mode === 'websockets' ? waitWsVideo(on) : waitWrVideo(on)));
    try {
        await page.context().grantPermissions(['microphone', 'camera']);
        await page.addInitScript({ content: HELD_JS });
        await page.reload({ waitUntil: 'load' });
        res.check(`${mode}: stream up`, await streams(page));
        await page.mouse.click(640, 360);
        await toggle(page, true);
        await within(page.evaluate(() => { window.postMessage({ type: 'pipelineControl', pipeline: 'webcam', enabled: true }, window.location.origin); }));
        await waitFor(async () => (await holding(page)).tracks.length === 2, 10);
        const before = await holding(page);
        res.check(`${mode}: the page holds a microphone, a camera and the wake lock`, before.tracks.filter((t) => t.endsWith('live')).length === 2 && before.awake === 1, before);
        const tab = await within(page.evaluate(() => window.sessionStorage.getItem('selkies_tab_id')));
        const other = await page.context().newPage();
        await other.addInitScript((id) => { if (id) window.sessionStorage.setItem('selkies_tab_id', id); }, tab);
        await other.goto(url, { waitUntil: 'load' });
        res.check(`${mode}: the page opened again streams`, await streams(other));
        res.check(`${mode}: the page it took over lets go of all three`, await waitFor(async () => letGo(await holding(page)), 5), await holding(page));
        if (mode === 'webrtc') {
            const held = await within(page.evaluate<Held | null>('window.__heldInDialog ?? null'));
            res.check(`${mode}: while the dialog that says so is still open`, letGo(held), held);
        }
        res.check(`${mode}: and reports the microphone off`, await waitStatus(page, false, 2), await statuses(page));
    } finally {
        await browser.close();
        await host.stop();
    }
}

/**
 * Playback over WebSockets plays on the device the dashboard picks, and on the
 * default one again when that is picked: read off the context the core routes.
 */
async function outputDeviceBlock(host: Host, res: Checks): Promise<void> {
    const { url } = await host.start({ label: 'output-device', mode: 'websockets' });
    const [browser, page] = await launch(url, 'websockets');
    try {
        res.check('stream up', Boolean(await waitWsVideo(page)));
        const device = await within(page.evaluate<string>(`(async () => {
          const route = AudioContext.prototype.setSinkId;
          AudioContext.prototype.setSinkId = function (id) { window.__playback = this; return route.call(this, id); };
          const outputs = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === 'audiooutput');
          const other = outputs.find((d) => d.deviceId !== 'default' && d.deviceId !== 'communications');
          return other ? other.deviceId : '';
        })()`));
        res.check('the browser names an output beside the default', device !== '', device);
        const pick = (id: string): Promise<unknown> => within(page.evaluate((deviceId) => {
            window.postMessage({ type: 'audioDeviceSelected', context: 'output', deviceId }, window.location.origin);
        }, id));
        const sink = (): Promise<unknown> => within(page.evaluate('window.__playback ? window.__playback.sinkId : null'));
        // A pick made before the context runs is taken as it starts.
        await pick(device);
        res.check('playback moves to the picked output', await waitFor(async () => (await sink()) === device, 10), await sink());
        await pick('default');
        res.check('playback is back on the default output', await waitFor(async () => (await sink()) === '', 5), await sink());
    } finally {
        await browser.close();
        await host.stop();
    }
}

/**
 * A microphone that goes away reports the control off, and turning it on again
 * asks for the default device: no device was picked, so none is named.
 */
async function unpluggedBlock(host: Host, res: Checks, mode: string): Promise<void> {
    const { url } = await host.start({ label: `${mode}-unplugged`, mode });
    const [browser, page, errors] = await launch(url, mode);
    try {
        res.check('stream up', Boolean(await (mode === 'websockets' ? waitWsVideo(page) : waitWrVideo(page))));
        await within(page.evaluate(() => {
            const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
            navigator.mediaDevices.getUserMedia = async (want) => {
                const html = document.documentElement;
                const audio = want?.audio;
                html.dataset.named = `${html.dataset.named ?? ''}${typeof audio === 'object' && audio.deviceId ? 'device ' : 'default '}`;
                const stream = await ask(want);
                const [track] = stream.getAudioTracks();
                html.addEventListener('unplug', () => {
                    track.stop();
                    track.dispatchEvent(new Event('ended'));
                }, { once: true });
                return stream;
            };
        }));
        await toggle(page, true);
        res.check('the microphone reports active', await waitStatus(page, true), JSON.stringify(await statuses(page)));
        await within(page.evaluate(() => document.documentElement.dispatchEvent(new Event('unplug'))));
        res.check('an ended microphone reports inactive', await waitStatus(page, false, 5), JSON.stringify(await statuses(page)));
        await toggle(page, false);
        await waitStatus(page, false);
        await toggle(page, true);
        res.check('the control turns it on again', await waitStatus(page, true, 5), JSON.stringify(await statuses(page)));
        const named = await page.locator('html').getAttribute('data-named');
        res.check('neither request names a device', named === 'default default ', named);
        res.check('no page errors', errors.length === 0, errors.join('; ').slice(0, 200));
    } finally {
        await browser.close();
        await host.stop();
    }
}

for (const mode of ['websockets', 'webrtc']) {
    test(`unplugged-${mode}`, async () => {
        const res = new Checks(`microphone-unplugged-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await unpluggedBlock(host, res, mode);
        } finally {
            await host.close();
        }
        res.finish();
    });
    test(mode, async () => {
        const res = new Checks(`microphone-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await transportBlock(host, res, mode);
            await audioSettingsBlock(host, res, mode);
        } finally {
            await host.close();
        }
        res.finish();
    });
}

test('taken over', async () => {
    const res = new Checks('microphone-taken-over');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        for (const mode of ['websockets', 'webrtc']) await takenOverBlock(host, res, mode);
    } finally {
        await host.close();
    }
    res.finish();
});

test('output device', async () => {
    const res = new Checks('microphone-output-device');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        await outputDeviceBlock(host, res);
    } finally {
        await host.close();
    }
    res.finish();
});
