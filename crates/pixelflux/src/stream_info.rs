/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a consumer reads of a running capture, on every platform: the description and the
//! counters `report` keeps.

use crate::report;

/// What a capture streams and how it got there (`ScreenCapture::stream_info`): the report
/// with the encoder's GPU named, and the compositor's renderer where the capture runs on
/// Wayland.
#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub info: report::StreamInfo,
    pub renderer: Option<report::Renderer>,
}

/// A capture's counters (`ScreenCapture::stream_stats`): the totals since it started and the
/// extremes since the previous read.
#[derive(Clone, Copy, Debug)]
pub struct StreamStats {
    pub totals: report::StreamTotals,
    pub peaks: report::StreamPeaks,
}
