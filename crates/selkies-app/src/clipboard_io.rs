/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform OS clipboard bridge with echo-loop suppression.
//!
//! Desktop targets (Linux, Windows, macOS) wrap `arboard::Clipboard` and synchronize UTF-8 text
//! with Selkies' [`ClipboardEncoder`] and [`ClipboardReceiver`]. Whenever remote clipboard text is
//! written into the local OS clipboard, [`ClipboardBridge`] records its fingerprint so polling the
//! local clipboard on the next tick does not bounce the identical text back to the server.
//! Mobile and WebAssembly targets compile cleanly to a safe no-op OS stub while keeping the
//! encoder/receiver protocol helpers active.

use selkies_client_core::input::{ClipboardEncoder, ClipboardPayload, ClipboardReceiver};

#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
use arboard::Clipboard;

/// The text on the clipboard of the system, for a paste into the client's own fields. A phone's
/// is out of reach yet.
#[must_use]
pub fn read_text_once() -> Option<String> {
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    {
        Clipboard::new().ok()?.get_text().ok()
    }
    #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
    {
        None
    }
}

/// Puts `text` on the clipboard of the system, or says why it is not there.
pub fn write_text_once(text: String) -> Result<(), String> {
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    {
        Clipboard::new()
            .and_then(|mut held| held.set_text(text))
            .map_err(|err| err.to_string())
    }
    #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
    {
        drop(text);
        Err("the clipboard of a phone is out of reach yet".to_owned())
    }
}

/// Bidirectional OS clipboard bridge with echo-loop suppression.
pub struct ClipboardBridge {
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    os_clipboard: Option<Clipboard>,
    encoder: ClipboardEncoder,
    receiver: ClipboardReceiver,
    enabled: bool,
    /// Last clipboard text written from the remote server or sent to the remote server.
    last_synced_text: Option<String>,
    /// Most recent redacted secret received from the server (only copied to OS on explicit click).
    last_secret_text: Option<String>,
}

impl std::fmt::Debug for ClipboardBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardBridge")
            .field("enabled", &self.enabled)
            .field("has_os_clipboard", &self.has_os_clipboard())
            .field("has_secret", &self.last_secret_text.is_some())
            .finish()
    }
}

impl Default for ClipboardBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBridge {
    /// Creates a new [`ClipboardBridge`], degrading gracefully to a headless no-op if the OS
    /// clipboard backend is unavailable (for example in CI or sandboxed sessions).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
        let os_clipboard = match Clipboard::new() {
            Ok(cb) => Some(cb),
            Err(err) => {
                log::debug!(
                    target: "clipboard",
                    "OS clipboard unavailable (running headless): {err}"
                );
                None
            }
        };

        Self {
            #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
            os_clipboard,
            encoder: ClipboardEncoder::default(),
            receiver: ClipboardReceiver::default(),
            enabled: true,
            last_synced_text: None,
            last_secret_text: None,
        }
    }

    /// Creates a [`ClipboardBridge`] without touching the real OS clipboard, intended for
    /// deterministic unit tests.
    #[must_use]
    pub fn new_headless() -> Self {
        Self {
            #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
            os_clipboard: None,
            encoder: ClipboardEncoder::default(),
            receiver: ClipboardReceiver::default(),
            enabled: true,
            last_synced_text: None,
            last_secret_text: None,
        }
    }

    /// Returns `true` when an OS desktop clipboard backend is active.
    #[must_use]
    pub const fn has_os_clipboard(&self) -> bool {
        #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
        {
            self.os_clipboard.is_some()
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
        {
            false
        }
    }

    /// Enables or disables automatic OS clipboard synchronization.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Returns whether automatic OS clipboard synchronization is currently enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Applies an inbound remote clipboard text update, updating the echo guard and writing
    /// non-secret text to the OS clipboard when enabled.
    pub fn on_remote_text(&mut self, text: &str, secret: bool) {
        if secret {
            self.last_secret_text = Some(text.to_owned());
            return;
        }
        self.last_secret_text = None;
        self.last_synced_text = Some(text.to_owned());
        if self.enabled {
            self.write_os_text(text);
        }
    }

    /// Feeds a raw server clipboard control verb into the internal [`ClipboardReceiver`] and
    /// applies any completed UTF-8 text payload.
    pub fn feed_server_verb(&mut self, verb: &str) -> Option<ClipboardPayload> {
        let payload = self.receiver.feed_verb(verb).ok()??;
        if let Some(text) = payload.as_text() {
            self.on_remote_text(text, payload.secret);
        }
        Some(payload)
    }

    /// Polls the OS clipboard for locally copied text and returns Selkies `cw`/`cws`/`cwd`/`cwe`
    /// wire verbs when the text changed relative to the last synced value.
    pub fn poll_local_changes(&mut self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        let Some(text) = self.read_os_text() else {
            return Vec::new();
        };
        self.encode_if_changed(&text)
    }

    /// Encodes `text` into Selkies clipboard verbs only when it differs from the echo-guard value.
    pub fn encode_if_changed(&mut self, text: &str) -> Vec<String> {
        if text.is_empty() || self.last_synced_text.as_deref() == Some(text) {
            return Vec::new();
        }
        self.last_synced_text = Some(text.to_owned());
        self.encoder.encode_text(text).unwrap_or_default()
    }

    /// Explicitly encodes UI-supplied clipboard text into Selkies wire verbs and updates the echo
    /// guard.
    pub fn encode_explicit_text(&mut self, text: &str) -> Vec<String> {
        self.last_synced_text = Some(text.to_owned());
        self.encoder.encode_text(text).unwrap_or_default()
    }

    /// Copies the last received secret clipboard value (if any) into the local OS clipboard on
    /// explicit user action. Returns `true` when a secret was present and written.
    pub fn copy_secret_to_local(&mut self) -> bool {
        let Some(secret) = self.last_secret_text.clone() else {
            return false;
        };
        self.last_synced_text = Some(secret.clone());
        self.write_os_text(&secret)
    }

    fn read_os_text(&mut self) -> Option<String> {
        #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
        {
            self.os_clipboard.as_mut()?.get_text().ok()
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
        {
            None
        }
    }

    fn write_os_text(&mut self, text: &str) -> bool {
        #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
        {
            let Some(cb) = self.os_clipboard.as_mut() else {
                return false;
            };
            cb.set_text(text.to_owned()).is_ok()
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
        {
            let _ = text;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_bridge_suppresses_echo_loops_and_isolates_secrets() {
        let mut bridge = ClipboardBridge::new_headless();

        // Remote text sets the echo guard so re-polling the same text produces zero verbs.
        bridge.on_remote_text("from-remote", false);
        assert!(bridge.encode_if_changed("from-remote").is_empty());

        // New local text encodes into a Selkies `cw,` verb and updates the echo guard.
        let verbs = bridge.encode_if_changed("from-local");
        assert_eq!(verbs.len(), 1);
        assert!(verbs[0].starts_with("cw,"));
        assert!(bridge.encode_if_changed("from-local").is_empty());

        // Secret remote clipboard text does not overwrite last_synced_text until explicit copy.
        bridge.on_remote_text("hunter2", true);
        assert!(bridge.encode_if_changed("from-local").is_empty());
        assert_eq!(bridge.last_secret_text.as_deref(), Some("hunter2"));
    }
}
