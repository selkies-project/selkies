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
//! placeholder defaults when no external catalog file is configured. [`batch`], [`font`],
//! [`icons`], [`draw`], and [`ui_kit`] provide the six-kind 80-byte instanced GPU ABI, `swash`
//! TrueType typography engine with persistent `1024x1024` `Alpha8` glyph atlas, verified Phosphor
//! and PromptFont constants, dual GPU/CPU/Inspect canvas, and shared PS5 widget primitives.
//! [`inspect`] and [`agent`] provide deterministic headless layout/navigation verification and
//! NDJSON automation. [`i18n`], [`settings`], [`controls`], and [`state`] implement the 19-locale
//! translator, 5-tier setting precedence ladder, 94-control catalog, and unified session/hub state
//! store.

pub mod agent;
pub mod anim;
pub mod batch;
pub mod contract;
pub mod controls;
pub mod draw;
pub mod font;
pub mod hub;
pub mod i18n;
pub mod i18n_data;
pub mod icons;
pub mod input;
pub mod inspect;
pub mod presets;
pub mod runtime;
pub mod scroll;
pub mod settings;
pub mod shells;
pub mod state;
pub mod theme;
pub mod ui_kit;
pub mod widgets;
