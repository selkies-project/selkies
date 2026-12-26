/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The load of libopus-wasm in the audio workers, which decode and encode on it
 * where the engine has no WebCodecs audio.
 *
 * Until the codec is there such a browser plays no sound, or sends none from
 * its microphone, and the network may drop the one request for it. The load is
 * tried again then, each time under another address: Firefox 129, the last one
 * without WebCodecs audio, repeats the failure of an address without asking the
 * network, for as long as the worker lives. It does the same for a module that
 * the first one imports, as WebKit does, whatever the address of the first, so
 * the codec is a single file (`opusWasm` in vite.config.ts).
 *
 * selkies-ws-core.ts splices this module into its workers by source.
 * @module
 */

/** How often a failed load is tried again: after 0.5, 1, 2, 4 and 8 s. The
 *  decoder's worker starts over once the session has connected again. */
export const OPUS_RETRIES = 5;

/** The loads that failed in this worker, by which the next address differs. */
let opusFailures = 0;

/**
 * Imports libopus-wasm. A later call gets the module that loaded.
 * @param url Where the web build serves it.
 * @param wanted Whether it still is, asked before each further try.
 * @returns The module.
 * @throws What the last try failed with.
 */
export async function loadOpus(url: string, wanted: () => boolean): Promise<unknown> {
  for (let tries = 0; ; tries++) {
    const address = new URL(url);
    if (opusFailures) address.searchParams.set('retry', String(opusFailures));
    try {
      return await import(address.href);
    } catch (e) {
      opusFailures++;
      if (tries === OPUS_RETRIES) throw e;
      await new Promise((done) => { setTimeout(done, 500 * 2 ** tries); });
      if (!wanted()) throw e;
    }
  }
}
