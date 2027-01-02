/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Byte-accurate Selkies WebSockets wire framing, binary opcode parsers and encoders, gzip
//! control compression, `0x09` piece reassembly, RFC-2198-style RED Opus extraction, and
//! pure server control-text parsing.
//!
//! Every binary WebSocket frame is discriminated by its leading opcode byte:
//! - `0x01`: Audio (plain `[0x01, flags] + opus`, RED `[0x01, flags, pts32, ...]`, or samples),
//!   with `AUDIO_QUIET = 0x80` marking silence-gate transitions.
//! - `0x02`: Client-to-server microphone Opus packet `[0x02, opus...]`.
//! - `0x03`: Striped JPEG `[0x03, flags, frame_id_be16, stripe_y_be16, jpeg...]`.
//! - `0x04`: Video frame `[0x04, (codec << 4) | flags, frame_id_be16, stripe_y_be16, width_be16, height_be16, ref_frame_be16, bitstream...]`.
//! - `0x05`: Gzip-compressed UTF-8 control text, bounded to [`MAX_INFLATED_BYTES`] on decode
//!   and compressed above [`WS_GZIP_MIN_BYTES`] on encode.
//! - `0x06`: Client-to-server webcam uplink `[0x06, codec, flags, payload...]`.
//! - `0x07`: Server path-probe padding, dropped unread.
//! - `0x08`: Lossless still-screen PNG tile, clear, or reset update matching Selkies
//!   `still_message`, or a part of one ([`crate::stills::Joiner`]).
//! - `0x09`: Piece of a larger binary message (`PIECE_FIRST`, `PIECE_LAST`, `PIECE_STARVES`,
//!   `PIECE_NARROWED`), reassembled up to [`MAX_REASSEMBLED_BYTES`].
//!
//! Every parser validates slice lengths and uses checked arithmetic so truncated, oversized, or
//! malformed frames return [`ClientCoreError::Protocol`] and never panic.

use std::io::{Read, Write};
use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use selkies_ui::contract::SessionRole;
use serde_json::{Map, Value};

use crate::chop::ChopMask;
use crate::types::{
    AudioPacket, ClientCoreError, EncodedJpegStripe, EncodedVideoFrame, PathPacingHint, Result,
    StillTileUpdate, VideoCodec,
};

/// Server-to-client Opus audio opcode (plain or RED).
pub const OPCODE_AUDIO: u8 = 0x01;
/// Client-to-server microphone Opus uplink opcode.
pub const OPCODE_MIC: u8 = 0x02;
/// Server-to-client striped JPEG opcode.
pub const OPCODE_JPEG: u8 = 0x03;
/// Server-to-client encoded video frame opcode.
pub const OPCODE_VIDEO: u8 = 0x04;
/// Bidirectional gzip-compressed UTF-8 control text opcode.
pub const OPCODE_GZIP: u8 = 0x05;
/// Client-to-server webcam uplink opcode.
pub const OPCODE_WEBCAM: u8 = 0x06;
/// Server-to-client path-probe padding opcode (ignored unread).
pub const OPCODE_PADDING: u8 = 0x07;
/// Server-to-client lossless still-screen PNG overlay update opcode.
pub const OPCODE_STILL: u8 = 0x08;
/// Server-to-client fragmented piece opcode.
pub const OPCODE_PIECE: u8 = 0x09;

/// Flag bit in byte 1 of an `0x01` audio frame indicating the server's silence gate closed.
pub const AUDIO_QUIET: u8 = 0x80;

/// `0x01` flag bit: the message holds samples (interleaved little-endian `f32`), not Opus.
pub const AUDIO_PCM: u8 = 0x40;

/// Video frame kind in the low nibble of `0x04` byte 1: predicted delta frame.
pub const FRAME_DELTA: u8 = 0x00;
/// Video frame kind in the low nibble of `0x04` byte 1: random-access keyframe (IDR / intra).
pub const FRAME_KEY: u8 = 0x01;
/// Video frame kind in the low nibble of `0x04` byte 1: non-IDR intra frame.
pub const FRAME_INTRA: u8 = 0x02;
/// Flag bit ORed into the low nibble of `0x04`/`0x03` byte 1 when a `[len_be16, chop...]`
/// seamless chop mask immediately follows the fixed header.
pub const FRAME_CHOP: u8 = 0x04;
/// Flag bit ORed into the low nibble of `0x04` byte 1 for long-term reference anchor frames.
pub const FRAME_ANCHOR: u8 = 0x08;

/// Byte length of the `0x03` JPEG stripe header ahead of the JPEG payload.
pub const JPEG_HEADER_LEN: usize = 6;
/// Byte length of the `0x04` video header ahead of the encoded bitstream.
pub const VIDEO_HEADER_LEN: usize = 12;
/// Byte length of the `0x06` webcam uplink header ahead of the encoded payload.
pub const WEBCAM_HEADER_LEN: usize = 3;
/// Byte length of the `0x08` still-screen fixed header (`[opcode, kind, stamp, width, height]`).
pub const STILL_HEADER_LEN: usize = 10;
/// Byte length of the `0x09` piece header (`[opcode, flags]`).
pub const PIECE_HEADER_LEN: usize = 2;

/// `0x09` piece flag marking the final piece that completes the message.
pub const PIECE_LAST: u8 = 0x01;
/// `0x09` piece flag marking the first piece of a message (resets any prior partial assembly).
pub const PIECE_FIRST: u8 = 0x02;
/// `0x09` piece flag indicating a frame took long enough to risk starving audio playback.
pub const PIECE_STARVES: u8 = 0x04;
/// `0x09` piece flag indicating the paced transport path narrowed.
pub const PIECE_NARROWED: u8 = 0x08;

/// Minimum control text size in bytes before outbound gzip wrapping (`0x05`) is applied.
pub const WS_GZIP_MIN_BYTES: usize = 512;
/// Hard ceiling for inflating `0x05` gzip control frames (16 MiB).
pub const MAX_INFLATED_BYTES: usize = 16 * 1024 * 1024;
/// Hard ceiling for reassembling `0x09` fragmented binary messages (16 MiB).
pub const MAX_REASSEMBLED_BYTES: usize = 16 * 1024 * 1024;

/// Still-screen `0x08` kind byte for a tile that finishes its refresh.
pub const STILL_KIND_TILE_FINAL: u8 = 0;
/// Still-screen `0x08` kind byte for a clear-rectangles update.
pub const STILL_KIND_CLEAR: u8 = 1;
/// Still-screen `0x08` kind byte for a full overlay reset.
pub const STILL_KIND_RESET: u8 = 2;
/// Still-screen `0x08` kind byte for a tile followed by more tiles in the same refresh.
pub const STILL_KIND_TILE_MORE: u8 = 3;
/// Still update kind of a part of a message, for a client that joins them.
pub const STILL_KIND_PART: u8 = 4;
/// Still update kind that ends a refresh whose last tile was not sent.
pub const STILL_KIND_END: u8 = 5;

/// Decodes the authoritative Selkies/pixelflux 4-bit codec nibble from a `0x04` header
/// (`data[1] >> 4`).
///
/// Matches `pixelflux::encoders::codec::Codec` and `web/selkies-web-core/lib/wire-codecs.ts`:
/// `1 = H264`, `2 = Vp8`, `3 = Vp9`, `4 = Av1`, `5 = H265`.
#[must_use]
pub const fn codec_from_wire_nibble(nibble: u8) -> Option<VideoCodec> {
    match nibble {
        1 => Some(VideoCodec::H264),
        2 => Some(VideoCodec::Vp8),
        3 => Some(VideoCodec::Vp9),
        4 => Some(VideoCodec::Av1),
        5 => Some(VideoCodec::H265),
        _ => None,
    }
}

/// Encodes a [`VideoCodec`] to its authoritative Selkies/pixelflux 4-bit wire nibble.
///
/// Returns `0` for [`VideoCodec::Jpeg`], which travels over opcode `0x03` rather than `0x04`.
#[must_use]
pub const fn codec_to_wire_nibble(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Jpeg => 0,
        VideoCodec::H264 => 1,
        VideoCodec::Vp8 => 2,
        VideoCodec::Vp9 => 3,
        VideoCodec::Av1 => 4,
        VideoCodec::H265 => 5,
    }
}

/// Wrap-safe 32-bit comparison matching `audioTsNewer` in `selkies-ws-core.ts`.
///
/// Returns `true` when `a` is strictly newer than `b` in modulo-`2^32` timestamp space.
#[must_use]
pub const fn audio_ts_newer(a: u32, b: u32) -> bool {
    let diff = a.wrapping_sub(b);
    diff != 0 && diff < 0x8000_0000
}

/// Stateful extractor for Selkies `0x01` audio frames supporting plain Opus, `AUDIO_QUIET`,
/// and RFC-2198-style RED deduplication matching `extractOpusFrames` in `selkies-ws-core.ts`.
#[derive(Clone, Debug, Default)]
pub struct AudioRedExtractor {
    last_audio_ts: Option<u32>,
}

