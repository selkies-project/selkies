/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A reader of HID report descriptors, for the tests: how many bits each report has.

use std::collections::BTreeMap;

/// The reports a descriptor declares, each with its bits past the number.
#[derive(Debug, Default)]
pub struct Reports {
    pub input: BTreeMap<u8, usize>,
    pub output: BTreeMap<u8, usize>,
    pub feature: BTreeMap<u8, usize>,
    /// The collections still open at the end.
    pub depth: i32,
}

/// Read `descriptor`, which has to be whole.
pub fn reports(descriptor: &[u8]) -> Reports {
    let mut reports = Reports::default();
    let (mut number, mut size, mut count) = (0, 0, 0);
    let mut rest = descriptor;
    while let [prefix, tail @ ..] = rest {
        let long = [0, 1, 2, 4][usize::from(prefix & 3)];
        let (data, next) = tail.split_at(long);
        let value = data
            .iter()
            .rev()
            .fold(0usize, |value, byte| value << 8 | usize::from(*byte));
        let bits = size * count;
        match prefix & 0xfc {
            0x74 => size = value,
            0x94 => count = value,
            0x84 => number = u8::try_from(value).unwrap(),
            0x80 => *reports.input.entry(number).or_default() += bits,
            0x90 => *reports.output.entry(number).or_default() += bits,
            0xb0 => *reports.feature.entry(number).or_default() += bits,
            0xa0 => reports.depth += 1,
            0xc0 => reports.depth -= 1,
            _ => {}
        }
        rest = next;
    }
    reports
}
