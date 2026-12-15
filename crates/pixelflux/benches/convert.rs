/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a frame's color conversion costs, timed for CodSpeed: a 1920x1080 B,G,R,A desktop
//! picture into the planes a software session encodes, at 8 bits into 4:2:0 and 4:4:4
//! ([`Planes::convert`]) and NV12 ([`HostPlanes::convert_rows`]), and at 10 bits into 4:2:0
//! and 4:4:4, each on one thread so a run costs the same instructions on one CPU.
//!
//! `cargo bench --bench convert` runs them under Criterion.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use pixelflux::encoders::session::{HostPlanes, PlaneLayout, Planes};
use pixelflux::fixtures::{Canvas, paint_video};

const W: usize = 1920;
const H: usize = 1080;

fn convert(c: &mut Criterion) {
    let mut src = vec![0; W * H * 4];
    Canvas::new(W, H).frame(&mut src, H, 0, false);
    paint_video(&mut src, W, (W / 4, H / 4, W / 2, H / 2), 7);
    for (name, i444, depth) in [
        ("i420", false, 8),
        ("i444", true, 8),
        ("i420_10", false, 10),
        ("i444_10", true, 10),
    ] {
        let mut planes = Planes::new(W, H, i444, depth);
        c.bench_function(&format!("convert_{name}"), |b| {
            b.iter(|| planes.convert(black_box(&src), W * 4, false, false, false, 1))
        });
    }
    let mut nv12 = HostPlanes::new(PlaneLayout::Nv12, W, H);
    c.bench_function("convert_nv12", |b| {
        b.iter(|| nv12.convert_rows(black_box(&src), W * 4, 0, H, 1))
    });
}

criterion_group!(benches, convert);
criterion_main!(benches);
