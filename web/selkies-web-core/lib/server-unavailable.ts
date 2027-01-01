/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** Gateway status classification shared by reconnects and page reloads. @module */

/**
 * Whether a response indicates that a gateway cannot serve the origin.
 * @param status The HTTP status.
 * @returns True for a gateway or Cloudflare origin error.
 */
export function serverUnavailable(status: number): boolean {
    return [502, 503, 504, 530].includes(status) || (status >= 520 && status <= 526);
}
