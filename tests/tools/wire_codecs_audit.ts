/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the page reads off a video frame: the codec string of an AV1 sequence
 * header, read whole, every operating point and its own bytes as they stand, and
 * the count of an H.264 stream's pictures by their numbers.
 * @module
 */

import { PictureCount, parseAv1CodecFromObus } from '../../web/selkies-web-core/lib/wire-codecs.ts';
import { bits, h264Frame, type SetInit } from './h264_frames.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [wire-codecs] ${label}  ${String(detail)}`);
}

/** The stream an `OBU_SEQUENCE_HEADER` is written for. */
interface SequenceInit {
  /** The operating points, each `[level, tier]`. */
  points: Array<[level: number, tier: number]>;
  /** The display tick of the timing info, or 0 for none. */
  tick?: number;
  /** Bits per sample. */
  depth?: number;
  /** The AV1 profile. */
  profile?: number;
}

/**
 * An OBU_SEQUENCE_HEADER for a 1920x1080 stream with the given operating
 * points (`[level, tier]`), timing info whose tick is `tick`, and `depth` bits.
 */
function sequenceHeader({ points, tick = 0, depth = 8, profile = 0 }: SequenceInit): Uint8Array {
  const b = bits();
  b.put(profile, 3);
  b.put(0, 1); // still_picture
  b.put(0, 1); // reduced_still_picture_header
  b.put(tick ? 1 : 0, 1); // timing_info_present_flag
  if (tick) {
    b.put(tick, 32); // num_units_in_display_tick
    b.put(60000, 32); // time_scale
    b.put(0, 1); // equal_picture_interval
    b.put(0, 1); // decoder_model_info_present_flag
  }
  b.put(0, 1); // initial_display_delay_present_flag
  b.put(points.length - 1, 5);
  for (const [level, tier] of points) {
    b.put(0, 12); // operating_point_idc
    b.put(level, 5);
    if (level > 7) b.put(tier, 1);
  }
  b.put(10, 4); // frame_width_bits_minus_1
  b.put(10, 4); // frame_height_bits_minus_1
  b.put(1919, 11);
  b.put(1079, 11);
  b.put(0, 1); // frame_id_numbers_present_flag
  b.put(0, 3); // 128x128 superblocks, filter intra, intra edge filter
  b.put(0, 4); // interintra and masked compound, warped motion, dual filter
  b.put(1, 1); // enable_order_hint
  b.put(0, 2); // jnt_comp, ref_frame_mvs
  b.put(1, 1); // seq_choose_screen_content_tools
  b.put(1, 1); // seq_choose_integer_mv
  b.put(6, 3); // order_hint_bits_minus_1
  b.put(0, 3); // superres, cdef, restoration
  b.put(depth > 8 ? 1 : 0, 1); // high_bitdepth
  if (profile === 2 && depth > 8) b.put(depth === 12 ? 1 : 0, 1);
  b.put(0, 8); // the rest of the color config, read by nobody here
  const payload = b.bytes();
  // obu_type 1 with obu_has_size_field, then the leb128 size.
  return Uint8Array.from([0x0a, payload.length, ...payload]);
}

const one = parseAv1CodecFromObus(sequenceHeader({ points: [[8, 0]] }));
check('one operating point reads its level, main tier and 8 bits', one === 'av01.0.08M.08', one);
const two = parseAv1CodecFromObus(sequenceHeader({ points: [[8, 0], [5, 0]] }));
check('the first of two operating points names the level and tier, and the depth after both is read right',
  two === 'av01.0.08M.08', two);
const twoHigh = parseAv1CodecFromObus(sequenceHeader({ points: [[13, 1], [5, 0]], depth: 10 }));
check('likewise a high-tier first point over a 10-bit stream', twoHigh === 'av01.0.13H.10', twoHigh);
const many = parseAv1CodecFromObus(sequenceHeader({ points: Array.from({ length: 24 }, (_, i): [number, number] => [9 + (i % 3), 0]) }));
check('a header longer than 64 bytes, its points many, is read to its color config', many === 'av01.0.09M.08', many);
// A display tick of 192 lays the bytes 00 00 03 down whole in the timing info.
const ticked = sequenceHeader({ points: [[8, 0]], tick: 192 });
check('that header does carry the bytes 00 00 03',
  [...ticked].some((v, i, a) => i > 1 && a[i - 2] === 0 && a[i - 1] === 0 && v === 3));
const tick = parseAv1CodecFromObus(ticked);
check('and they are AV1 data, not H.264 emulation prevention, so they stay', tick === 'av01.0.08M.08', tick);

/**
 * How far each frame of an H.264 stream puts the count of its pictures on.
 * @param set The stream's parameter set.
 * @param frames Its frames, each whether it is a key frame and its `frame_num`.
 */
function steps(set: SetInit, frames: Array<[key: boolean, number: number]>): Array<number | undefined> {
  const pictures = new PictureCount();
  let last = 0;
  return frames.map(([key, number]) => {
    const count = pictures.next(h264Frame(key, number, set));
    const step = count === undefined ? undefined : count - last;
    last = count ?? last;
    return step;
  });
}

for (const [what, set, top] of [
  ['Baseline, numbers of 4 bits', {}, 15],
  ['High, of 16', { profile: 100, numberBits: 16 }, 65535],
  ['High 4:4:4, of 16', { profile: 244, chroma: 3, numberBits: 16 }, 65535],
] as const) {
  const got = steps(set, [[true, 0], [false, 1], [false, 2], [false, 6], [false, top], [false, 0], [true, 0], [false, 1]]);
  check(`${what}: each picture counts one on, over the numbers' end and a key frame, and one past others left out counts them`,
    JSON.stringify(got) === JSON.stringify([1, 1, 1, 4, top - 6, 1, 1, 1]), got);
}
for (const [what, set] of [
  ['scaling lists', { profile: 100, scaling: true }],
  ['separate color planes', { profile: 244, chroma: 3, separate: true }],
  ['numbers of 17 bits, one more than there can be', { profile: 100, numberBits: 17 }],
] as const) {
  const got = steps(set, [[true, 0], [false, 1]]);
  check(`${what}: the pictures are not counted`, got.every((step) => step === undefined), got);
}

process.exit(failed ? 1 : 0);
