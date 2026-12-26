/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Wayland layout passes over both compositors, in the one order they allow.
//!
//! The capture compositor refuses a placement that overlaps a live output, and the primary's
//! screen takes a new size only once its capture has restarted, so a layout removes, shrinks, and
//! moves before it grows. A secondary whose rectangle shrinks at its origin (a page whose density
//! changed, a smaller browser window) leaves the primary's new offset inside its old rectangle, so
//! it gives that room up before the primary moves, and the capture start that follows grows it
//! into the room the move left. A screen that moves keeps its windows and its capture: each goes
//! once nothing stands where it is to be ([`move_outputs`]), and one that waits for the room a
//! shrinking primary leaves goes after the primary's capture took its size. Only one still in the
//! way then is destroyed and recreated. The session
//! compositor keeps one screen per laid-out display: the ones whose displays left are retired
//! with their capture outputs, and each new display's is grown right before the output that adopts
//! its host window, then given the display's own DPI, what the session leaves being that output's
//! capture scale. A recreated output takes back the window it lost, since parked windows carry the
//! output they came from, and each fresh screen is grown right before its own output, so the
//! newest-parked fallback claims the window just added, never a waiting leftover.
//!
//! Both transports apply a whole layout in two halves, [`before_primary`] and [`after_primary`]:
//! WebSockets around the primary's capture start, WebRTC ahead of the secondaries' pipelines.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use log::{error, info};

use super::SessionScreens;
use crate::core::PRIMARY_DISPLAY;
use crate::display::wayland::Outputs;
use crate::display::{
    Layout, Layouts, WAYLAND_SCREEN_OUTPUT_ID, WaylandOutputs, wayland_output_id,
};
use crate::ws::host::{DroppedDisplay, LayoutOutcome};

/// What a display whose screen is refused is told.
const SCREEN_REFUSED: &str = "The session compositor cannot add a screen for this display.";
/// What a display whose output is refused is told.
const OUTPUT_REFUSED: &str = "The compositor cannot create an output for this display.";

/// The scale a DPI asks of a capture output where no session takes it.
fn dpi_scale(dpi: &str) -> f64 {
    dpi.trim().parse::<f64>().map_or(1.0, |dpi| dpi / 96.0)
}

/// Move the outputs of `targets` that stand elsewhere, each once no other stands where it is to
/// be, so that a row of displays shifts from its far end. `stand` holds the live outputs'
/// rectangles and follows the moves. Returns those that did not get there, whose place another
/// output holds or the compositor refused.
async fn move_outputs(
    outputs: &WaylandOutputs,
    stand: &mut BTreeMap<u32, Layout>,
    targets: &BTreeMap<u32, (i32, i32)>,
) -> Vec<u32> {
    let moved = |id: &u32, stand: &BTreeMap<u32, Layout>| {
        let ((x, y), at) = (*targets.get(id)?, *stand.get(id)?);
        ((at.x, at.y) != (x, y)).then_some(Layout { x, y, ..at })
    };
    let mut waiting: Vec<u32> = targets.keys().copied().collect();
    waiting.retain(|id| moved(id, stand).is_some());
    let mut refused = Vec::new();
    while let Some(at) = waiting.iter().position(|id| {
        moved(id, stand).is_some_and(|to| {
            let mut others = stand.iter().filter(|(other, _)| *other != id);
            !others.any(|(_, other)| other.overlaps(&to))
        })
    }) {
        let id = waiting.remove(at);
        let (x, y) = targets[&id];
        if outputs.move_output(id, x, y).await {
            stand.entry(id).and_modify(|at| (at.x, at.y) = (x, y));
        } else {
            refused.push(id);
        }
    }
    waiting.extend(refused);
    waiting
}

/// The outputs that hold room of the layout, by id: every live one but the view the primary's
/// capture binds to, which goes where its screen does.
fn standing(existing: &Outputs) -> BTreeMap<u32, Layout> {
    let screens = existing.values().filter(|d| d.0 != wayland_output_id(None));
    screens
        .map(|d| (d.0, Layout::new(d.1, d.2, d.3, d.4)))
        .collect()
}