impl AudioRedExtractor {
    /// Creates a fresh extractor with no prior RED anchor timestamp.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_audio_ts: None,
        }
    }

    /// Resets the tracked RED timestamp anchor (for example after stream reset).
    pub fn reset(&mut self) {
        self.last_audio_ts = None;
    }

    /// Returns the newest RED timestamp emitted so far, if RED mode is active.
    #[must_use]
    pub const fn last_timestamp(&self) -> Option<u32> {
        self.last_audio_ts
    }

    /// Extracts ordered [`AudioPacket`]s from one complete `0x01` binary frame.
    ///
    /// - `[0x01, AUDIO_QUIET]` alone emits one silence marker packet (`quiet: true`, empty `data`)
    ///   without resetting the RED anchor.
    /// - `AUDIO_PCM` or `n_red == 0` emits the payload as it is and clears the RED anchor.
    /// - `n_red > 0` parses the 32-bit PTS, `n_red` 4-byte redundant block headers, and the
    ///   1-byte primary header, anchoring on the primary block on the first RED packet and
    ///   emitting only blocks strictly newer than `last_audio_ts` thereafter.
    pub fn extract(&mut self, frame: &Bytes) -> Result<Vec<AudioPacket>> {
        if frame.len() < 2 {
            return Err(ClientCoreError::Protocol(
                "truncated 0x01 audio frame: fewer than 2 bytes".to_owned(),
            ));
        }
        if frame[0] != OPCODE_AUDIO {
            return Err(ClientCoreError::Protocol(format!(
                "expected 0x01 audio opcode, got 0x{:02x}",
                frame[0]
            )));
        }

        let flags = frame[1];
        let quiet = (flags & AUDIO_QUIET) != 0;

        if frame.len() == 2 {
            if quiet {
                return Ok(vec![AudioPacket {
                    quiet: true,
                    timestamp: None,
                    pcm: false,
                    data: Bytes::new(),
                }]);
            }
            return Ok(Vec::new());
        }

        let n_red = if flags & AUDIO_PCM != 0 {
            0
        } else {
            usize::from(flags & !AUDIO_QUIET)
        };
        if n_red == 0 {
            self.last_audio_ts = None;
            return Ok(vec![AudioPacket {
                quiet,
                timestamp: None,
                pcm: flags & AUDIO_PCM != 0,
                data: frame.slice(2..),
            }]);
        }

        // Fixed layout: [opcode, flags, pts(4)] + n_red * 4-byte headers + 1-byte primary header.
        let red_headers_len = n_red.checked_mul(4).ok_or_else(|| {
            self.last_audio_ts = None;
            ClientCoreError::Protocol("0x01 RED header length overflow".to_owned())
        })?;
        let header_end = 6usize
            .checked_add(red_headers_len)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| {
                self.last_audio_ts = None;
                ClientCoreError::Protocol("0x01 RED header offset overflow".to_owned())
            })?;

        if frame.len() < header_end {
            self.last_audio_ts = None;
            return Err(ClientCoreError::Protocol(format!(
                "truncated 0x01 RED audio header: len {} < required {header_end}",
                frame.len()
            )));
        }

        let pts = u32::from_be_bytes([frame[2], frame[3], frame[4], frame[5]]);
        let mut offsets_and_lens = Vec::with_capacity(n_red);
        let mut pos = 6usize;
        let mut declared_end = header_end;

        for _ in 0..n_red {
            let field = (u32::from(frame[pos + 1]) << 16)
                | (u32::from(frame[pos + 2]) << 8)
                | u32::from(frame[pos + 3]);
            let ts_offset = (field >> 10) & 0x3FFF;
            let block_len = usize::try_from(field & 0x3FF).unwrap_or(0);
            declared_end = declared_end.checked_add(block_len).ok_or_else(|| {
                self.last_audio_ts = None;
                ClientCoreError::Protocol("0x01 RED declared block length overflow".to_owned())
            })?;
            offsets_and_lens.push((ts_offset, block_len));
            pos += 4;
        }

        if declared_end > frame.len() {
            self.last_audio_ts = None;
            return Err(ClientCoreError::Protocol(format!(
                "truncated 0x01 RED audio payload: declared {declared_end} > len {}",
                frame.len()
            )));
        }

        let mut data_pos = header_end;
        let mut blocks = Vec::with_capacity(n_red + 1);
        for (ts_offset, block_len) in offsets_and_lens {
            let end = data_pos + block_len;
            blocks.push((pts.wrapping_sub(ts_offset), frame.slice(data_pos..end)));
            data_pos = end;
        }
        blocks.push((pts, frame.slice(data_pos..)));

        let selected: Vec<(u32, Bytes)> = if let Some(mut last) = self.last_audio_ts {
            let mut out = Vec::with_capacity(blocks.len());
            for (ts, buf) in blocks {
                if audio_ts_newer(ts, last) {
                    last = ts;
                    if !buf.is_empty() {
                        out.push((ts, buf));
                    }
                }
            }
            self.last_audio_ts = Some(last);
            out
        } else {
            self.last_audio_ts = Some(pts);
            let (_, primary) = blocks.pop().expect("blocks always contains primary");
            if primary.is_empty() {
                Vec::new()
            } else {
                vec![(pts, primary)]
            }
        };

        let last_idx = selected.len().saturating_sub(1);
        let packets = selected
            .into_iter()
            .enumerate()
            .map(|(idx, (ts, data))| AudioPacket {
                quiet: quiet && idx == last_idx,
                timestamp: Some(ts),
                pcm: false,
                data,
            })
            .collect();
        Ok(packets)
    }
}

/// Builds a plain `0x01` Opus audio wire frame (or a 2-byte `[0x01, AUDIO_QUIET]` silence
/// marker when `quiet` is `true` and `opus` is empty).
#[must_use]
pub fn encode_audio_frame(quiet: bool, opus: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(2 + opus.len());
    buf.put_u8(OPCODE_AUDIO);
    buf.put_u8(if quiet { AUDIO_QUIET } else { 0 });
    buf.extend_from_slice(opus);
    buf.freeze()
}

/// Builds an RFC-2198-style RED `0x01` audio wire frame carrying `redundant` blocks
/// (`(ts_offset, opus_bytes)`, oldest-first) followed by the `primary` block stamped at `pts`.
pub fn encode_audio_red_frame(
    quiet: bool,
    pts: u32,
    redundant: &[(u16, &[u8])],
    primary: &[u8],
) -> Result<Bytes> {
    if redundant.is_empty() || redundant.len() > 127 {
        return Err(ClientCoreError::Protocol(format!(
            "RED block count must be in 1..=127, got {}",
            redundant.len()
        )));
    }
    let n_red = u8::try_from(redundant.len()).expect("checked <= 127");
    let flags = n_red | if quiet { AUDIO_QUIET } else { 0 };

    let total_payload: usize = redundant
        .iter()
        .map(|(_, data)| data.len())
        .sum::<usize>()
        .saturating_add(primary.len());
    let mut buf = BytesMut::with_capacity(6 + redundant.len() * 4 + 1 + total_payload);
    buf.put_u8(OPCODE_AUDIO);
    buf.put_u8(flags);
    buf.put_u32(pts);

    for &(ts_offset, data) in redundant {
        if ts_offset > 0x3FFF {
            return Err(ClientCoreError::Protocol(format!(
                "RED timestamp offset {ts_offset} exceeds 14-bit maximum"
            )));
        }
        if data.len() > 0x3FF {
            return Err(ClientCoreError::Protocol(format!(
                "RED block length {} exceeds 10-bit maximum",
                data.len()
            )));
        }
        let field = (u32::from(ts_offset) << 10) | u32::try_from(data.len()).unwrap_or(0);
        // Leading byte has F=1 (more headers follow) and Opus block PT (111).
        buf.put_u8(0x80 | 111);
        buf.put_u8(((field >> 16) & 0xFF) as u8);
        buf.put_u8(((field >> 8) & 0xFF) as u8);
        buf.put_u8((field & 0xFF) as u8);
    }
    // Primary block header: F=0, PT=111.
    buf.put_u8(111);

    for &(_, data) in redundant {
        buf.extend_from_slice(data);
    }
    buf.extend_from_slice(primary);
    Ok(buf.freeze())
}

/// Builds a `0x02` client-to-server microphone Opus uplink frame (`[0x02, opus...]`).
#[must_use]
pub fn encode_mic_opus_frame(opus: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(1 + opus.len());
    buf.put_u8(OPCODE_MIC);
    buf.extend_from_slice(opus);
    buf.freeze()
}

/// Parses a `0x02` microphone Opus uplink frame, returning the raw Opus payload slice.
pub fn parse_mic_opus_frame(frame: &Bytes) -> Result<Bytes> {
    if frame.len() < 2 {
        return Err(ClientCoreError::Protocol(
            "truncated 0x02 microphone frame: missing Opus payload".to_owned(),
        ));
    }
    if frame[0] != OPCODE_MIC {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x02 microphone opcode, got 0x{:02x}",
            frame[0]
        )));
    }
    Ok(frame.slice(1..))
}

