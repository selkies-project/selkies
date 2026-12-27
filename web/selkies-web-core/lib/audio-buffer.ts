/**
 * The audio buffer size (`audio_target_buffer_ms`): what the slider offers, what
 * it shows, and what a size stands for.
 *
 * Up to 10 ms a size is a packet duration (`audio_frame_duration_ms`), which
 * the server applies to the one capture every page of the display hears, and
 * the player aims to hold one packet in reserve. Over that packets stay at 10 ms
 * and the size is the reserve this page's player aims for, which no other page
 * notices.
 * @module
 */

import type { ServerSettingEntry } from './conditional-settings.ts';

/**
 * The longest packet a size asks the server for, in milliseconds. A longer one
 * delays the sound and protects it from nothing.
 */
const AUDIO_PACKET_MAX_MS = 10;

type ServerSettings = Record<string, ServerSettingEntry> | null;

/** The numbers an enumerated setting allows, ascending. */
const allowedOf = (settings: ServerSettings, key: string): number[] =>
  (settings?.[key]?.allowed ?? []).map(Number).sort((a, b) => a - b);

/**
 * The reserve a size holds.
 * @param ms The size, in milliseconds.
 * @returns The reserve in milliseconds, 0 where it is the packet's own duration.
 */
export const audioReserveFor = (ms: number): number => (ms > AUDIO_PACKET_MAX_MS ? ms : 0);

/**
 * The packet duration a size runs with: the longest the server allows up to
 * the size and 10 ms, or its shortest where all are longer.
 * @param settings The `server_settings` payload.
 * @param ms The size, in milliseconds.
 * @returns The duration as the server spells it, or null where it names none.
 */
export function audioPacketFor(settings: ServerSettings, ms: number): string | null {
  const packets = allowedOf(settings, 'audio_frame_duration_ms');
  const packet = packets.filter((p: number) => p <= Math.min(ms, AUDIO_PACKET_MAX_MS)).at(-1) ?? packets.at(0);
  return packet === undefined ? null : String(packet);
}

/** The slider's stops, ascending, and the size it shows. */
export interface AudioBuffer {
  stops: number[];
  ms: number;
}

/**
 * The slider for a page: the sizes the server allows, those up to 10 ms only
 * where it allows packets of that duration, and the size in force. That is the
 * page's own pick or the server's value where it is a reserve, and otherwise
 * the packet duration the display runs with, which another page may have picked.
 * @param settings The `server_settings` payload.
 * @param pick This page's pick, or null for none.
 * @param packet The packet duration the display runs with, or null where unknown.
 * @returns The stops and the size in force.
 */
export function audioBuffer(settings: ServerSettings, pick: number | null, packet: number | null): AudioBuffer {
  const initial = Number(settings?.audio_target_buffer_ms?.value ?? AUDIO_PACKET_MAX_MS);
  const packets = allowedOf(settings, 'audio_frame_duration_ms');
  const stops = allowedOf(settings, 'audio_target_buffer_ms').filter((ms: number) => ms > AUDIO_PACKET_MAX_MS || packets.includes(ms));
  if (!stops.includes(initial)) stops.push(initial);
  stops.sort((a, b) => a - b);
  const own = pick !== null && stops.includes(pick) ? pick : initial;
  const shared = own <= AUDIO_PACKET_MAX_MS && packet !== null && packet <= AUDIO_PACKET_MAX_MS && stops.includes(packet);
  return { stops, ms: shared ? packet : own };
}