/// The first half of a whole-layout apply, before the primary's capture start: destroy what no
/// display wants, shrink the secondaries that give room up, move the primary and the secondaries
/// (recreating what is in the primary's way, and re-anchoring it at the origin without its
/// secondaries where nothing frees its place), grow its screen to hold its rectangle at
/// `primary_scale`, and retire the session screens of displays that left. A secondary that has to
/// wait for the primary to shrink stays where it is for [`after_primary`].
///
/// `keep` names the live captures that follow the layout; those whose output went away are in the
/// outcome's `restart`.
pub async fn before_primary(
    outputs: &WaylandOutputs,
    screens: Option<&Arc<SessionScreens>>,
    layouts: &mut Layouts,
    keep: &HashSet<String>,
    primary_scale: f64,
) -> LayoutOutcome {
    let mut outcome = LayoutOutcome::default();
    let existing = outputs.list().await;
    let mut wanted: Vec<(u32, String)> = layouts
        .keys()
        .filter(|d| *d != PRIMARY_DISPLAY)
        .map(|d| (wayland_output_id(Some(d)), d.clone()))
        .collect();
    wanted.sort();
    // The primary's screen and the view its capture binds to always persist.
    let session = [WAYLAND_SCREEN_OUTPUT_ID, wayland_output_id(None)];
    for desc in existing.values() {
        let oid = desc.0;
        if !session.contains(&oid) && !wanted.iter().any(|(id, _)| *id == oid) {
            info!(target: "display", "Destroying stale Wayland output {oid}.");
            outputs.destroy_output(oid).await;
        }
    }
    let mut stand = standing(&existing);
    stand.retain(|oid, _| {
        *oid == WAYLAND_SCREEN_OUTPUT_ID || wanted.iter().any(|(id, _)| id == oid)
    });
    let mut targets = BTreeMap::new();
    let mut recreate = Vec::new();
    for (oid, did) in &wanted {
        let (Some(layout), Some(desc)) = (layouts.get(did).copied(), existing.get(oid)) else {
            continue;
        };
        targets.insert(*oid, (layout.x, layout.y));
        let shrinks = desc.3 > layout.w || desc.4 > layout.h;
        if !shrinks {
            continue;
        }
        if outputs.shrink_output(desc, layout.w, layout.h).await {
            stand.entry(*oid).and_modify(|at| {
                (at.w, at.h) = (at.w.min(layout.w), at.h.min(layout.h));
            });
        } else {
            info!(target: "display", "Wayland output {oid} cannot shrink to {}x{}; recreating it.", layout.w, layout.h);
            recreate.push(*oid);
        }
    }
    let target = layouts.get(PRIMARY_DISPLAY).copied().unwrap_or_default();
    let screen = stand.get(&WAYLAND_SCREEN_OUTPUT_ID).copied();
    targets.insert(WAYLAND_SCREEN_OUTPUT_ID, (target.x, target.y));
    let grows = screen.is_some_and(|at| target.w > at.w || target.h > at.h);
    let mut left = Vec::new();
    // First with what cannot shrink gone, then with what still waits where the primary needs the
    // room, then with every secondary out of the primary's way.
    for round in 0..3 {
        for oid in recreate.drain(..) {
            if stand.remove(&oid).is_none() {
                continue;
            }
            outputs.destroy_output(oid).await;
            let did = wanted.iter().find(|(id, _)| *id == oid);
            if let Some((_, did)) = did.filter(|(_, did)| keep.contains(did)) {
                outcome.restart.push(did.clone());
            }
        }
        left = move_outputs(outputs, &mut stand, &targets).await;
        let stuck = left.contains(&WAYLAND_SCREEN_OUTPUT_ID);
        if !stuck && (!grows || left.is_empty()) {
            break;
        }
        let secondary = |oid: &u32| *oid != WAYLAND_SCREEN_OUTPUT_ID;
        recreate = left.iter().copied().filter(secondary).collect();
        if stuck && (round == 1 || recreate.is_empty()) {
            recreate = stand.keys().copied().filter(secondary).collect();
        }
        if recreate.is_empty() {
            break;
        }
        info!(target: "display", "Wayland outputs {recreate:?} are in the primary's way; recreating them.");
    }
    if left.contains(&WAYLAND_SCREEN_OUTPUT_ID) {
        outputs.reposition_primary(0, 0).await;
        if let Some(primary) = layouts.get_mut(PRIMARY_DISPLAY) {
            primary.x = 0;
            primary.y = 0;
        }
        outcome.reanchored = true;
        for (_, did) in &wanted {
            layouts.remove(did);
            outcome.dropped.push(DroppedDisplay {
                display_id: did.clone(),
                reason: "The compositor cannot move the primary output for this arrangement."
                    .into(),
            });
        }
    }
    if let Some(primary) = layouts.get(PRIMARY_DISPLAY) {
        outputs
            .size_screen(primary.w, primary.h, primary_scale, true)
            .await;
    }
    if let Some(screens) = screens {
        let attached: Vec<String> = layouts
            .keys()
            .filter(|d| *d != PRIMARY_DISPLAY)
            .cloned()
            .collect();
        screens.ensure_screens(&attached).await;
        screens.resync();
    }
    outcome
}

