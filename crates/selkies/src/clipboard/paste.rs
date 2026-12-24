/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Clipboard-paste text injection: the typing route for Wayland compositors with no
//! `zwp_virtual_keyboard` (KWin).
//!
//! The text replaces the clipboard, Shift+Insert pastes it, and what was copied before is
//! restored. The chord's two keysyms exist in every base layout, so this needs nothing beyond
//! the clipboard and ordinary key events. Held modifiers are lifted around the chord so they
//! cannot corrupt the paste, the write's baseline keeps the monitor from echoing the injected
//! text back to the clients, and the text is offered as a secret so a clipboard history
//! (Klipper) neither records nor re-offers each typed character. The restore waits for the
//! paste's fetch, and the app's read of it, where the app compositor's selection reports its
//! sends, else a fixed margin.
//!
//! A VTE terminal pastes PRIMARY on Shift+Insert, so the route declines where the clipboard it
//! writes cannot hold PRIMARY: the CLIPBOARD selection alone that Mutter's remote-desktop session
//! sets, which the route asks for as it types ([`CompositorClipboard::clipboard_session_app`]).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use log::{debug, error};

use super::{Clipboard, CompositorClipboard, Payload, SECRET_HINTS};

/// How long the focused app has to fetch a pasted text before the clipboard is restored where
/// nothing reports the fetch: Konsole under KWin took 50-80 ms for a session's first paste,
/// and a selection dropped before the fetch pastes nothing.
pub const PASTE_FETCH: Duration = Duration::from_millis(150);
/// Where pixelflux's data-control source reports its sends, the restore follows the fetch
/// itself, waiting this long at most for an app that never pastes.
pub const PASTE_FETCH_MAX: Duration = Duration::from_millis(500);
/// How long an app sent a text keeps the selection it is reading: the send ends as the text is
/// in the pipe, and GTK drops a read still running when the selection changes.
pub const PASTE_READ: Duration = Duration::from_millis(100);
/// The focused app's margin to receive the new offer before the chord.
const OFFER_SETTLE: Duration = Duration::from_millis(20);
const SHIFT_L: u32 = 0xFFE1;
const INSERT: u32 = 0xFF63;

/// What became of a text typed by pasting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pasted {
    /// Nothing was pasted: an injection was running, the clipboard cannot hold PRIMARY, the
    /// write failed, or a step raised.
    Failed,
    /// The chord was sent, and the selection, whose sends are reported, was read by no app.
    Ignored,
    /// The chord was sent, and the text fetched, or nothing reports whether it was.
    Sent,
}

/// The key injection the paste chord rides on; the input module implements it over its
/// keyboard ladder.
#[async_trait]
pub trait PasteKeys: Send + Sync {
    /// Press or release `keysym`; `neutralize` false keeps held modifiers as they are.
    async fn key(&self, keysym: u32, down: bool, neutralize: bool);

    /// The modifier keysyms the client currently holds.
    fn held_modifiers(&self) -> Vec<u32>;

    /// Whether the client still holds `keysym`.
    fn modifier_held(&self, keysym: u32) -> bool;
}

impl Clipboard {
    /// Whether the app compositor's clipboard calls go to the host's Mutter session now, which
    /// holds the CLIPBOARD selection alone. Asked as the route types rather than read from the
    /// probe [`Self::host_xwayland_bridge`] holds for its cooldown: that probe may have run before
    /// the host connected, while the calls go to the session as soon as it carries them.
    async fn app_clipboard_is_a_session(&self) -> bool {
        let Some(comp) = self.compositor.clone() else {
            return false;
        };
        let display = self.session.app_display();
        tokio::task::spawn_blocking(move || comp.clipboard_session_app(&display))
            .await
            .is_ok_and(|carried| carried.unwrap_or(false))
    }

    /// Type `text` by replacing the clipboard with it, pasting via Shift+Insert, and
    /// restoring what was copied before.
    pub async fn inject_text_via_clipboard(
        self: &Arc<Self>,
        text: &str,
        keys: &dyn PasteKeys,
    ) -> Pasted {
        if self.inject_active.load(Ordering::Relaxed) {
            return Pasted::Failed;
        }
        let _serial = self.inject_lock.lock().await;
        self.inject_active.store(true, Ordering::Relaxed);
        let held = keys.held_modifiers();
        for modifier in &held {
            keys.key(*modifier, false, true).await;
        }
        let outcome = self.paste_cycle(text, keys).await;
        for modifier in &held {
            if keys.modifier_held(*modifier) {
                keys.key(*modifier, true, true).await;
            }
        }
        self.inject_active.store(false, Ordering::Relaxed);
        match outcome {
            Ok(pasted) => pasted,
            Err(e) => {
                error!(target: "input", "Clipboard text injection failed: {e}");
                Pasted::Failed
            }
        }
    }