/// Parses a `0x03` 6-byte JPEG stripe frame (`[0x03, flags, frame_id_be16, stripe_y_be16, jpeg...]`).
pub fn parse_jpeg_stripe(frame: &Bytes) -> Result<EncodedJpegStripe> {
    if frame.len() <= JPEG_HEADER_LEN {
        return Err(ClientCoreError::Protocol(format!(
            "truncated 0x03 JPEG stripe: len {} <= header {JPEG_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0] != OPCODE_JPEG {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x03 JPEG opcode, got 0x{:02x}",
            frame[0]
        )));
    }
    let has_chop = (frame[1] & FRAME_CHOP) != 0;
    let frame_id = u16::from_be_bytes([frame[2], frame[3]]);
    let stripe_y = u16::from_be_bytes([frame[4], frame[5]]);
    let (chop, payload_offset) = if has_chop {
        parse_embedded_chop(frame, JPEG_HEADER_LEN)?
    } else {
        (None, JPEG_HEADER_LEN)
    };
    Ok(EncodedJpegStripe {
        frame_id,
        stripe_y,
        payload: frame.slice(payload_offset..),
        chop,
    })
}

fn parse_embedded_chop(frame: &Bytes, header_len: usize) -> Result<(Option<Arc<ChopMask>>, usize)> {
    if frame.len() <= header_len + 2 {
        return Err(ClientCoreError::Protocol(
            "truncated frame-attached chop mask length".to_owned(),
        ));
    }
    let chop_len = usize::from(u16::from_be_bytes([
        frame[header_len],
        frame[header_len + 1],
    ]));
    let start = header_len + 2;
    let end = start.saturating_add(chop_len);
    if end >= frame.len() {
        return Err(ClientCoreError::Protocol(format!(
            "frame-attached chop length {chop_len} leaves no media payload (frame len {})",
            frame.len()
        )));
    }
    let mask = ChopMask::decode(&frame[start..end])
        .map_err(|err| ClientCoreError::Protocol(format!("invalid frame-attached chop: {err}")))?;
    Ok((Some(Arc::new(mask)), end))
}

/// Builds a `0x03` 6-byte JPEG stripe wire frame.
#[must_use]
pub fn encode_jpeg_stripe(frame_id: u16, stripe_y: u16, flags: u8, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(JPEG_HEADER_LEN + payload.len());
    buf.put_u8(OPCODE_JPEG);
    buf.put_u8(flags);
    buf.put_u16(frame_id);
    buf.put_u16(stripe_y);
    buf.extend_from_slice(payload);
    buf.freeze()
}

/// Parses a `0x04` 12-byte encoded video frame header and bitstream payload.
pub fn parse_video_frame(frame: &Bytes) -> Result<EncodedVideoFrame> {
    if frame.len() <= VIDEO_HEADER_LEN {
        return Err(ClientCoreError::Protocol(format!(
            "truncated 0x04 video frame: len {} <= header {VIDEO_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0] != OPCODE_VIDEO {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x04 video opcode, got 0x{:02x}",
            frame[0]
        )));
    }
    let type_byte = frame[1];
    let codec = codec_from_wire_nibble(type_byte >> 4).ok_or_else(|| {
        ClientCoreError::Protocol(format!(
            "unknown 0x04 video codec nibble: 0x{:x}",
            type_byte >> 4
        ))
    })?;
    let is_anchor = (type_byte & FRAME_ANCHOR) != 0;
    let has_chop = (type_byte & FRAME_CHOP) != 0;
    let frame_kind = type_byte & 0x03;
    let is_keyframe = frame_kind == FRAME_KEY;
    let (chop, payload_offset) = if has_chop {
        parse_embedded_chop(frame, VIDEO_HEADER_LEN)?
    } else {
        (None, VIDEO_HEADER_LEN)
    };

    Ok(EncodedVideoFrame {
        codec,
        is_keyframe,
        is_anchor,
        frame_id: u16::from_be_bytes([frame[2], frame[3]]),
        stripe_y: u16::from_be_bytes([frame[4], frame[5]]),
        width: u16::from_be_bytes([frame[6], frame[7]]),
        height: u16::from_be_bytes([frame[8], frame[9]]),
        reference_frame_id: u16::from_be_bytes([frame[10], frame[11]]),
        payload: frame.slice(payload_offset..),
        chop,
    })
}

/// Builds a `0x04` 12-byte encoded video wire frame.
///
/// Fails with [`ClientCoreError::Protocol`] if `frame.codec` is [`VideoCodec::Jpeg`] (which uses
/// opcode `0x03`) or if `frame.payload` is empty.
pub fn encode_video_frame(frame: &EncodedVideoFrame) -> Result<Bytes> {
    if frame.codec == VideoCodec::Jpeg {
        return Err(ClientCoreError::Protocol(
            "JPEG frames must be encoded with opcode 0x03, not 0x04".to_owned(),
        ));
    }
    if frame.payload.is_empty() {
        return Err(ClientCoreError::Protocol(
            "cannot encode 0x04 video frame with empty payload".to_owned(),
        ));
    }
    let encoded_chop = frame
        .chop
        .as_deref()
        .map(|mask| {
            mask.encode().ok_or_else(|| {
                ClientCoreError::Protocol("chop mask exceeds wire bounds".to_owned())
            })
        })
        .transpose()?;
    let kind = if frame.is_keyframe {
        FRAME_KEY
    } else {
        FRAME_DELTA
    };
    let flags = kind
        | if frame.is_anchor { FRAME_ANCHOR } else { 0 }
        | if encoded_chop.is_some() {
            FRAME_CHOP
        } else {
            0
        };
    let type_byte = (codec_to_wire_nibble(frame.codec) << 4) | (flags & 0x0F);

    let extra = encoded_chop.as_ref().map_or(0, |c| 2 + c.len());
    let mut buf = BytesMut::with_capacity(VIDEO_HEADER_LEN + extra + frame.payload.len());
    buf.put_u8(OPCODE_VIDEO);
    buf.put_u8(type_byte);
    buf.put_u16(frame.frame_id);
    buf.put_u16(frame.stripe_y);
    buf.put_u16(frame.width);
    buf.put_u16(frame.height);
    buf.put_u16(frame.reference_frame_id);
    if let Some(chop_bytes) = encoded_chop {
        let len = u16::try_from(chop_bytes.len())
            .map_err(|_| ClientCoreError::Protocol("chop payload exceeds u16".to_owned()))?;
        buf.put_u16(len);
        buf.extend_from_slice(&chop_bytes);
    }
    buf.extend_from_slice(&frame.payload);
    Ok(buf.freeze())
}

/// Returns `true` when outbound control text should be gzip-wrapped in a `0x05` binary frame.
#[must_use]
pub const fn should_gzip_control(text: &str, gz_enabled: bool) -> bool {
    gz_enabled && text.len() > WS_GZIP_MIN_BYTES
}

/// Compresses UTF-8 control text into a `0x05` binary frame (`[0x05, gzip_bytes...]`) at level 6.
pub fn encode_gzip_control_frame(text: &str) -> Result<Bytes> {
    let mut out = Vec::with_capacity(text.len() / 4 + 32);
    out.push(OPCODE_GZIP);
    let mut encoder = GzEncoder::new(out, Compression::new(6));
    encoder
        .write_all(text.as_bytes())
        .map_err(|e| ClientCoreError::Protocol(format!("gzip control encode failed: {e}")))?;
    let finished = encoder
        .finish()
        .map_err(|e| ClientCoreError::Protocol(format!("gzip control finish failed: {e}")))?;
    Ok(Bytes::from(finished))
}

/// Inflates raw gzip bytes into a UTF-8 string, refusing payloads that expand past `max_bytes`.
pub fn inflate_gzip_payload(payload: &[u8], max_bytes: usize) -> Result<String> {
    if payload.is_empty() {
        return Err(ClientCoreError::Protocol(
            "empty 0x05 gzip control payload".to_owned(),
        ));
    }
    let mut decoder = GzDecoder::new(payload);
    let mut inflated = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1);
    (&mut decoder)
        .take(limit)
        .read_to_end(&mut inflated)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                ClientCoreError::Protocol("truncated 0x05 gzip control stream".to_owned())
            } else {
                ClientCoreError::Protocol(format!("corrupt 0x05 gzip control stream: {e}"))
            }
        })?;
    if inflated.len() > max_bytes {
        return Err(ClientCoreError::Protocol(format!(
            "0x05 gzip control frame inflates past {max_bytes}-byte ceiling"
        )));
    }
    String::from_utf8(inflated).map_err(|_| {
        ClientCoreError::Protocol("0x05 inflated bytes are not valid UTF-8".to_owned())
    })
}

/// Parses and inflates a `0x05` gzip control frame up to [`MAX_INFLATED_BYTES`] (16 MiB).
pub fn parse_gzip_control_frame(frame: &[u8]) -> Result<String> {
    if frame.len() < 2 {
        return Err(ClientCoreError::Protocol(
            "truncated 0x05 gzip control frame".to_owned(),
        ));
    }
    if frame[0] != OPCODE_GZIP {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x05 gzip opcode, got 0x{:02x}",
            frame[0]
        )));
    }
    inflate_gzip_payload(&frame[1..], MAX_INFLATED_BYTES)
}

