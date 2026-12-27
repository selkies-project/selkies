/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * H.264 frames in Annex B framing as far as the client reads them: a parameter
 * set up to the bits of `frame_num`, and a slice up to its number.
 * @module
 */

/** Bits written most significant first, into whole bytes. */
export function bits(): { put: (value: number, width: number) => void; bytes: () => Uint8Array } {
  const out: number[] = [];
  let acc = 0;
  let n = 0;
  const put = (value: number, width: number): void => {
    for (let i = width - 1; i >= 0; i--) {
      acc = (acc << 1) | (Math.floor(value / 2 ** i) & 1);
      if (++n === 8) {
        out.push(acc);
        acc = 0;
        n = 0;
      }
    }
  };
  const bytes = (): Uint8Array => Uint8Array.from(n ? [...out, acc << (8 - n)] : out);
  return { put, bytes };
}

/** What a parameter set says up to the bits of `frame_num`, and those. */
export interface SetInit {
  /** `profile_idc`. */
  profile?: number;
  /** `chroma_format_idc`, which the High profiles have. */
  chroma?: number;
  /** Whether the planes of a 4:4:4 picture are coded apart. */
  separate?: boolean;
  /** Whether scaling lists follow. */
  scaling?: boolean;
  /** The bits of `frame_num`. */
  numberBits?: number;
}

/** A NAL unit behind its start code, with the emulation prevention bytes its payload needs. */
function nal(header: number, payload: Uint8Array): number[] {
  const out = [0, 0, 0, 1, header];
  let zeros = 0;
  for (const byte of payload) {
    if (zeros === 2 && byte <= 3) {
      out.push(3);
      zeros = 0;
    }
    out.push(byte);
    zeros = byte ? 0 : zeros + 1;
  }
  return out;
}

/** Writes an Exp-Golomb coded number. */
function golomb(b: ReturnType<typeof bits>, value: number): void {
  const width = Math.floor(Math.log2(value + 1));
  b.put(0, width);
  b.put(value + 1, width + 1);
}

/**
 * A frame of one slice; a key frame has its parameter sets before it.
 * @param key Whether it is a key frame.
 * @param number Its `frame_num`.
 * @param set The stream's parameter set.
 * @param id A byte to know the frame by, its last.
 * @returns The frame.
 */
export function h264Frame(key: boolean, number: number, set: SetInit = {}, id = 0xff): Uint8Array {
  const { profile = 66, chroma = 1, separate = false, scaling = false, numberBits = 4 } = set;
  const out: number[] = [];
  if (key) {
    const sps = bits();
    sps.put(profile, 8);
    sps.put(0, 8);
    sps.put(31, 8); // level_idc
    golomb(sps, 0); // seq_parameter_set_id
    if (profile >= 100) {
      golomb(sps, chroma);
      if (chroma === 3) sps.put(separate ? 1 : 0, 1);
      golomb(sps, 0); // bit_depth_luma_minus8
      golomb(sps, 0); // bit_depth_chroma_minus8
      sps.put(0, 1); // qpprime_y_zero_transform_bypass_flag
      sps.put(scaling ? 1 : 0, 1);
    }
    golomb(sps, numberBits - 4);
    sps.put(1, 1); // rbsp_stop_one_bit
    out.push(...nal(0x67, sps.bytes()), ...nal(0x68, Uint8Array.of(0xce, 0x38, 0x80)));
  }
  const slice = bits();
  golomb(slice, 0); // first_mb_in_slice
  golomb(slice, key ? 7 : 5); // slice_type
  golomb(slice, 0); // pic_parameter_set_id
  slice.put(number, numberBits);
  out.push(...nal(key ? 0x65 : 0x41, Uint8Array.of(...slice.bytes(), 0, 1, id)));
  return Uint8Array.from(out);
}
