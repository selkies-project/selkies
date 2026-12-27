/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The compositor's keymap on Windows, where no compositor runs: the owner is never built, and the
//! keyboard goes through [`super::windows_link`].

use std::sync::Arc;

use super::seat::WaylandSeat;

/// Spare keycodes every client types a character on: F13 to F24, then the JIS IntlRo and
/// IntlYen keys. A Wayland client may read a key's code as the physical key it names before the
/// keysym the keymap gives, and Chromium drops a code naming no key it knows and runs its
/// browser, media, and launcher keys as commands, so a character on another spare reaches every
/// client but Chromium.
pub const TEXT_SPARES: [u32; 14] = [
    191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 97, 132,
];

/// The seat's keysym policy where no compositor runs: `new` reports that no keymap could be
/// compiled, so the ladder that reaches for an owner falls to the next rung, and no key is
/// ever pressed, released, typed, or carried by a rebuild.
pub struct WaylandKeymapOwner;

impl WaylandKeymapOwner {
    /// Never built.
    pub fn new(_seat: Arc<dyn WaylandSeat>, _base_keymap_text: &str) -> Result<Self, String> {
        Err("no compositor runs on Windows".to_string())
    }

    /// Never built.
    pub fn with_overlay(
        _seat: Arc<dyn WaylandSeat>,
        _base_keymap_text: &str,
        _carried: &[(u32, u32)],
    ) -> Result<Self, String> {
        Err("no compositor runs on Windows".to_string())
    }

    /// Never built.
    pub fn physical(self) -> Self {
        self
    }

    /// No keymap was built, so no overlay bind was ever made.
    pub fn overlay_binds(&self) -> Vec<(u32, u32)> {
        Vec::new()
    }

    /// No keymap was built, so no keysym resolves on the base layout; the caller types the
    /// character as text instead.
    pub fn resolves(&self, _keysym: u32) -> bool {
        false
    }

    /// No keymap was built, so no keysym has keys to press.
    pub fn presses(&self, _keysym: u32) -> bool {
        false
    }

    /// No keymap was built, so no chord has a key.
    pub fn resolves_chord(&self, _keysym: u32) -> bool {
        false
    }

    /// No keymap was built, so nothing is spelled with its keys.
    pub fn spells(&self, _text: &str) -> bool {
        false
    }

    /// No keymap was built, so no keys pass through one to a host.
    pub fn on_host(&self) -> bool {
        false
    }

    /// No keymap was built, so no keysym has a base keycode.
    pub fn base_keycode(&self, _keysym: u32) -> Option<u32> {
        None
    }

    /// No keymap was built.
    pub fn map_len(&self) -> usize {
        0
    }

    /// Nothing was pressed through an owner that never built.
    pub fn held_count(&self) -> usize {
        0
    }

    /// Nothing was pressed through an owner that never built.
    pub fn held_keycode(&self, _keysym: u32) -> Option<u32> {
        None
    }

    /// No keymap was built, so text is not typed here; the caller falls back per character.
    pub fn type_text(&mut self, _text: &str, _neutralize: bool) -> Result<bool, String> {
        Err("no compositor runs on Windows".to_string())
    }

    /// No keymap was built, so no key is pressed.
    pub fn press(&mut self, _keysym: u32, _neutralize: bool) -> Result<(), String> {
        Err("no compositor runs on Windows".to_string())
    }

    /// No keymap was built, so no level modifier was lifted.
    pub fn lift_level_mods(&mut self) -> Result<Vec<u32>, String> {
        Ok(Vec::new())
    }

    /// No keymap was built, so nothing is pressed again.
    pub fn restore_level_mods(&mut self, _lifted: &[u32]) -> Result<(), String> {
        Ok(())
    }

    /// No keymap was built, so no key is released.
    pub fn release(&mut self, _keysym: u32) -> Result<(), String> {
        Err("no compositor runs on Windows".to_string())
    }

    /// No keymap was built, so there is nothing held to reset.
    pub fn reset(&mut self) {}

    /// No keymap was built, so nothing is held to carry into a rebuild.
    pub fn adopt_held(&mut self, _previous: &WaylandKeymapOwner) {}
}