/// The second half, once the primary's capture start sized its screen: move the secondaries that
/// waited for it, and give every other laid-out one its session screen and its capture output, at
/// its rectangle and at the scale the session left for it, by `dpis` (display to DPI). One that
/// cannot move is recreated, and named in the outcome's `restart`. A display either compositor
/// refuses is dropped from `layouts` with that reason, and the primary returns to the origin where
/// the arrangement was built around it, which its capture follows live. The scale of each output
/// created is in the outcome's `scales`.
pub async fn after_primary(
    outputs: &WaylandOutputs,
    screens: Option<&Arc<SessionScreens>>,
    layouts: &mut Layouts,
    dpis: &HashMap<String, String>,
) -> LayoutOutcome {
    let mut outcome = LayoutOutcome::default();
    let mut wanted: HashMap<u32, String> = HashMap::new();
    let secondaries: Vec<String> = layouts
        .keys()
        .filter(|d| *d != PRIMARY_DISPLAY)
        .cloned()
        .collect();
    for did in &secondaries {
        match wanted.entry(wayland_output_id(Some(did))) {
            Entry::Occupied(_) => {
                layouts.remove(did);
                outcome.dropped.push(DroppedDisplay {
                    display_id: did.clone(),
                    reason: "This display's name collides with another display's output.".into(),
                });
            }
            Entry::Vacant(free) => {
                free.insert(did.clone());
            }
        }
    }
    if wanted.is_empty() {
        return outcome;
    }
    let mut existing = outputs.list().await;
    let mut ordered: Vec<(u32, String)> = wanted.into_iter().collect();
    ordered.sort();
    let placed = ordered.iter().filter_map(|(oid, did)| {
        let layout = layouts.get(did)?;
        Some((*oid, (layout.x, layout.y)))
    });
    let targets: BTreeMap<u32, (i32, i32)> = placed.collect();
    for oid in move_outputs(outputs, &mut standing(&existing), &targets).await {
        info!(target: "display", "Wayland output {oid} cannot move to its place; recreating it.");
        outputs.destroy_output(oid).await;
        existing.remove(&oid);
        let did = ordered.iter().find(|(id, _)| *id == oid);
        outcome.restart.extend(did.map(|(_, did)| did.clone()));
    }
    let mut created_any = false;
    for (oid, did) in ordered {
        if existing.contains_key(&oid) {
            continue;
        }
        let Some(layout) = layouts.get(&did).copied() else {
            continue;
        };
        let dpi = dpis.get(&did).map_or("96", String::as_str);
        let mut scale = dpi_scale(dpi);
        let mut refusal = None;
        if let Some(screens) = screens {
            if screens
                .ensure_screen(&did, Some((layout.w, layout.h)), scale)
                .await
            {
                scale = screens
                    .realize_dpi(dpi, &did, Some((layout.w, layout.h)))
                    .await;
            } else {
                refusal = Some(SCREEN_REFUSED);
            }
        }
        if refusal.is_none() {
            if outputs
                .create_output(&did, layout.x, layout.y, layout.w, layout.h, scale)
                .await
            {
                outcome.scales.insert(did.clone(), scale);
                created_any = true;
                continue;
            }
            error!(target: "display", "Wayland create_output {oid} failed.");
            refusal = Some(OUTPUT_REFUSED);
        }
        layouts.remove(&did);
        outcome.dropped.push(DroppedDisplay {
            display_id: did,
            reason: refusal.unwrap_or(OUTPUT_REFUSED).into(),
        });
        if let Some(primary) = layouts.get_mut(PRIMARY_DISPLAY)
            && (primary.x, primary.y) != (0, 0)
            && outputs.reposition_primary(0, 0).await
        {
            primary.x = 0;
            primary.y = 0;
        }
    }
    if created_any && let Some(screens) = screens {
        screens.resync();
    }
    outcome
}
