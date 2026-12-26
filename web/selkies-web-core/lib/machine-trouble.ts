/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the status bar says while another machine's screen, which the session
 * shows (`vnc_url`), is away. The server names the kind alone, as the
 * `machine_trouble` of its settings: a viewer's page says it too, so the
 * machine, its address, and its certificate stand in the server's log. A test
 * beside the server's words (`crates/selkies/src/remote/mod.rs`) reads these.
 * @module
 */

import type { ServerSettingEntry } from './conditional-settings.ts';

const SENTENCES: Record<string, string> = {
  away: 'The machine cannot be reached. Trying again...',
  login: 'The machine refused the login.',
  certificate: 'The machine does not show the certificate expected of it.',
  refused: 'The machine refused the connection.',
};

/**
 * Reads what keeps the machine's picture away.
 * @param settings The `server_settings` payload.
 * @returns A key of `SENTENCES`, or `null` where nothing does.
 */
export function machineTroubleOf(settings: Record<string, ServerSettingEntry>): string | null {
  const word = settings.machine_trouble?.value;
  return typeof word === 'string' && word in SENTENCES ? word : null;
}

/**
 * Says it. A machine that refused is not asked again by itself, which could
 * lock the login out, so a button does: once, until the server's answer has the
 * sentence said again.
 * @param status The status bar.
 * @param trouble What `machineTroubleOf` read.
 * @param connectAgain Has the server connect once more, or `null` on a page that may not.
 */
export function showMachineTrouble(status: HTMLElement, trouble: string, connectAgain: (() => void) | null): void {
  status.textContent = SENTENCES[trouble];
  if (connectAgain && trouble !== 'away') {
    const button = document.createElement('button');
    button.type = 'button';
    // Its keys and touches are its own: the input core leaves them alone under this class.
    button.className = 'allow-native-input';
    button.textContent = 'Try again';
    // The page takes the browser's look from its buttons.
    button.style.cssText = 'margin-left: 8px; padding: 1px 10px; border: 1px solid; border-radius: 3px; cursor: pointer';
    button.addEventListener('click', connectAgain, { once: true });
    status.append(' ', button);
  }
  status.classList.remove('hidden');
}
