/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Platform-agnostic user interface contracts, preset catalog parsing, and GPU display-list
//! primitives shared by every Selkies Rust UI shell on both native clients and WebAssembly.
//!
//! This crate has no windowing, graphics, or transport runtime dependencies. [`contract`] freezes
//! the snapshot, command, capability, shell-policy, and Seamless window-carving types exchanged
//! between a UI shell and its host (`selkies-web-core` in a browser or `selkies-client-core` in a
//! native binary). [`presets`] parses bounded, file-driven quality preset catalogs and exposes
//! placeholder defaults when no external catalog file is configured. [`batch`] defines the
//! pure-Rust display list and 80-byte instanced GPU vertex record shared by WebGL 2, OpenGL, and
//! Metal renderers.

pub mod batch;
pub mod contract;
pub mod presets;
