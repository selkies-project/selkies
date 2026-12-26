/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The screen of another machine behind the display server's interface: one display, whose size is
//! the machine's to say. It is asked for the size a page wants and may refuse or take another, and
//! the capture follows it as it runs, so the size a page is told is read back from the capture
//! once it streams (`CaptureHandle::realized_geometry`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::{Machine, ONE_DISPLAY};
use crate::core::PRIMARY_DISPLAY;
use crate::display::Layouts;
use crate::ws::host::{Display, LayoutOutcome};

/// How long the machine has to take a size it is asked for.
const RESIZE_WAIT: Duration = Duration::from_millis(500);
/// How often its size is read meanwhile.
const RESIZE_POLL: Duration = Duration::from_millis(10);

/// The display plumbing of a session that shows another machine.
pub struct RemoteDisplay {
    machine: Arc<Machine>,
    /// The machine kept its size when last asked for another, so it is not waited for again.
    refuses: AtomicBool,
}

impl RemoteDisplay {
    pub fn new(machine: Arc<Machine>) -> Self {
        Self {
            machine,
            refuses: AtomicBool::new(false),
        }
    }

    /// Ask the machine for a screen of this size; the size it has then, or `None` while nothing
    /// shows it, when it is asked once it does.
    async fn resize(&self, size: (i32, i32)) -> Option<(i32, i32)> {
        let Some(before) = self.machine.size() else {
            self.machine.resize(size.0, size.1);
            return None;
        };
        if before == size || !self.machine.resize(size.0, size.1) {
            return Some(before);
        }
        let waits = if self.refuses.load(Ordering::Relaxed) {
            1
        } else {
            RESIZE_WAIT.as_millis() / RESIZE_POLL.as_millis()
        };
        for _ in 0..waits {
            tokio::time::sleep(RESIZE_POLL).await;
            if self.machine.size() != Some(before) {
                break;
            }
        }
        let now = self.machine.size();
        self.refuses.store(now == Some(before), Ordering::Relaxed);
        now
    }
}

#[async_trait]
impl Display for RemoteDisplay {
    fn remote(&self) -> bool {
        true
    }

    fn machine_trouble(&self) -> Option<&'static str> {
        self.machine.trouble().map(super::word)
    }

    fn connect_again(&self) {
        self.machine.connect_again();
    }

    async fn ensure_window_manager(&self, _display_count: usize) {}

    async fn retire_displays(&self) {}

    async fn current_root_size(&self) -> Option<(i32, i32)> {
        self.machine.size()
    }

    async fn grow_framebuffer(&self, _w: i32, _h: i32) -> bool {
        true
    }

    async fn resize_display(&self, res: &str, _fps: f64) -> Option<(i32, i32)> {
        let (width, height) = res.split_once('x')?;
        let size = (width.trim().parse().ok()?, height.trim().parse().ok()?);
        Some(self.resize(size).await.unwrap_or(size))
    }

    async fn apply_extended_layout(
        &self,
        layouts: &mut Layouts,
        _w: i32,
        _h: i32,
        _fps: f64,
    ) -> bool {
        let Some(size) = layouts.get(PRIMARY_DISPLAY).map(|l| (l.w, l.h)) else {
            return true;
        };
        // While nothing shows the machine, it is asked once it is there.
        self.resize(size).await.is_none_or(|has| has == size)
    }

    async fn read_realized_root(&self, fallback: (i32, i32)) -> (i32, i32) {
        fallback
    }

    async fn refresh_output_mode(&self, _fps: f64) {}

    /// The machine's density is its own, and nothing here says what it is: the page's sizes the
    /// pointer alone.
    async fn set_dpi(&self, _dpi: i32) -> bool {
        false
    }

    async fn set_cursor_size(&self, _size: i32) -> bool {
        false
    }

    fn applied_dpi(&self) -> Option<i32> {
        None
    }

    async fn wayland_layout_before_start(
        &self,
        _layouts: &mut Layouts,
        _keep: &HashSet<String>,
        _primary_scale: f64,
    ) -> LayoutOutcome {
        LayoutOutcome::default()
    }

    async fn wayland_layout_after_primary(
        &self,
        _layouts: &mut Layouts,
        _dpis: &HashMap<String, String>,
    ) -> LayoutOutcome {
        LayoutOutcome::default()
    }

    async fn wayland_size_screen(&self, _w: i32, _h: i32, _scale: f64, _grow_only: bool) {}

    async fn wayland_scale_screen(&self, _scale: f64) {}

    async fn wayland_destroy_output(&self, _display_id: &str) {}

    async fn retire_session_screens(&self, _secondaries: &[String]) {}

    async fn wayland_set_cursor_size(&self, _size: i32) -> bool {
        true
    }

    async fn realize_wayland_dpi(
        &self,
        _dpi: &str,
        _display_id: &str,
        _size: Option<(i32, i32)>,
    ) -> f64 {
        1.0
    }

    fn session_screen_capability(&self) -> (bool, String) {
        (false, ONE_DISPLAY.into())
    }

    async fn probe_session_screen_capability(&self) -> (bool, String) {
        self.session_screen_capability()
    }

    fn schedule_session_screen_layout(&self, _layouts: &Layouts) {}
}
