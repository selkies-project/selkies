/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Platform-agnostic pure-Rust UI engine, display-list renderer, state model, 19-locale
//! localization, headless inspector, and shell contracts shared by both WebAssembly and native
//! Selkies clients.
//!
//! This crate has no windowing, graphics, or transport runtime dependencies. [`contract`] freezes
//! the snapshot, command, capability, shell-policy, and Seamless window-carving types exchanged
//! between a UI shell and its host (`selkies-web-core` in a browser or `selkies-client-core` in a
//! native binary). [`presets`] parses bounded, file-driven quality preset catalogs and exposes
//! placeholder defaults when no external catalog file is configured. [`batch`] and [`draw`]
//! provide the dual GPU/CPU display-list canvas and 80-byte instanced GPU vertex record shared by
//! WebGL 2, OpenGL, and Metal renderers. [`inspect`] and [`agent`] provide deterministic headless
//! layout/navigation verification and NDJSON automation. [`i18n`], [`settings`], [`controls`], and
//! [`state`] implement the 19-locale translator, 5-tier setting precedence ladder, 94-control
//! catalog, and unified session/hub state store.

pub mod agent;
pub mod anim;
pub mod batch;
pub mod contract;
pub mod controls;
pub mod draw;
pub mod hub;
pub mod i18n;
pub mod i18n_data;
pub mod input;
pub mod inspect;
pub mod presets;
pub mod runtime;
pub mod settings;
pub mod shells;
pub mod state;
pub mod theme;
pub mod widgets;
