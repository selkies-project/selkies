/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Tells a media path that died from what a peer connection still receives. A
 * browser calls a path `disconnected` some six seconds after its last packet,
 * while a server's sender reports come every second or so, however still the
 * screen. A path that gave something at least every STEADY_MS and then gives
 * nothing for SILENT_MS is gone or cut, and the browser's own word need not be
 * waited for. A server that sends less often than that never counts as silent.
 * @module
 */

/** How often a watched path is looked at. */
export const PATH_LOOK_MS = 500;
/** The longest pause between packets of a path whose silence says something. */
const STEADY_MS = 2000;
/** How long a path has been steady before its silence says something. */
const STEADY_FOR_MS = 8000;
/** How long a steady path gives nothing before it counts as silent. */
const SILENT_MS = 3000;

/** The silence of one peer connection's path. */
export interface PathSilence {
  /**
   * Takes the packets received so far and returns whether the path fell silent.
   * @param packets `packetsHeard` of the connection, NaN where it cannot say.
   * @param now The page's clock, in milliseconds.
   */
  look(packets: number, now: number): boolean;
  /** Starts over: the connection is another one, or the page did not listen. */
  reset(): void;
}

/** Creates the watch, one per connection. */
export function createPathSilence(): PathSilence {
  let last = Number.NaN;
  let heardAt = 0;
  let steadyFrom = 0;
  let lookedAt = 0;
  return {
    look(packets: number, now: number): boolean {
      // A page that slept heard nothing for its own reasons.
      const slept = now - lookedAt > STEADY_MS;
      lookedAt = now;
      if (Number.isNaN(packets)) return false;
      if (slept || Number.isNaN(last)) {
        last = packets;
        heardAt = steadyFrom = now;
        return false;
      }
      if (packets !== last) {
        if (now - heardAt > STEADY_MS) steadyFrom = now;
        last = packets;
        heardAt = now;
        return false;
      }
      return now - heardAt >= SILENT_MS && heardAt - steadyFrom >= STEADY_FOR_MS;
    },
    reset(): void {
      last = Number.NaN;
    },
  };
}

/**
 * The packets a connection has received: the sum of its transports, or where
 * the browser does not count those, its streams and the reports on them. A
 * connection can report more than one transport, including an inactive one.
 */
export function packetsHeard(stats: RTCStatsReport): number {
  let transport = Number.NaN;
  let streams = Number.NaN;
  stats.forEach((report: Record<string, unknown>): void => {
    const add = (n: unknown): void => {
      if (typeof n === 'number') streams = (Number.isNaN(streams) ? 0 : streams) + n;
    };
    if (report.type === 'transport' && typeof report.packetsReceived === 'number') {
      transport = (Number.isNaN(transport) ? 0 : transport) + report.packetsReceived;
    }
    else if (report.type === 'inbound-rtp') add(report.packetsReceived);
    else if (report.type === 'remote-outbound-rtp') add(report.reportsSent);
  });
  return Number.isNaN(transport) ? streams : transport;
}