/// Builds a `0x06` 3-byte client-to-server webcam uplink frame (`[0x06, codec, flags, payload...]`).
#[must_use]
pub fn encode_webcam_frame(codec_byte: u8, flags: u8, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(WEBCAM_HEADER_LEN + payload.len());
    buf.put_u8(OPCODE_WEBCAM);
    buf.put_u8(codec_byte);
    buf.put_u8(flags);
    buf.extend_from_slice(payload);
    buf.freeze()
}

/// Parses a `0x06` webcam uplink frame into `(codec_byte, flags, payload)`.
pub fn parse_webcam_frame(frame: &Bytes) -> Result<(u8, u8, Bytes)> {
    if frame.len() <= WEBCAM_HEADER_LEN {
        return Err(ClientCoreError::Protocol(format!(
            "truncated 0x06 webcam frame: len {} <= header {WEBCAM_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0] != OPCODE_WEBCAM {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x06 webcam opcode, got 0x{:02x}",
            frame[0]
        )));
    }
    Ok((frame[1], frame[2], frame.slice(WEBCAM_HEADER_LEN..)))
}

/// Builds a `0x07` path-probe padding frame of at least 1 byte.
#[must_use]
pub fn encode_padding_frame(total_len: usize) -> Bytes {
    let len = total_len.max(1);
    let mut buf = vec![0u8; len];
    buf[0] = OPCODE_PADDING;
    Bytes::from(buf)
}

/// Returns `true` if `frame` is a `0x07` path-probe padding frame.
#[must_use]
pub fn is_padding_frame(frame: &[u8]) -> bool {
    frame.first().copied() == Some(OPCODE_PADDING)
}

/// Parses a `0x08` lossless still-screen update matching `crates/selkies/src/ws/protocol.rs::still_message`.
pub fn parse_still_update(frame: &Bytes) -> Result<StillTileUpdate> {
    if frame.len() < STILL_HEADER_LEN {
        return Err(ClientCoreError::Protocol(format!(
            "truncated 0x08 still update: len {} < header {STILL_HEADER_LEN}",
            frame.len()
        )));
    }
    if frame[0] != OPCODE_STILL {
        return Err(ClientCoreError::Protocol(format!(
            "expected 0x08 still opcode, got 0x{:02x}",
            frame[0]
        )));
    }

    let kind = frame[1];
    let stamp = u32::from_be_bytes([frame[2], frame[3], frame[4], frame[5]]);
    let frame_width = u16::from_be_bytes([frame[6], frame[7]]);
    let frame_height = u16::from_be_bytes([frame[8], frame[9]]);

    match kind {
        STILL_KIND_TILE_FINAL | STILL_KIND_TILE_MORE => {
            let min_tile_len = STILL_HEADER_LEN + 8;
            if frame.len() <= min_tile_len {
                return Err(ClientCoreError::Protocol(format!(
                    "truncated 0x08 still tile: len {} <= {min_tile_len}",
                    frame.len()
                )));
            }
            let rect = [
                u16::from_be_bytes([frame[10], frame[11]]),
                u16::from_be_bytes([frame[12], frame[13]]),
                u16::from_be_bytes([frame[14], frame[15]]),
                u16::from_be_bytes([frame[16], frame[17]]),
            ];
            Ok(StillTileUpdate::Tile {
                stamp,
                frame_width,
                frame_height,
                rect,
                more: kind == STILL_KIND_TILE_MORE,
                png: frame.slice(min_tile_len..),
            })
        }
        STILL_KIND_CLEAR => {
            let body_len = frame.len() - STILL_HEADER_LEN;
            if !body_len.is_multiple_of(8) {
                return Err(ClientCoreError::Protocol(format!(
                    "truncated 0x08 still clear rect list: body len {body_len} is not a multiple of 8"
                )));
            }
            let rect_count = body_len / 8;
            let mut rects = Vec::with_capacity(rect_count);
            for i in 0..rect_count {
                let off = STILL_HEADER_LEN + i * 8;
                rects.push([
                    u16::from_be_bytes([frame[off], frame[off + 1]]),
                    u16::from_be_bytes([frame[off + 2], frame[off + 3]]),
                    u16::from_be_bytes([frame[off + 4], frame[off + 5]]),
                    u16::from_be_bytes([frame[off + 6], frame[off + 7]]),
                ]);
            }
            Ok(StillTileUpdate::Clear {
                stamp,
                frame_width,
                frame_height,
                rects,
            })
        }
        STILL_KIND_RESET => Ok(StillTileUpdate::Reset {
            stamp,
            frame_width,
            frame_height,
        }),
        other => Err(ClientCoreError::Protocol(format!(
            "unknown 0x08 still update kind: {other}"
        ))),
    }
}

/// Encodes a [`StillTileUpdate`] into its exact Selkies `0x08` wire representation.
#[must_use]
pub fn encode_still_update(update: &StillTileUpdate) -> Bytes {
    match update {
        StillTileUpdate::End { stamp } => {
            let mut buf = BytesMut::with_capacity(6);
            buf.put_u8(OPCODE_STILL);
            buf.put_u8(STILL_KIND_END);
            buf.put_u32(*stamp);
            buf.freeze()
        }
        StillTileUpdate::Tile {
            stamp,
            frame_width,
            frame_height,
            rect,
            more,
            png,
        } => {
            let kind = if *more {
                STILL_KIND_TILE_MORE
            } else {
                STILL_KIND_TILE_FINAL
            };
            let mut buf = BytesMut::with_capacity(STILL_HEADER_LEN + 8 + png.len());
            buf.put_u8(OPCODE_STILL);
            buf.put_u8(kind);
            buf.put_u32(*stamp);
            buf.put_u16(*frame_width);
            buf.put_u16(*frame_height);
            for coord in rect {
                buf.put_u16(*coord);
            }
            buf.extend_from_slice(png);
            buf.freeze()
        }
        StillTileUpdate::Clear {
            stamp,
            frame_width,
            frame_height,
            rects,
        } => {
            let mut buf = BytesMut::with_capacity(STILL_HEADER_LEN + rects.len() * 8);
            buf.put_u8(OPCODE_STILL);
            buf.put_u8(STILL_KIND_CLEAR);
            buf.put_u32(*stamp);
            buf.put_u16(*frame_width);
            buf.put_u16(*frame_height);
            for rect in rects {
                for coord in rect {
                    buf.put_u16(*coord);
                }
            }
            buf.freeze()
        }
        StillTileUpdate::Reset {
            stamp,
            frame_width,
            frame_height,
        } => {
            let mut buf = BytesMut::with_capacity(STILL_HEADER_LEN);
            buf.put_u8(OPCODE_STILL);
            buf.put_u8(STILL_KIND_RESET);
            buf.put_u32(*stamp);
            buf.put_u16(*frame_width);
            buf.put_u16(*frame_height);
            buf.freeze()
        }
    }
}

/// Outcome of pushing one `0x09` fragmented piece into [`PieceReassembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PieceResult {
    /// Congestion / audio-starvation hint extracted from the piece flags.
    pub pacing: PathPacingHint,
    /// Completed reassembled binary message when `PIECE_LAST` was set.
    pub completed: Option<Bytes>,
}

/// Bounded reassembler for Selkies `0x09` fragmented binary messages.
///
/// Enforces [`MAX_REASSEMBLED_BYTES`] (16 MiB by default) and discards orphan continuation
/// pieces that arrive without a preceding `PIECE_FIRST`.
#[derive(Clone, Debug)]
pub struct PieceReassembler {
    buffer: Vec<u8>,
    active: bool,
    max_bytes: usize,
}

impl Default for PieceReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl PieceReassembler {
    /// Creates a reassembler bounded to [`MAX_REASSEMBLED_BYTES`] (16 MiB).
    #[must_use]
    pub const fn new() -> Self {
        Self::with_max_bytes(MAX_REASSEMBLED_BYTES)
    }

    /// Creates a reassembler bounded to `max_bytes`.
    #[must_use]
    pub const fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            active: false,
            max_bytes,
        }
    }

    /// Clears any in-progress reassembly buffer.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.active = false;
    }

    /// Returns the number of bytes currently buffered for an in-progress message.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Consumes one `0x09` wire piece, returning its [`PathPacingHint`] and the reassembled
    /// message once `PIECE_LAST` arrives.
    pub fn push(&mut self, frame: &[u8]) -> Result<PieceResult> {
        if frame.len() < PIECE_HEADER_LEN {
            return Err(ClientCoreError::Protocol(format!(
                "truncated 0x09 piece frame: len {} < header {PIECE_HEADER_LEN}",
                frame.len()
            )));
        }
        if frame[0] != OPCODE_PIECE {
            return Err(ClientCoreError::Protocol(format!(
                "expected 0x09 piece opcode, got 0x{:02x}",
                frame[0]
            )));
        }

        let flags = frame[1];
        let pacing = PathPacingHint {
            audio_starves: (flags & PIECE_STARVES) != 0,
            path_narrowed: (flags & PIECE_NARROWED) != 0,
        };
        let payload = &frame[PIECE_HEADER_LEN..];

        if (flags & PIECE_FIRST) != 0 {
            self.buffer.clear();
            self.active = true;
        } else if !self.active {
            return Err(ClientCoreError::Protocol(
                "orphan 0x09 piece received without PIECE_FIRST".to_owned(),
            ));
        }

        let next_len = self.buffer.len().checked_add(payload.len());
        if next_len.is_none_or(|len| len > self.max_bytes) {
            self.reset();
            return Err(ClientCoreError::Protocol(format!(
                "reassembled 0x09 message exceeds {}-byte ceiling",
                self.max_bytes
            )));
        }

        self.buffer.extend_from_slice(payload);

        if (flags & PIECE_LAST) != 0 {
            self.active = false;
            let completed = Bytes::from(std::mem::take(&mut self.buffer));
            Ok(PieceResult {
                pacing,
                completed: Some(completed),
            })
        } else {
            Ok(PieceResult {
                pacing,
                completed: None,
            })
        }
    }
}

