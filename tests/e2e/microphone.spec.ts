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
// can never hear it. Playback follows the output device picked there and goes
// back to the default one.
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { sidebarSection } from '../lib/dashboard.ts';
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
            const shown = (await sidebarSection(page, 'Audio')) && (await page.locator('#audioOutputSelect').count()) > 0;
            const askCount = async (): Promise<number> => (await page.locator('html').getAttribute('data-asked') ?? '').length;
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

for (const mode of ['websockets', 'webrtc']) {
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
