/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Where the Pelorus page is.
 * @module
 */
import { readUrlFragment } from "../../../selkies-web-core/lib/page-url.ts";
import { withSessionToken } from "../../../selkies-web-core/lib/session-token.ts";

/**
 * The Pelorus page this page pops out: on this page's origin, written out so a
 * prefix starting with `//` names no other host, and carrying this page's
 * session token the way it came, in the query or in the fragment, since the
 * session cookie may not reach a window of its own.
 * @param prefix The route prefix the client is served under.
 * @returns The URL to open.
 */
export function pelorusPageURL(prefix: string): string {
  const page = withSessionToken(`${window.location.origin}${prefix}/pelorus/`);
  const { token } = readUrlFragment();
  return token ? `${page}#token=${encodeURIComponent(token)}` : page;
}