/// Splits `message` into one or more `0x09` pieces with payloads of at most `max_piece_payload`
/// bytes, applying `PIECE_FIRST`, `PIECE_LAST`, and any extra pacing bits (`PIECE_STARVES` /
/// `PIECE_NARROWED`).
pub fn encode_pieces(
    message: &[u8],
    max_piece_payload: usize,
    extra_flags: u8,
) -> Result<Vec<Bytes>> {
    if max_piece_payload == 0 {
        return Err(ClientCoreError::Protocol(
            "piece payload size must be greater than zero".to_owned(),
        ));
    }
    let pacing_bits = extra_flags & (PIECE_STARVES | PIECE_NARROWED);
    if message.is_empty() {
        let mut buf = BytesMut::with_capacity(PIECE_HEADER_LEN);
        buf.put_u8(OPCODE_PIECE);
        buf.put_u8(PIECE_FIRST | PIECE_LAST | pacing_bits);
        return Ok(vec![buf.freeze()]);
    }

    let chunks: Vec<&[u8]> = message.chunks(max_piece_payload).collect();
    let last_idx = chunks.len() - 1;
    let mut out = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let mut flags = pacing_bits;
        if idx == 0 {
            flags |= PIECE_FIRST;
        }
        if idx == last_idx {
            flags |= PIECE_LAST;
        }
        let mut buf = BytesMut::with_capacity(PIECE_HEADER_LEN + chunk.len());
        buf.put_u8(OPCODE_PIECE);
        buf.put_u8(flags);
        buf.extend_from_slice(chunk);
        out.push(buf.freeze());
    }
    Ok(out)
}

/// Parsed representation of a non-fragmented Selkies binary WebSocket frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedBinaryFrame {
    /// Opcode `0x01`: zero or more ordered Opus audio packets after RED extraction.
    Audio(Vec<AudioPacket>),
    /// Opcode `0x02`: microphone Opus uplink packet.
    MicOpus(Bytes),
    /// Opcode `0x03`: striped JPEG frame segment.
    JpegStripe(EncodedJpegStripe),
    /// Opcode `0x04`: encoded video frame or stripe.
    VideoFrame(EncodedVideoFrame),
    /// Opcode `0x05`: inflated UTF-8 control text.
    GzipControl(String),
    /// Opcode `0x06`: webcam uplink `(codec_byte, flags, payload)`.
    Webcam {
        /// Encoded webcam codec tag.
        codec_byte: u8,
        /// Keyframe / rotation / flip flags byte.
        flags: u8,
        /// Encoded webcam frame payload.
        payload: Bytes,
    },
    /// Opcode `0x07`: path-probe padding (ignored).
    Padding(usize),
    /// Opcode `0x08`: lossless PNG still-screen update.
    Still(StillTileUpdate),
    /// Opcode `0x09`: fragmented piece (must be fed into [`PieceReassembler`]).
    Piece(Bytes),
}

/// Parses one raw binary WebSocket frame according to its leading Selkies opcode byte.
pub fn parse_binary_frame(
    frame: Bytes,
    audio_red: &mut AudioRedExtractor,
) -> Result<ParsedBinaryFrame> {
    let Some(&opcode) = frame.first() else {
        return Err(ClientCoreError::Protocol(
            "empty binary WebSocket frame".to_owned(),
        ));
    };
    match opcode {
        OPCODE_AUDIO => Ok(ParsedBinaryFrame::Audio(audio_red.extract(&frame)?)),
        OPCODE_MIC => Ok(ParsedBinaryFrame::MicOpus(parse_mic_opus_frame(&frame)?)),
        OPCODE_JPEG => Ok(ParsedBinaryFrame::JpegStripe(parse_jpeg_stripe(&frame)?)),
        OPCODE_VIDEO => Ok(ParsedBinaryFrame::VideoFrame(parse_video_frame(&frame)?)),
        OPCODE_GZIP => Ok(ParsedBinaryFrame::GzipControl(parse_gzip_control_frame(
            &frame,
        )?)),
        OPCODE_WEBCAM => {
            let (codec_byte, flags, payload) = parse_webcam_frame(&frame)?;
            Ok(ParsedBinaryFrame::Webcam {
                codec_byte,
                flags,
                payload,
            })
        }
        OPCODE_PADDING => Ok(ParsedBinaryFrame::Padding(frame.len())),
        OPCODE_STILL => Ok(ParsedBinaryFrame::Still(parse_still_update(&frame)?)),
        OPCODE_PIECE => Ok(ParsedBinaryFrame::Piece(frame)),
        other => Err(ClientCoreError::Protocol(format!(
            "unknown binary WebSocket opcode: 0x{other:02x}"
        ))),
    }
}

/// Pure parsed result of one server-to-client text control message.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerControlAction {
    /// Server echoed `_gz,1`, enabling outbound gzip wrapping for large control text sends.
    EnableGzipTx,
    /// Server ping requiring an immediate text pong reply (`_ping,<n>` -> `_pong,<n>`,
    /// `ping` -> `pong`, etc.).
    ReplyPong(String),
    /// Server echoed a client-originated `_sent,<seq>` timing probe.
    SentEcho(u64),
    /// Server answered a client-originated ping with a pong (optional numeric tag).
    PongReceived(Option<u64>),
    /// Server published its policy and effective settings object (`server_settings`).
    ServerSettings(Map<String, Value>),
    /// Server reported or updated the client's effective session role (and optional gamepad
    /// slot grant from `AUTH_SUCCESS` / `ROLE_UPDATE`).
    RoleChanged {
        /// Effective role assigned by the server.
        role: SessionRole,
        /// Optional gamepad grant inferred from a non-null `slot` field.
        pad_grant: Option<bool>,
        /// Whether the client came to control the session and watches, every place for that being
        /// taken.
        limited: bool,
    },
    /// Server updated per-viewer input or gamepad grants (`MK_ACCESS`, `viewer_grants`).
    ViewerGrantsChanged {
        /// Updated pointer/keyboard grant when specified.
        input: Option<bool>,
        /// Updated gamepad grant when specified.
        pad: Option<bool>,
    },
    /// Server cursor image or visibility payload (`cursor,...`).
    CursorUpdate(String),
    /// The message is one of the clipboard's, for a [`crate::input::ClipboardReceiver`].
    Clipboard,
    /// Server requested gamepad rumble haptics (`0.0..=1.0`).
    GamepadRumble {
        /// Zero-based gamepad slot index.
        slot: u8,
        /// Strong (low-frequency) motor magnitude clamped to `0.0..=1.0`.
        strong: f32,
        /// Weak (high-frequency) motor magnitude clamped to `0.0..=1.0`.
        weak: f32,
        /// Duration in milliseconds.
        duration_ms: u32,
    },
    /// Server announced realized stream dimensions (`stream_resolution`), carrying raw JSON
    /// so higher layers can still observe it as `ControlText`.
    StreamResolution {
        /// Realized stream width in pixels.
        width: u32,
        /// Realized stream height in pixels.
        height: u32,
        /// Optional target display identifier (`displayId`).
        display_id: Option<String>,
        /// Original raw JSON message.
        raw: String,
    },
    /// Server terminated the connection with an operator-facing reason (`KILL <reason>`).
    ServerKill(String),
    /// Generic control-plane text forwarded verbatim as [`crate::TransportEvent::ControlText`].
    ControlText(String),
}

/// The longest text that is read as anything but a copy, whose parts make no tree. JSON takes up to
/// a hundred times its length once it is read, and a short gzipped message may hold megabytes of it.
pub const LONGEST_CONTROL_TEXT: usize = 1 << 20;

/// Whether a text is short enough for what it is to be read ([`LONGEST_CONTROL_TEXT`]).
#[must_use]
pub fn is_readable(text: &str) -> bool {
    text.len() <= LONGEST_CONTROL_TEXT || text.starts_with("clipboard")
}

