/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `GET /api/wait`: answer when a screen settles or changes instead of making an agent sleep.
//!
//! The screen is sampled with the same screenshot path the other agent endpoints use, so the
//! wait needs no screenshot the caller has to fetch itself. Each sample is hashed over the
//! pixels (a region only when one is named), and a change advances a process-wide sequence the
//! caller can pass back as `since` to wait for whatever happened after its last action. A blinking
//! caret redraws about twice a second, so an idle wait shorter than that interval settles on a
//! screen that is otherwise still.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use super::FilesState;

/// The sequence of observed changes since this process started.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// The default idle period in milliseconds.
const DEFAULT_IDLE_MS: u64 = 300;
/// The default upper bound on a wait in milliseconds.
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// The longest wait accepted, so a request cannot pin a server task indefinitely.
const MAX_TIMEOUT_MS: u64 = 60_000;
/// The interval between samples.
const SAMPLE_MS: u64 = 20;

/// The query of a wait request.
#[derive(Debug, Deserialize)]
pub struct WaitParams {
    /// How long the screen must stay still before an idle wait answers.
    pub idle: Option<u64>,
    /// Answer on the first change instead of when the screen settles.
    pub change: Option<bool>,
    /// `x,y,w,h` of the rectangle to watch, in desktop pixels.
    pub region: Option<String>,
    /// The upper bound on this wait in milliseconds.
    pub timeout: Option<u64>,
    /// A sequence from an earlier answer; a later change answers at once.
    pub since: Option<u64>,
}

/// Parse a `x,y,w,h` rectangle, refusing zero-sized or unparseable regions.
fn region_rect(text: &str) -> Option<(u32, u32, u32, u32)> {
    let parts: Vec<u32> = text
        .split(',')
        .map(str::trim)
        .filter_map(|p| p.parse().ok())
        .collect();
    match parts.as_slice() {
        [x, y, w, h] if *w > 0 && *h > 0 => Some((*x, *y, *w, *h)),
        _ => None,
    }
}

/// The hash of the pixels a wait watches, over the whole screen or just its region.
fn sample_hash(png: &[u8], region: Option<(u32, u32, u32, u32)>) -> Option<u64> {
    let image = image::load_from_memory(png).ok()?.to_rgba8();
    let pixels = match region {
        Some((x, y, w, h)) => {
            let x = x.min(image.width().saturating_sub(1));
            let y = y.min(image.height().saturating_sub(1));
            let w = w.min(image.width() - x);
            let h = h.min(image.height() - y);
            image::imageops::crop_imm(&image, x, y, w, h)
                .to_image()
                .into_raw()
        }
        None => image.into_raw(),
    };
    let mut hasher = DefaultHasher::new();
    pixels.hash(&mut hasher);
    Some(hasher.finish())
}

/// `GET /api/wait` (module docs).
pub async fn handle_wait(
    State(_state): State<Arc<FilesState>>,
    Query(params): Query<WaitParams>,
) -> Response {
    let region = if let Some(text) = params.region.as_deref() {
        match region_rect(text) {
            Some(rect) => Some(rect),
            None => {
                return super::json_error(
                    StatusCode::BAD_REQUEST,
                    "region must be x,y,w,h with a positive size",
                );
            }
        }
    } else {
        None
    };
    let idle = Duration::from_millis(params.idle.unwrap_or(DEFAULT_IDLE_MS).min(MAX_TIMEOUT_MS));
    let timeout = Duration::from_millis(
        params
            .timeout
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(SAMPLE_MS, MAX_TIMEOUT_MS),
    );
    let change = params.change.unwrap_or(false);
    let since = params.since.unwrap_or(0);
    let start = Instant::now();
    if seq() > since {
        return Json(json!({"changed": true, "timed_out": false, "seq": seq(), "waited_ms": 0u64}))
            .into_response();
    }

    let mut last: Option<u64> = None;
    let mut still_since = Instant::now();
    loop {
        if start.elapsed() >= timeout {
            return Json(json!({
                "changed": false, "timed_out": true, "seq": seq(),
                "waited_ms": start.elapsed().as_millis() as u64,
            }))
            .into_response();
        }
        let shot = tokio::task::spawn_blocking(|| pixelflux::screenshot_png(0)).await;
        let hash = match shot {
            Ok(Ok(png)) => sample_hash(&png, region),
            _ => None,
        };
        if let Some(hash) = hash {
            if last.is_some_and(|prev| prev != hash) {
                SEQ.fetch_add(1, Ordering::Relaxed);
                return Json(json!({
                    "changed": true, "timed_out": false, "seq": seq(),
                    "waited_ms": start.elapsed().as_millis() as u64,
                }))
                .into_response();
            }
            if last.is_none() || hash != last.unwrap() {
                still_since = Instant::now();
            }
            last = Some(hash);
        }
        if !change && last.is_some() && still_since.elapsed() >= idle {
            return Json(json!({
                "changed": false, "timed_out": false, "seq": seq(),
                "waited_ms": start.elapsed().as_millis() as u64,
            }))
            .into_response();
        }
        tokio::time::sleep(Duration::from_millis(SAMPLE_MS)).await;
    }
}

fn seq() -> u64 {
    SEQ.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_is_parsed_only_when_it_names_pixels() {
        assert_eq!(region_rect("0,0,800,600"), Some((0, 0, 800, 600)));
        assert_eq!(region_rect(" 4 , 5 , 10 , 20 "), Some((4, 5, 10, 20)));
        assert_eq!(region_rect("0,0,0,600"), None);
        assert_eq!(region_rect("a,b,c,d"), None);
        assert_eq!(region_rect("1,2,3"), None);
    }
}
