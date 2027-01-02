/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Selkies WebSockets client transport implementing [`crate::transport::NativeTransport`].
//!
//! Splits the transport into three focused modules:
//! - [`protocol`]: byte-accurate binary parsers and encoders for all 9 Selkies WS opcodes
//!   (`0x01` through `0x09`), bounded gzip control inflation/compression, `0x09` piece
//!   reassembly, RFC-2198-style RED audio extraction, and pure control-text parsing.
//! - [`telemetry`]: sliding-window FPS, video/audio kbps, RTT, jitter, decode latency EMA, and
//!   resolution tracking into [`selkies_ui::contract::TelemetrySnapshot`].
//! - [`session`]: [`WsTransport`] managing URL normalization, Basic/Token authentication,
//!   `rustls` TOFU/pinned TLS handshakes, capability negotiation, initial `SETTINGS`, and
//!   bounded background reader/writer tasks.

pub mod protocol;
pub mod session;
pub mod telemetry;

mod unread;

pub use protocol::{
    AUDIO_QUIET, AudioRedExtractor, FRAME_ANCHOR, FRAME_DELTA, FRAME_INTRA, FRAME_KEY,
    JPEG_HEADER_LEN, MAX_INFLATED_BYTES, MAX_REASSEMBLED_BYTES, OPCODE_AUDIO, OPCODE_GZIP,
    OPCODE_JPEG, OPCODE_MIC, OPCODE_PADDING, OPCODE_PIECE, OPCODE_STILL, OPCODE_VIDEO,
    OPCODE_WEBCAM, PIECE_FIRST, PIECE_HEADER_LEN, PIECE_LAST, PIECE_NARROWED, PIECE_STARVES,
    ParsedBinaryFrame, PieceReassembler, PieceResult, STILL_HEADER_LEN, STILL_KIND_CLEAR,
    STILL_KIND_RESET, STILL_KIND_TILE_FINAL, STILL_KIND_TILE_MORE, ServerControlAction,
    VIDEO_HEADER_LEN, WEBCAM_HEADER_LEN, WS_GZIP_MIN_BYTES, audio_ts_newer, codec_from_wire_nibble,
    codec_to_wire_nibble, encode_audio_frame, encode_audio_red_frame, encode_gzip_control_frame,
    encode_jpeg_stripe, encode_mic_opus_frame, encode_padding_frame, encode_pieces,
    encode_still_update, encode_video_frame, encode_webcam_frame, inflate_gzip_payload,
    is_padding_frame, parse_binary_frame, parse_gzip_control_frame, parse_jpeg_stripe,
    parse_mic_opus_frame, parse_server_control, parse_still_update, parse_video_frame,
    parse_webcam_frame, should_gzip_control,
};
pub use session::{
    NormalizedWsEndpoint, WsTransport, build_initial_settings, normalize_ws_endpoint, open_beside,
};
pub use telemetry::{DEFAULT_TELEMETRY_WINDOW, TelemetryTracker};
