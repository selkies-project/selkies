/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the gamepad driver on Windows reads in its host process, which any program that holds its
//! device or finds one of its gamepads may send (`crates/selkies-pads`): the first byte says which
//! of the readers gets the rest. A message is refused, or names a slot and a gamepad there are and
//! carries the one report of that gamepad; what a game sets comes out for the slot it plugged in
//! and is read back as it was written; a feature report has its own number and the size declared.
#![no_main]

use libfuzzer_sys::fuzz_target;
use selkies_pads::{
    Kind, LONGEST_REPORT, Output, SLOTS, plug, read_plug, read_slot, read_state, state,
};

fuzz_target!(|data: &[u8]| {
    let [reader, bytes @ ..] = data else { return };
    let kind = if reader & 0x80 == 0 {
        Kind::Xbox
    } else {
        Kind::DualShock4
    };
    match reader & 3 {
        0 => {
            if let Ok((slot, kind)) = read_plug(bytes) {
                assert!(slot < SLOTS);
                assert_eq!(plug(slot, kind), *bytes);
            }
        }
        1 => {
            if let (Ok(slot), Ok(report)) = (read_slot(bytes), read_state(kind, bytes)) {
                assert!(slot < SLOTS);
                assert_eq!((report[0], report.len()), kind.device().input);
                let mut buffer = [0; 1 + LONGEST_REPORT];
                assert_eq!(state(slot, report, &mut buffer), bytes);
            }
        }
        2 => {
            // Two reports of a game's, the second before anyone read the first
            let slot = (reader >> 2) % SLOTS;
            let (first, second) = bytes.split_at(bytes.len() / 2);
            let first = kind.output(slot, first).unwrap_or_default();
            let Some(second) = kind.output(slot, second) else {
                return;
            };
            let both = second.over(first);
            assert_eq!(both.slot, slot);
            assert!(second.motors.is_none() || both.motors == second.motors);
            assert!(second.light.is_none() || both.light == second.light);
            assert_eq!(Output::from_bytes(&both.to_bytes()), Some(both));
        }
        _ => {
            if let Some(output) = Output::from_bytes(bytes) {
                assert!(output.slot < SLOTS);
            }
            if let [pad, number, ..] = *bytes
                && let Some(report) = kind.feature(pad, number)
            {
                assert_eq!(report.bytes()[0], number);
                assert!(report.bytes().len() <= LONGEST_REPORT);
            }
        }
    }
});