    /// Save, write, paste, restore; nothing where the clipboard cannot hold PRIMARY.
    async fn paste_cycle(
        self: &Arc<Self>,
        text: &str,
        keys: &dyn PasteKeys,
    ) -> Result<Pasted, String> {
        if self.host_xwayland_bridge().await.is_none() && self.app_clipboard_is_a_session().await {
            return Ok(Pasted::Failed);
        }
        let previous = self.read(true).await;
        if !self.write(Payload::concealed(text), None).await {
            return Ok(Pasted::Failed);
        }
        tokio::time::sleep(OFFER_SETTLE).await;
        let sends = self.paste_sends();
        // Reads before the chord (a clipboard history's) are no paste.
        let seen = match &sends {
            Some(comp) => {
                let comp = comp.clone();
                tokio::task::spawn_blocking(move || {
                    comp.clipboard_served_app(0, Duration::ZERO).len()
                })
                .await
                .map_err(|e| e.to_string())?
            }
            None => 0,
        };
        keys.key(SHIFT_L, true, true).await;
        keys.key(INSERT, true, false).await;
        keys.key(INSERT, false, true).await;
        keys.key(SHIFT_L, false, true).await;
        let pasted = match sends {
            None => {
                tokio::time::sleep(PASTE_FETCH).await;
                Pasted::Sent
            }
            Some(comp) => {
                if self.paste_fetched(comp, seen).await? {
                    tokio::time::sleep(PASTE_READ).await;
                    Pasted::Sent
                } else {
                    Pasted::Ignored
                }
            }
        };
        match previous {
            Some(old) => {
                self.write(old, None).await;
            }
            None if self.is_wayland() => self.clear_selection().await,
            None => {}
        }
        Ok(pasted)
    }

    /// pixelflux's report of the mimes the app compositor's selection served, where a paste is
    /// served by it: on Wayland under a separate app compositor.
    fn paste_sends(&self) -> Option<Arc<dyn CompositorClipboard>> {
        if !self.is_wayland()
            || !self.has_separate_app_compositor()
            || self.host_bridge_display().is_some()
        {
            return None;
        }
        self.compositor.clone()
    }

    /// Wait until the selection has served text beyond the `seen` sends, at most
    /// `PASTE_FETCH_MAX`; a read of the secret hint alone is a clipboard history's, not the
    /// paste. True once the text was fetched.
    async fn paste_fetched(
        &self,
        comp: Arc<dyn CompositorClipboard>,
        mut seen: usize,
    ) -> Result<bool, String> {
        let deadline = Instant::now() + PASTE_FETCH_MAX;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let c = comp.clone();
            let served = tokio::task::spawn_blocking(move || c.clipboard_served_app(seen, left))
                .await
                .map_err(|e| e.to_string())?;
            if served[seen.min(served.len())..]
                .iter()
                .any(|m| !SECRET_HINTS.contains(&m.as_str()))
            {
                return Ok(true);
            }
            if served.len() <= seen {
                return Ok(false);
            }
            seen = served.len();
        }
    }

    /// Drop the session's selection: what an injection leaves behind when there was nothing to
    /// restore, since an empty clipboard stays empty for the user. The capture compositor does
    /// not echo its own selection back, so its cached copy goes too, or a later fetch would
    /// read the typed text. On the host's Xwayland bridge the X11 ownership goes.
    pub async fn clear_selection(&self) {
        if self.host_xwayland_bridge().await.is_some() {
            let outcome = match self.ensure_x11_monitor().await {
                Some(monitor) => match self.clear_x11_monitor(monitor).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err("the X11 clipboard clear timed out".to_string()),
                    Err(e) => Err(e),
                },
                None => Err("no X11 clipboard monitor".to_string()),
            };
            if let Err(e) = outcome {
                debug!(target: "input", "post-injection clipboard clear failed: {e}");
            }
            return;
        }
        let Some(comp) = self.compositor.clone() else {
            return;
        };
        let outcome = if self.has_separate_app_compositor() {
            let display = self.session.app_display();
            tokio::task::spawn_blocking(move || comp.clipboard_clear_app(&display))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        } else {
            self.state.lock().wl_native_last = None;
            comp.set_clipboard(vec![("text/plain".to_string(), Vec::new())])
        };
        if let Err(e) = outcome {
            debug!(target: "input", "post-injection clipboard clear failed: {e}");
        }
    }
}
