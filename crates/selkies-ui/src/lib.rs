/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Selkies interface: one description of its panels, drawn in five looks, for the page in a
//! browser and for the native program alike.
//!
//! The host hands in what happened and what the session said, and gets back commands
//! ([`contract::UiCommand`]) and pictures; this crate has no windowing, graphics, or transport
//! dependency, and builds for WebAssembly.
//!
//! A frame goes through these, each knowing only the ones before it:
//!
//! - [`state`] and [`settings`] hold what is, and [`rules`] says what of it is offered now, with
//!   which values, and why not.
//! - [`panels`] describes the interface as a [`tree`] of named nodes, each with what it is and
//!   what using it does, once for every look.
//! - [`look`] is a look's colors, shapes, and faces, and [`arrange`] where on the screen it puts
//!   the panels; [`layout`] gives every node its place.
//! - [`paint`] draws the placed nodes on a [`draw::Canvas`], for a GPU, without one, or for
//!   [`inspect`], which only takes note of what is where.
//! - [`runtime`] resolves input against what is placed and hands it to [`act`], the one place
//!   where using something changes the state.
//!
//! [`i18n`] has every text in 19 languages, and [`agent`] and [`audit`] drive the interface
//! without a screen.

pub mod access;
pub mod act;
pub mod agent;
pub mod anim;
pub mod arrange;
pub mod audit;
pub mod batch;
#[cfg(not(target_family = "wasm"))]
pub mod bundled;
pub mod chord;
pub mod contract;
pub mod demo;
pub mod draw;
pub mod field;
pub mod font;
pub mod i18n;
pub mod icons;
pub mod input;
pub mod inspect;
pub mod layout;
pub mod look;
pub mod paint;
pub mod panels;
pub mod playable;
pub mod presets;
pub mod room;
pub mod rules;
pub mod runtime;
pub mod scroll;
pub mod settings;
pub mod state;
pub mod theme;
pub mod tree;
pub mod ui_kit;
