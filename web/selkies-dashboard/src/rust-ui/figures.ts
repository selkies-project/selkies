/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The stream's figures for the Rust interface, from what the core publishes
 * (`lib/stream-stats.ts`): the series the graphs are drawn of, and the tiles,
 * rows, and meters worded as every dashboard words them.
 * @module
 */
import { snapshotMeters, snapshotRows, snapshotTiles, type Snapshot } from '@/panels/stats-data';
import { t } from '@/i18n';
import { numberOr } from '../../../selkies-web-core/lib/narrow.ts';
import { streamReport } from '../../../selkies-web-core/lib/stream-stats-view.ts';
import type { WasmEvent, WasmTold } from './wasm-bridge';

/** Parses the `WxH` a stream says of itself. */
function sizeOf(text: string | undefined): [number, number] {
  const match = /^(\d+)x(\d+)$/.exec(text?.trim() ?? '');
  return match ? [Number.parseInt(match[1], 10), Number.parseInt(match[2], 10)] : [0, 0];
}

const GOOD: Readonly<Record<string, boolean | null>> = { good: true, warn: false, neutral: null };

/** @returns The stream in plain text, for an issue or a chat. */
export function report(): string {
  return streamReport(window.stream_info ?? null, window.stream_client ?? null, window.stream_stats?.latest ?? null);
}

/**
 * What the core has said of the stream by now.
 * @returns The events that tell the interface.
 */
export function figureEvents(): WasmEvent[] {
  const snapshot: Snapshot = {
    info: window.stream_info ?? null,
    client: window.stream_client ?? null,
    latest: window.stream_stats?.latest ?? null,
    history: window.stream_stats?.history ?? [],
    length: window.stream_stats?.history.length ?? 0,
  };
  const { info, client, latest } = snapshot;
  if (!info && !client) return [];
  const events: WasmEvent[] = [];
  if (client) events.push({ type: 'connection', status: 'connected' });

  const rows: WasmTold[] = snapshotRows(snapshot).map((row) => ({
    key: row.key, name: '', value: row.value, detail: row.reason || row.detail, good: GOOD[row.status] ?? null, share: null,
  }));
  const tiles: WasmTold[] = snapshotTiles(snapshot).map((tile) => ({
    key: tile.key, name: t(`sections.stats.tiles.${tile.key}`, tile.label), value: tile.value, detail: tile.detail, good: tile.warn ? false : null, share: null,
  }));
  const meters: WasmTold[] = snapshotMeters(snapshot).map((meter) => ({
    key: meter.key, name: '', value: meter.text, detail: meter.detail, good: null, share: meter.percent / 100,
  }));
  events.push({ type: 'told', rows, tiles, meters });

  if (latest) {
    const of = (key: string): number => numberOr(latest[key]) ?? 0;
    const [width, height] = sizeOf(client?.resolution);
    events.push({
      type: 'stream_stats',
      fps: of('fps'),
      encoded_fps: numberOr(latest.encoded_fps) ?? null,
      rtt_ms: of('rtt_ms'),
      jitter_ms: of('jitter_buffer_ms') || of('audio_buffer_ms'),
      decode_ms: of('decode_ms'),
      video_bitrate_kbps: Math.max(0, Math.round((of('video_mbps') || of('mbps')) * 1000)),
      audio_bitrate_kbps: 0,
      packet_loss_pct: of('packet_loss_percent'),
      width,
      height,
      encode_ms: of('encode_ms'),
      capture_ms: Math.max(0, of('pipeline_ms') - of('encode_ms')),
      present_ms: of('present_ms'),
    });
  }
  return events;
}