/// Parses a server-to-client UTF-8 control text message into a typed [`ServerControlAction`].
///
/// Recognizes both Selkies' wire verbs (`_gz,1`, `_ping,<n>`, `_pong,<n>`, `_sent,<n>`, `ping`,
/// `pong`, `AUTH_SUCCESS,{...}`, `ROLE_UPDATE,{...}`, `MK_ACCESS,0|1`, `cursor,{...}`,
/// `clipboard,<b64>` and the rest of the clipboard's, `system,{"action":"rumble,..."}`, `KILL ...`) and
/// structured JSON messages (`server_settings`, `role`, `viewer_grants`, `cursor`,
/// `rumble`, `ping`, `stream_resolution`). Unrecognized messages fall through to
/// [`ServerControlAction::ControlText`].
#[must_use]
pub fn parse_server_control(text: &str) -> ServerControlAction {
    if text == "_gz,1" {
        return ServerControlAction::EnableGzipTx;
    }
    if let Some(rest) = text.strip_prefix("_ping,") {
        return ServerControlAction::ReplyPong(format!("_pong,{rest}"));
    }
    if text == "ping" {
        return ServerControlAction::ReplyPong("pong".to_owned());
    }
    if let Some(rest) = text.strip_prefix("ping,") {
        return ServerControlAction::ReplyPong(format!("pong,{rest}"));
    }
    if let Some(rest) = text.strip_prefix("ping ") {
        return ServerControlAction::ReplyPong(format!("pong {rest}"));
    }
    if let Some(rest) = text.strip_prefix("_sent,")
        && let Ok(seq) = rest.trim().parse::<u64>()
    {
        return ServerControlAction::SentEcho(seq);
    }
    if text == "pong" {
        return ServerControlAction::PongReceived(None);
    }
    if let Some(rest) = text
        .strip_prefix("_pong,")
        .or_else(|| text.strip_prefix("pong,"))
        .or_else(|| text.strip_prefix("pong "))
    {
        return ServerControlAction::PongReceived(rest.trim().parse::<u64>().ok());
    }
    if let Some(reason) = text.strip_prefix("KILL ") {
        return ServerControlAction::ServerKill(reason.to_owned());
    }
    if let Some(payload) = text
        .strip_prefix("AUTH_SUCCESS,")
        .or_else(|| text.strip_prefix("ROLE_UPDATE,"))
        && let Some(action) = parse_role_verdict_json(payload)
    {
        return action;
    }
    if let Some(rest) = text.strip_prefix("MK_ACCESS,") {
        let level = rest.split(',').next().unwrap_or("").trim();
        if let Ok(v) = level.parse::<i32>() {
            return ServerControlAction::ViewerGrantsChanged {
                input: Some(v == 1),
                pad: None,
            };
        }
    }
    if let Some(role_str) = text.strip_prefix("role,")
        && let Some(role) = parse_role_str(role_str)
    {
        return ServerControlAction::RoleChanged {
            role,
            pad_grant: None,
            limited: false,
        };
    }
    if let Some(payload) = text.strip_prefix("viewer_grants,")
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(payload)
    {
        return parse_viewer_grants_map(&map, text);
    }
    if let Some(payload) = text.strip_prefix("cursor,") {
        return ServerControlAction::CursorUpdate(payload.to_owned());
    }
    if text.starts_with("clipboard,") || text.starts_with("clipboard_") {
        return ServerControlAction::Clipboard;
    }
    if let Some(rest) = text.strip_prefix("rumble,")
        && let Some(action) = parse_rumble_csv(rest)
    {
        return action;
    }
    if let Some(payload) = text.strip_prefix("system,")
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(payload)
        && let Some(action_str) = map.get("action").and_then(Value::as_str)
        && let Some(rest) = action_str.strip_prefix("rumble,")
        && let Some(action) = parse_rumble_csv(rest)
    {
        return action;
    }

    if text.starts_with('{')
        && let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(text)
    {
        let msg_type = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match msg_type.as_str() {
            "server_settings" => {
                if let Some(Value::Object(settings)) = map.remove("settings") {
                    return ServerControlAction::ServerSettings(settings);
                }
            }
            "role" => {
                if let Some(role) = map
                    .get("role")
                    .and_then(Value::as_str)
                    .and_then(parse_role_str)
                {
                    let pad_grant = slot_value_to_pad_grant(map.get("slot"));
                    return ServerControlAction::RoleChanged {
                        role,
                        pad_grant,
                        limited: false,
                    };
                }
            }
            "viewer_grants" => {
                return parse_viewer_grants_map(&map, text);
            }
            "cursor" => {
                return ServerControlAction::CursorUpdate(text.to_owned());
            }
            "rumble" => {
                if let Some(action) = parse_rumble_json(&map) {
                    return action;
                }
            }
            "ping" => {
                if let Some(seq) = map
                    .get("seq")
                    .or_else(|| map.get("id"))
                    .and_then(Value::as_u64)
                {
                    return ServerControlAction::ReplyPong(format!("pong,{seq}"));
                }
                return ServerControlAction::ReplyPong("pong".to_owned());
            }
            "stream_resolution" => {
                let width = map
                    .get("width")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let height = map
                    .get("height")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                if width > 0 && height > 0 {
                    let display_id = map
                        .get("displayId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    return ServerControlAction::StreamResolution {
                        width,
                        height,
                        display_id,
                        raw: text.to_owned(),
                    };
                }
            }
            _ => {}
        }
    }

    ServerControlAction::ControlText(text.to_owned())
}

fn parse_role_str(raw: &str) -> Option<SessionRole> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "controller" => Some(SessionRole::Controller),
        "collaborator" => Some(SessionRole::Collaborator),
        "viewer" => Some(SessionRole::Viewer),
        _ => None,
    }
}

fn slot_value_to_pad_grant(slot: Option<&Value>) -> Option<bool> {
    match slot {
        None => None,
        Some(Value::Null) => Some(false),
        Some(Value::Number(_)) => Some(true),
        Some(Value::Array(items)) => Some(!items.is_empty()),
        Some(Value::String(s)) => Some(!s.trim().is_empty()),
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Object(_)) => Some(false),
    }
}

fn parse_role_verdict_json(payload: &str) -> Option<ServerControlAction> {
    let Value::Object(map) = serde_json::from_str::<Value>(payload).ok()? else {
        return None;
    };
    let role = map.get("role")?.as_str().and_then(parse_role_str)?;
    let pad_grant = slot_value_to_pad_grant(map.get("slot"));
    let limited = map.get("limited").and_then(Value::as_bool) == Some(true);
    Some(ServerControlAction::RoleChanged {
        role,
        pad_grant,
        limited,
    })
}

fn parse_viewer_grants_map(map: &Map<String, Value>, fallback: &str) -> ServerControlAction {
    let input = map.get("input").and_then(Value::as_bool);
    let pad = map.get("pad").and_then(Value::as_bool);
    if input.is_some() || pad.is_some() {
        ServerControlAction::ViewerGrantsChanged { input, pad }
    } else {
        ServerControlAction::ControlText(fallback.to_owned())
    }
}

fn clamp_rumble_motor(value: f64) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    (value.clamp(0.0, 1.0)) as f32
}

fn parse_rumble_csv(csv: &str) -> Option<ServerControlAction> {
    let mut parts = csv.split(',');
    let slot = parts.next()?.trim().parse::<u8>().ok()?;
    let strong = clamp_rumble_motor(parts.next()?.trim().parse::<f64>().ok()?);
    let weak = clamp_rumble_motor(parts.next()?.trim().parse::<f64>().ok()?);
    let duration_ms = parts.next()?.trim().parse::<u32>().ok()?;
    Some(ServerControlAction::GamepadRumble {
        slot,
        strong,
        weak,
        duration_ms,
    })
}

