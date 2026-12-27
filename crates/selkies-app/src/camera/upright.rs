/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Stands a phone's picture upright. Its camera gives it as the sensor lies in the case, and the
//! phone is held any way round.

/// Samples of one kind in the camera's memory.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    /// The bytes from one row to the next, and from one sample to the next in it.
    pub row: usize,
    pub step: usize,
}

/// Copies a picture in 4:2:0, `width` by `height` and turned clockwise by `quarters`, into `data` as
/// three planes without room between the rows. Returns it and its size, or `None` where the planes
/// are not as large as they are said to be.
pub fn upright(
    planes: [Plane<'_>; 3],
    (width, height): (usize, usize),
    quarters: u32,
    mut data: Vec<u8>,
) -> Option<(Vec<u8>, usize, usize)> {
    data.clear();
    // Each sample of the smaller planes stands for four pixels.
    let (width, height) = (width & !1, height & !1);
    if width == 0 || height == 0 {
        return None;
    }
    data.reserve(width * height / 2 * 3);
    for (nth, plane) in planes.iter().enumerate() {
        let (across, down) = if nth == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        turn(plane, across, down, quarters, &mut data)?;
    }
    Some(if quarters.is_multiple_of(2) {
        (data, width, height)
    } else {
        (data, height, width)
    })
}

fn turn(
    plane: &Plane<'_>,
    across: usize,
    down: usize,
    quarters: u32,
    into: &mut Vec<u8>,
) -> Option<()> {
    let (row, step) = (plane.row, plane.step);
    let (last_row, last) = (
        (down - 1).checked_mul(row)?,
        (across - 1).checked_mul(step)?,
    );
    // No sample that is read lies behind this one.
    if step == 0 || row < last + 1 || last_row.checked_add(last)? >= plane.data.len() {
        return None;
    }
    let at = |x: usize, y: usize| plane.data[y * row + x * step];
    match quarters % 4 {
        0 if step == 1 => {
            for y in 0..down {
                into.extend_from_slice(&plane.data[y * row..y * row + across]);
            }
        }
        0 => (0..down).for_each(|y| into.extend((0..across).map(|x| at(x, y)))),
        1 => (0..across).for_each(|x| into.extend((0..down).rev().map(|y| at(x, y)))),
        2 => (0..down)
            .rev()
            .for_each(|y| into.extend((0..across).rev().map(|x| at(x, y)))),
        _ => (0..across)
            .rev()
            .for_each(|x| into.extend((0..down).map(|y| at(x, y)))),
    }
    Some(())
}

/// How many quarters clockwise a picture is turned to stand upright: `sensor` is how far the camera
/// is turned in the case, and `screen` how far what the screen shows is, both in degrees.
pub const fn quarters(sensor: u32, screen: u32, is_front: bool) -> u32 {
    let turned = if is_front {
        sensor + screen
    } else {
        sensor + 360 - screen % 360
    };
    turned / 90 % 4
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of 4 by 2, whose rows have room behind them and whose colors take turns.
    fn turned(quarters: u32) -> (Vec<u8>, usize, usize) {
        let light = Plane {
            data: &[1, 2, 3, 4, 0, 5, 6, 7, 8],
            row: 5,
            step: 1,
        };
        let colors = [10, 20, 11, 21];
        let [blue, red] = [0, 1].map(|from| Plane {
            data: &colors[from..],
            row: 4,
            step: 2,
        });
        upright([light, blue, red], (4, 2), quarters, vec![9; 3]).expect("a picture")
    }

    #[test]
    fn a_picture_is_turned_clockwise() {
        assert_eq!(
            turned(0),
            (vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21], 4, 2)
        );
        assert_eq!(
            turned(1),
            (vec![5, 1, 6, 2, 7, 3, 8, 4, 10, 11, 20, 21], 2, 4)
        );
        assert_eq!(
            turned(2),
            (vec![8, 7, 6, 5, 4, 3, 2, 1, 11, 10, 21, 20], 4, 2)
        );
        assert_eq!(
            turned(3),
            (vec![4, 8, 3, 7, 2, 6, 1, 5, 11, 10, 21, 20], 2, 4)
        );
    }

    #[test]
    fn a_picture_smaller_than_it_says_is_left_out() {
        let short = Plane {
            data: &[0; 7],
            row: 4,
            step: 1,
        };
        assert!(upright([short; 3], (4, 2), 1, Vec::new()).is_none());
        assert!(upright([short; 3], (0, 2), 0, Vec::new()).is_none());
    }

    #[test]
    fn a_phone_is_held_any_way_round() {
        // As most phones are built: the back camera at 90 degrees and the front one at 270.
        assert_eq!(
            [0, 90, 180, 270].map(|held| quarters(90, held, false)),
            [1, 0, 3, 2]
        );
        assert_eq!(
            [0, 90, 180, 270].map(|held| quarters(270, held, true)),
            [3, 0, 1, 2]
        );
    }
}
