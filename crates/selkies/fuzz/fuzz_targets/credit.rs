/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The window of an upload on credit (`src/files/credit.rs`), whose clock stamps and message
//! sizes are the page's word. Whatever it claims, the limit never goes back, what it may have out
//! stays within the window's ceiling, a message fits the socket's, and every time and rate the
//! socket acts on is finite.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../src/files"]
mod files {
    /// What `credit.rs` reaches of its neighbor.
    pub mod pacing {
        pub struct Allowance;
        impl Allowance {
            pub const RATE_FLOOR: f64 = 48.0 * 1024.0;
        }
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Segments {
            pub arrived: u32,
            pub disordered: u32,
        }
    }
    pub mod credit;
}
#[allow(dead_code)]
#[path = "../../src/ws"]
mod ws {
    pub mod uplink;
}

use files::credit::Credit;
use files::pacing::Segments;

/// The window's ceiling and what credit that comes back late may add to it.
const MOST_OUT: u64 = 4 << 30;

fuzz_target!(|data: &[u8]| {
    let mut now = 1000.0;
    let mut credit = Credit::new(now);
    credit.begin(0.0, now);
    let mut limit = 0;
    for step in data.as_chunks::<11>().0 {
        // Up to a second and a half between messages, mostly far less.
        let wait = f64::from(u16::from_le_bytes([step[1], step[2]]));
        now += wait * [1e-7, 1e-6, 1e-5, 2e-5][usize::from(step[0] >> 6)];
        let stamp = f64::from_le_bytes(step[3..11].try_into().unwrap());
        let stamp = if step[0] & 1 == 0 {
            now - 0.01 * f64::from(step[3]) / 255.0
        } else {
            stamp / 1e3
        };
        if !stamp.is_finite() {
            continue;
        }
        match step[0] >> 1 & 7 {
            0 => credit.begin(stamp, now),
            1 => {
                let arrived = u32::from(step[3]);
                let disordered = u32::from(step[4]);
                if credit.looks(now) {
                    credit.losses(Segments {
                        arrived,
                        disordered,
                    });
                }
            }
            _ => {
                // The socket takes no more than one message, and none past what it granted is held.
                let most = credit.message().min(Credit::MESSAGE_MAX);
                let bytes = (usize::from(step[4]) + 1) * most / 256;
                credit.arrive(bytes.max(1), stamp, now);
            }
        }
        match credit.grant(now) {
            Ok(told) => {
                assert!(told >= limit, "{told} after {limit}");
                limit = told;
            }
            Err(again) => assert!(again.is_none_or(|at| at.is_finite() && at - now < 1e9)),
        }
        assert!(credit.released() || limit <= credit.arrived() + MOST_OUT);
        assert!((1..=Credit::MESSAGE_MAX).contains(&credit.message()));
        assert!(
            credit
                .page_pace()
                .is_none_or(|pace| pace.is_finite() && pace >= 0.0)
        );
    }
});