fn parse_rumble_json(map: &Map<String, Value>) -> Option<ServerControlAction> {
    let slot = u8::try_from(map.get("slot")?.as_u64()?).ok()?;
    let strong = clamp_rumble_motor(map.get("strong")?.as_f64()?);
    let weak = clamp_rumble_motor(map.get("weak")?.as_f64()?);
    let duration_ms = u32::try_from(map.get("duration_ms")?.as_u64()?).ok()?;
    Some(ServerControlAction::GamepadRumble {
        slot,
        strong,
        weak,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_plain_and_quiet_round_trip() {
        let mut extractor = AudioRedExtractor::new();

        let plain = encode_audio_frame(false, &[0xFC, 0x01, 0x02, 0x03]);
        let packets = extractor.extract(&plain).expect("plain audio parses");
        assert_eq!(
            packets,
            vec![AudioPacket {
                quiet: false,
                timestamp: None,
                pcm: false,
                data: Bytes::from_static(&[0xFC, 0x01, 0x02, 0x03]),
            }]
        );

        let quiet_marker = encode_audio_frame(true, &[]);
        assert_eq!(&quiet_marker[..], &[OPCODE_AUDIO, AUDIO_QUIET]);
        let packets = extractor
            .extract(&quiet_marker)
            .expect("quiet marker parses");
        assert_eq!(
            packets,
            vec![AudioPacket {
                quiet: true,
                timestamp: None,
                pcm: false,
                data: Bytes::new(),
            }]
        );

        let quiet_with_tail = encode_audio_frame(true, &[0xAA, 0xBB]);
        let packets = extractor
            .extract(&quiet_with_tail)
            .expect("quiet tail parses");
        assert_eq!(packets.len(), 1);
        assert!(packets[0].quiet);
        assert_eq!(&packets[0].data[..], &[0xAA, 0xBB]);

        // Samples as they are, whose bit counts no redundant blocks.
        let samples = Bytes::from_static(&[OPCODE_AUDIO, AUDIO_PCM | AUDIO_QUIET, 0, 0, 0, 0x3F]);
        let packets = extractor.extract(&samples).expect("samples parse");
        assert!(packets[0].pcm && packets[0].quiet);
        assert_eq!(&packets[0].data[..], &[0, 0, 0, 0x3F]);
    }

    #[test]
    fn audio_red_recovers_dropped_frames_in_chronological_order_and_handles_wrap() {
        let mut extractor = AudioRedExtractor::new();

        // First RED packet anchors on primary without replaying older redundancy.
        let pkt1 = encode_audio_red_frame(false, 1920, &[(960, b"old0")], b"p1")
            .expect("encode first RED");
        let out1 = extractor.extract(&pkt1).expect("parse first RED");
        assert_eq!(
            out1,
            vec![AudioPacket {
                quiet: false,
                timestamp: Some(1920),
                pcm: false,
                data: Bytes::from_static(b"p1"),
            }]
        );
        assert_eq!(extractor.last_timestamp(), Some(1920));

        // Suppose pts=2880 and pts=3840 were dropped; pts=4800 carries them as redundancy.
        let pkt2 = encode_audio_red_frame(
            true,
            4800,
            &[(2880, b"p1_dup"), (1920, b"p2_rec"), (960, b"p3_rec")],
            b"p4_pri",
        )
        .expect("encode second RED");
        let out2 = extractor.extract(&pkt2).expect("parse second RED");
        assert_eq!(
            out2,
            vec![
                AudioPacket {
                    quiet: false,
                    timestamp: Some(2880),
                    pcm: false,
                    data: Bytes::from_static(b"p2_rec"),
                },
                AudioPacket {
                    quiet: false,
                    timestamp: Some(3840),
                    pcm: false,
                    data: Bytes::from_static(b"p3_rec"),
                },
                AudioPacket {
                    quiet: true,
                    timestamp: Some(4800),
                    pcm: false,
                    data: Bytes::from_static(b"p4_pri"),
                },
            ]
        );
        assert_eq!(extractor.last_timestamp(), Some(4800));

        // Duplicate packet emits nothing.
        let dup = extractor.extract(&pkt2).expect("parse duplicate RED");
        assert!(dup.is_empty());

        // Verify 32-bit wrap-around timestamp ordering.
        assert!(audio_ts_newer(10, u32::MAX - 5));
        assert!(!audio_ts_newer(u32::MAX - 5, 10));
        assert!(!audio_ts_newer(42, 42));
    }

    #[test]
    fn mic_jpeg_video_webcam_padding_and_still_all_round_trip() {
        // 0x02 Mic Opus
        let mic_wire = encode_mic_opus_frame(b"opus-mic");
        assert_eq!(mic_wire[0], OPCODE_MIC);
        assert_eq!(
            parse_mic_opus_frame(&mic_wire).expect("parse mic"),
            Bytes::from_static(b"opus-mic")
        );

        // 0x03 JPEG stripe
        let jpeg_wire = encode_jpeg_stripe(0x1234, 240, 0x00, &[0xFF, 0xD8, 0xFF, 0xD9]);
        assert_eq!(jpeg_wire.len(), JPEG_HEADER_LEN + 4);
        let parsed_jpeg = parse_jpeg_stripe(&jpeg_wire).expect("parse jpeg");
        assert_eq!(parsed_jpeg.frame_id, 0x1234);
        assert_eq!(parsed_jpeg.stripe_y, 240);
        assert_eq!(&parsed_jpeg.payload[..], &[0xFF, 0xD8, 0xFF, 0xD9]);

        // 0x04 Video frame (all codecs, keyframe, delta, anchor)
        for (codec, is_keyframe, is_anchor) in [
            (VideoCodec::H264, true, false),
            (VideoCodec::Vp8, false, true),
            (VideoCodec::Vp9, true, false),
            (VideoCodec::Av1, false, false),
            (VideoCodec::H265, false, true),
        ] {
            let expected = EncodedVideoFrame {
                codec,
                is_keyframe,
                is_anchor,
                frame_id: 0xABCD,
                stripe_y: 0,
                width: 1920,
                height: 1080,
                reference_frame_id: 0xABCC,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65]),
                chop: None,
            };
            let wire = encode_video_frame(&expected).expect("encode video");
            assert_eq!(wire[0], OPCODE_VIDEO);
            assert_eq!(wire.len(), VIDEO_HEADER_LEN + 5);
            let parsed = parse_video_frame(&wire).expect("parse video");
            assert_eq!(parsed, expected);
        }

        // 0x04 Video frame with frame-attached Y-X banded chop mask
        let mask = Arc::new(ChopMask::from_rects(
            1920,
            1080,
            &[(100, 100, 600, 400), (500, 300, 400, 300)],
        ));
        let chopped = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 0x0042,
            stripe_y: 0,
            width: 1920,
            height: 1080,
            reference_frame_id: 0x0042,
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65]),
            chop: Some(Arc::clone(&mask)),
        };
        let chopped_wire = encode_video_frame(&chopped).expect("encode chopped video");
        assert_ne!(chopped_wire[1] & FRAME_CHOP, 0);
        let parsed_chopped = parse_video_frame(&chopped_wire).expect("parse chopped video");
        assert_eq!(parsed_chopped, chopped);

        // 0x06 Webcam uplink
        let webcam_wire = encode_webcam_frame(1, 0x03, b"h264-cam");
        assert_eq!(webcam_wire.len(), WEBCAM_HEADER_LEN + 8);
        let (codec_b, flags_b, cam_payload) =
            parse_webcam_frame(&webcam_wire).expect("parse webcam");
        assert_eq!((codec_b, flags_b), (1, 0x03));
        assert_eq!(&cam_payload[..], b"h264-cam");

        // 0x07 Path-probe padding
        let pad = encode_padding_frame(64);
        assert!(is_padding_frame(&pad));
        assert_eq!(pad.len(), 64);
        let mut red = AudioRedExtractor::new();
        assert_eq!(
            parse_binary_frame(pad, &mut red).expect("parse padding"),
            ParsedBinaryFrame::Padding(64)
        );

        // 0x08 Still updates: tile final, tile more, clear, reset
        let tile = StillTileUpdate::Tile {
            stamp: 0x0102_0304,
            frame_width: 1920,
            frame_height: 1080,
            rect: [16, 32, 64, 48],
            more: false,
            png: Bytes::from_static(&[0x89, b'P', b'N', b'G']),
        };
        let tile_wire = encode_still_update(&tile);
        assert_eq!(
            &tile_wire[..],
            &[
                8, 0, 1, 2, 3, 4, 7, 128, 4, 56, 0, 16, 0, 32, 0, 64, 0, 48, 0x89, b'P', b'N', b'G'
            ]
        );
        assert_eq!(parse_still_update(&tile_wire).expect("parse tile"), tile);

        let tile_more = StillTileUpdate::Tile {
            stamp: 7,
            frame_width: 1280,
            frame_height: 720,
            rect: [0, 0, 32, 32],
            more: true,
            png: Bytes::from_static(&[0x89]),
        };
        let tile_more_wire = encode_still_update(&tile_more);
        assert_eq!(tile_more_wire[1], STILL_KIND_TILE_MORE);
        assert_eq!(
            parse_still_update(&tile_more_wire).expect("parse tile more"),
            tile_more
        );

        let clear = StillTileUpdate::Clear {
            stamp: 9,
            frame_width: 2,
            frame_height: 3,
            rects: vec![[1, 2, 3, 4], [5, 6, 7, 8]],
        };
        let clear_wire = encode_still_update(&clear);
        assert_eq!(
            &clear_wire[..],
            &[
                8, 1, 0, 0, 0, 9, 0, 2, 0, 3, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0, 8
            ]
        );
        assert_eq!(parse_still_update(&clear_wire).expect("parse clear"), clear);

        let reset = StillTileUpdate::Reset {
            stamp: 11,
            frame_width: 0,
            frame_height: 0,
        };
        let reset_wire = encode_still_update(&reset);
        assert_eq!(&reset_wire[..], &[8, 2, 0, 0, 0, 11, 0, 0, 0, 0]);
        assert_eq!(parse_still_update(&reset_wire).expect("parse reset"), reset);
    }

    #[test]
    fn gzip_control_round_trip_threshold_and_inflation_ceiling() {
        assert!(!should_gzip_control(&"a".repeat(WS_GZIP_MIN_BYTES), true));
        assert!(should_gzip_control(
            &"a".repeat(WS_GZIP_MIN_BYTES + 1),
            true
        ));
        assert!(!should_gzip_control(
            &"a".repeat(WS_GZIP_MIN_BYTES + 100),
            false
        ));

        let payload = format!("SETTINGS,{}", "x".repeat(4096));
        let wire = encode_gzip_control_frame(&payload).expect("encode gzip");
        assert_eq!(wire[0], OPCODE_GZIP);
        assert_eq!(
            parse_gzip_control_frame(&wire).expect("inflate gzip"),
            payload
        );

        // Truncated gzip fails cleanly.
        assert!(parse_gzip_control_frame(&wire[..wire.len() - 4]).is_err());

        // Small custom ceiling enforces bounded inflation without panic or OOM.
        let over_limit = inflate_gzip_payload(&wire[1..], 128).expect_err("must reject oversize");
        assert!(over_limit.to_string().contains("128-byte ceiling"));

        // Verify the real 16 MiB ceiling rejects a 16 MiB + 1 byte gzip bomb.
        let bomb_text = "A".repeat(MAX_INFLATED_BYTES + 1);
        let bomb_wire = encode_gzip_control_frame(&bomb_text).expect("encode bomb");
        let bomb_err = parse_gzip_control_frame(&bomb_wire).expect_err("must reject 16 MiB+1 bomb");
        assert!(bomb_err.to_string().contains("ceiling"));
    }

    #[test]
    fn piece_reassembler_joins_fragments_tracks_pacing_and_enforces_bound() {
        let original = encode_video_frame(&EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 99,
            stripe_y: 0,
            width: 1280,
            height: 720,
            reference_frame_id: 99,
            payload: Bytes::from(vec![0xAB; 500]),
            chop: None,
        })
        .expect("encode video");

        let pieces = encode_pieces(&original, 120, PIECE_STARVES | PIECE_NARROWED)
            .expect("split into pieces");
        assert!(pieces.len() >= 5);

        let mut reassembler = PieceReassembler::new();
        let mut final_msg = None;
        for (idx, piece) in pieces.iter().enumerate() {
            let res = reassembler.push(piece).expect("push piece");
            assert_eq!(
                res.pacing,
                PathPacingHint {
                    audio_starves: true,
                    path_narrowed: true,
                }
            );
            if idx + 1 < pieces.len() {
                assert!(res.completed.is_none());
            } else {
                final_msg = res.completed;
            }
        }
        assert_eq!(final_msg, Some(original));
        assert_eq!(reassembler.buffered_len(), 0);

        // Orphan continuation piece without PIECE_FIRST fails cleanly.
        assert!(reassembler.push(&[OPCODE_PIECE, 0x00, 1, 2, 3]).is_err());

        // Enforce reassembly byte limit cleanly.
        let mut bounded = PieceReassembler::with_max_bytes(10);
        assert!(
            bounded
                .push(&[OPCODE_PIECE, PIECE_FIRST, 1, 2, 3, 4, 5, 6])
                .is_ok()
        );
        let err = bounded
            .push(&[OPCODE_PIECE, PIECE_LAST, 7, 8, 9, 10, 11])
            .expect_err("must reject oversize reassembly");
        assert!(err.to_string().contains("ceiling"));
        assert_eq!(bounded.buffered_len(), 0);
    }

    #[test]
    fn malformed_and_truncated_binary_frames_never_panic() {
        let mut red = AudioRedExtractor::new();
        let malformed_inputs: &[&[u8]] = &[
            &[],
            &[OPCODE_AUDIO],
            &[OPCODE_AUDIO, 0x01, 0, 0, 0, 1],
            &[
                OPCODE_AUDIO,
                0x02,
                0,
                0,
                0,
                1,
                0x80,
                0,
                0,
                50,
                0x80,
                0,
                0,
                50,
                111,
                1,
                2,
            ],
            &[OPCODE_MIC],
            &[OPCODE_JPEG],
            &[OPCODE_JPEG, 0, 0, 1, 0, 0],
            &[OPCODE_VIDEO],
            &[OPCODE_VIDEO, 0x11, 0, 1, 0, 0, 0, 10, 0, 10, 0, 1],
            &[OPCODE_VIDEO, 0xF1, 0, 1, 0, 0, 0, 10, 0, 10, 0, 1, 0xAA],
            &[OPCODE_GZIP],
            &[OPCODE_GZIP, 0xDE, 0xAD, 0xBE, 0xEF],
            &[OPCODE_WEBCAM, 1, 0],
            &[OPCODE_STILL, 0, 0, 0, 0, 1],
            &[
                OPCODE_STILL,
                0,
                0,
                0,
                0,
                1,
                0,
                10,
                0,
                10,
                0,
                0,
                0,
                0,
                0,
                4,
                0,
                4,
            ],
            &[OPCODE_STILL, 1, 0, 0, 0, 1, 0, 10, 0, 10, 0, 1, 0, 2],
            &[OPCODE_STILL, 99, 0, 0, 0, 1, 0, 10, 0, 10],
            &[0xFF, 1, 2, 3],
        ];
        for sample in malformed_inputs {
            let res = parse_binary_frame(Bytes::copy_from_slice(sample), &mut red);
            assert!(
                res.is_err(),
                "expected error for malformed sample {sample:?}"
            );
        }
    }

    #[test]
    fn parse_server_control_handles_all_verbs_and_json_messages() {
        assert_eq!(
            parse_server_control("_gz,1"),
            ServerControlAction::EnableGzipTx
        );
        assert_eq!(
            parse_server_control("_ping,42"),
            ServerControlAction::ReplyPong("_pong,42".to_owned())
        );
        assert_eq!(
            parse_server_control("ping"),
            ServerControlAction::ReplyPong("pong".to_owned())
        );
        assert_eq!(
            parse_server_control("ping,99"),
            ServerControlAction::ReplyPong("pong,99".to_owned())
        );
        assert_eq!(
            parse_server_control(r#"{"type":"ping","seq":7}"#),
            ServerControlAction::ReplyPong("pong,7".to_owned())
        );
        assert_eq!(
            parse_server_control("_sent,123"),
            ServerControlAction::SentEcho(123)
        );
        assert_eq!(
            parse_server_control("_pong,123"),
            ServerControlAction::PongReceived(Some(123))
        );

        // Server settings
        let settings = parse_server_control(
            r#"{"type":"server_settings","settings":{"encoder":{"value":"h264enc"}}}"#,
        );
        assert!(
            matches!(settings, ServerControlAction::ServerSettings(map) if map.contains_key("encoder"))
        );

        // Role messages
        assert_eq!(
            parse_server_control(r#"AUTH_SUCCESS,{"role":"viewer","slot":2}"#),
            ServerControlAction::RoleChanged {
                role: SessionRole::Viewer,
                pad_grant: Some(true),
                limited: false,
            }
        );
        assert_eq!(
            parse_server_control(r#"AUTH_SUCCESS,{"role":"viewer","slot":null,"limited":true}"#),
            ServerControlAction::RoleChanged {
                role: SessionRole::Viewer,
                pad_grant: Some(false),
                limited: true,
            }
        );
        assert_eq!(
            parse_server_control(r#"ROLE_UPDATE,{"role":"collaborator","slot":null}"#),
            ServerControlAction::RoleChanged {
                role: SessionRole::Collaborator,
                pad_grant: Some(false),
                limited: false,
            }
        );
        assert_eq!(
            parse_server_control(r#"{"type":"role","role":"controller"}"#),
            ServerControlAction::RoleChanged {
                role: SessionRole::Controller,
                pad_grant: None,
                limited: false,
            }
        );

        // Viewer grants
        assert_eq!(
            parse_server_control("MK_ACCESS,1"),
            ServerControlAction::ViewerGrantsChanged {
                input: Some(true),
                pad: None,
            }
        );
        assert_eq!(
            parse_server_control(r#"{"type":"viewer_grants","input":true,"pad":false}"#),
            ServerControlAction::ViewerGrantsChanged {
                input: Some(true),
                pad: Some(false),
            }
        );

        // Cursor
        assert_eq!(
            parse_server_control(r#"cursor,{"visible":true}"#),
            ServerControlAction::CursorUpdate(r#"{"visible":true}"#.to_owned())
        );

        // Clipboard, whose messages its receiver reads
        for message in ["clipboard,aGk=", "clipboard_secret", "clipboard_data,aGk="] {
            assert_eq!(
                parse_server_control(message),
                ServerControlAction::Clipboard
            );
        }

        // Rumble (Selkies system action, direct CSV, and JSON)
        assert_eq!(
            parse_server_control(r#"system,{"action":"rumble,1,0.75,0.25,250"}"#),
            ServerControlAction::GamepadRumble {
                slot: 1,
                strong: 0.75,
                weak: 0.25,
                duration_ms: 250,
            }
        );
        assert_eq!(
            parse_server_control("rumble,0,2.5,-1.0,100"),
            ServerControlAction::GamepadRumble {
                slot: 0,
                strong: 1.0,
                weak: 0.0,
                duration_ms: 100,
            }
        );
        assert_eq!(
            parse_server_control(
                r#"{"type":"rumble","slot":2,"strong":0.5,"weak":0.5,"duration_ms":300}"#
            ),
            ServerControlAction::GamepadRumble {
                slot: 2,
                strong: 0.5,
                weak: 0.5,
                duration_ms: 300,
            }
        );

        // Generic ControlText passthrough
        assert_eq!(
            parse_server_control("MODE websockets"),
            ServerControlAction::ControlText("MODE websockets".to_owned())
        );
    }
}
