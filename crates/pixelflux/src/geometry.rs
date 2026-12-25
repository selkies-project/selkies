/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The rectangles the frame pipeline measures damage in: Smithay's where the compositor is, and
//! the few operations of theirs it uses where there is none.

#[cfg(target_os = "linux")]
pub use smithay::utils::{Physical, Rectangle};

#[cfg(not(target_os = "linux"))]
pub use portable::{Physical, Rectangle};

#[cfg(not(target_os = "linux"))]
mod portable {
    use std::marker::PhantomData;

    /// The pixels of an output.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Physical;

    /// A position in `Space`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Point<N, Space> {
        pub x: N,
        pub y: N,
        space: PhantomData<Space>,
    }

    /// A width and height in `Space`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Size<N, Space> {
        pub w: N,
        pub h: N,
        space: PhantomData<Space>,
    }

    /// A rectangle in `Space`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Rectangle<N, Space> {
        pub loc: Point<N, Space>,
        pub size: Size<N, Space>,
    }

    impl<N, Space> Rectangle<N, Space> {
        pub const fn new(loc: Point<N, Space>, size: Size<N, Space>) -> Self {
            Rectangle { loc, size }
        }
    }

    impl<Space> Rectangle<i32, Space> {
        /// Whether the two share a pixel.
        pub fn overlaps(self, other: Self) -> bool {
            self.loc.x < other.loc.x + other.size.w
                && other.loc.x < self.loc.x + self.size.w
                && self.loc.y < other.loc.y + other.size.h
                && other.loc.y < self.loc.y + self.size.h
        }
    }

    impl<N, Space> From<(N, N)> for Point<N, Space> {
        fn from((x, y): (N, N)) -> Self {
            Point {
                x,
                y,
                space: PhantomData,
            }
        }
    }

    impl<N, Space> From<(N, N)> for Size<N, Space> {
        fn from((w, h): (N, N)) -> Self {
            Size {
                w,
                h,
                space: PhantomData,
            }
        }
    }
}
