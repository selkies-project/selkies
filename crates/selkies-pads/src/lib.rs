/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The virtual gamepads of a Windows host: what the server and Selkies' own driver say to each
//! other, and what each pad is as a HID device.
//!
//! The driver (`driver/driver.c`) runs in Windows' host process for user-mode drivers and makes
//! HID devices through Windows' Virtual HID Framework. All it knows of a pad, and all it reads of
//! what a client of its or a game sent, is here, in safe code that is tested and fuzzed on every
//! platform: the C code asks for a decision and carries it out. The server uses the same module, so
//! there is one definition of each message.
//!
//! A client opens the driver's one device and sends four requests, each of a fixed size:
//!
//! | Request | In | Out |
//! | --- | --- | --- |
//! | [`IOCTL_PLUG`] | [`plug`]: the version, a slot, a [`Kind`] | |
//! | [`IOCTL_UNPLUG`] | [`unplug`]: a slot | |
//! | [`IOCTL_STATE`] | [`state`]: a slot and the input report of its pad | |
//! | [`IOCTL_OUTPUT`] | | [`Output`], once a game set the motors or the light of one |
//!
//! A slot is the client's own: two clients that name the same have two pads. A pad goes with
//! [`IOCTL_UNPLUG`] or with the handle it was plugged in through, however that ends.
//!
//! A client names a [`Kind`] and never a descriptor, so whoever may open the device can make a
//! gamepad with it and no keyboard.

#![cfg_attr(not(any(test, feature = "client")), no_std)]

#[cfg(all(windows, feature = "client"))]
pub mod device;
pub mod dualshock4;
#[cfg(feature = "driver")]
mod ffi;
#[cfg(test)]
mod hid;
pub mod xbox;

/// The version of the messages, which the driver holds a client to.
pub const VERSION: u8 = 1;
/// The slots of one client.
pub const SLOTS: u8 = 4;
/// The most pads there are at once, of every client together.
pub const PADS: usize = 16;

/// The interface of the driver's device: `{5B1C6A0E-93D7-4E0B-8F1B-6C2C4D0F7A31}`.
pub const INTERFACE: u128 = 0x5b1c6a0e_93d7_4e0b_8f1b_6c2c4d0f7a31;

/// `CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_READ_DATA | FILE_WRITE_DATA)`.
const fn control(function: u32) -> u32 {
    0x22 << 16 | 0x3 << 14 | function << 2
}

pub const IOCTL_PLUG: u32 = control(0x900);
pub const IOCTL_UNPLUG: u32 = control(0x901);
pub const IOCTL_STATE: u32 = control(0x902);
pub const IOCTL_OUTPUT: u32 = control(0x903);

/// The longest input report there is, its number included.
pub const LONGEST_REPORT: usize = 64;
/// The size of an [`Output`] as it is sent.
pub const OUTPUT_SIZE: usize = 8;

/// The gamepads the driver can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// An Xbox Series controller, which Windows' own filter turns into one of XInput's.
    Xbox = 1,
    /// A DualShock 4, with motion, a touchpad, and a light bar.
    DualShock4 = 2,
}

/// A gamepad as a HID device.
#[derive(Clone, Copy, Debug)]
pub struct Device {
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    /// The HID report descriptor.
    pub descriptor: &'static [u8],
    /// What Windows looks a driver up by, as UTF-16 strings that each end in a zero, with one more
    /// at the end.
    pub hardware_ids: &'static [u16],
    /// The number and the size of the one input report, its number included.
    pub input: (u8, usize),
}

impl Kind {
    /// The gamepad a byte of a message names.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Xbox),
            2 => Some(Self::DualShock4),
            _ => None,
        }
    }

    /// The gamepad as a HID device.
    pub const fn device(self) -> &'static Device {
        match self {
            Self::Xbox => &xbox::DEVICE,
            Self::DualShock4 => &dualshock4::DEVICE,
        }
    }

    /// The feature report `number` a program asks the gamepad for, its number first; `pad` tells
    /// the pads there are at once apart.
    pub fn feature(self, pad: u8, number: u8) -> Option<Feature> {
        match self {
            Self::Xbox => None,
            Self::DualShock4 => dualshock4::feature(pad, number),
        }
    }

    /// What the output report `report`, its number first, sets on the gamepad in `slot`.
    pub fn output(self, slot: u8, report: &[u8]) -> Option<Output> {
        match self {
            Self::Xbox => xbox::output(slot, report),
            Self::DualShock4 => dualshock4::output(slot, report),
        }
    }
}

/// A feature report, its number first.
#[derive(Clone, Copy, Debug)]
pub struct Feature {
    bytes: [u8; LONGEST_REPORT],
    size: usize,
}

impl Feature {
    fn new<const N: usize>(report: [u8; N]) -> Self {
        const { assert!(N <= LONGEST_REPORT) };
        let mut bytes = [0; LONGEST_REPORT];
        bytes[..N].copy_from_slice(&report);
        Self { bytes, size: N }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.size]
    }
}

/// What a game set on a gamepad.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub slot: u8,
    /// The large, slow motor and the small, fast one, where the report sets them.
    pub motors: Option<(u8, u8)>,
    /// The light bar's red, green, and blue, where the report sets it.
    pub light: Option<[u8; 3]>,
}

impl Output {
    const MOTORS: u8 = 1;
    const LIGHT: u8 = 2;

    /// This on top of what was set before and nobody has read: the last word on each part.
    pub fn over(self, before: Self) -> Self {
        Self {
            slot: self.slot,
            motors: self.motors.or(before.motors),
            light: self.light.or(before.light),
        }
    }

    /// As it is sent.
    pub fn to_bytes(self) -> [u8; OUTPUT_SIZE] {
        let (large, small) = self.motors.unwrap_or_default();
        let [red, green, blue] = self.light.unwrap_or_default();
        let part = |set: bool, bit: u8| if set { bit } else { 0 };
        let parts =
            part(self.motors.is_some(), Self::MOTORS) | part(self.light.is_some(), Self::LIGHT);
        [self.slot, parts, large, small, red, green, blue, 0]
    }

    /// What was sent; nothing for bytes of another size, or that name no slot.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let [slot, parts, large, small, red, green, blue, _] = *bytes else {
            return None;
        };
        (slot < SLOTS).then_some(Self {
            slot,
            motors: (parts & Self::MOTORS != 0).then_some((large, small)),
            light: (parts & Self::LIGHT != 0).then_some([red, green, blue]),
        })
    }
}

/// The message that plugs a gamepad in.
pub const fn plug(slot: u8, kind: Kind) -> [u8; 4] {
    [VERSION, slot, kind as u8, 0]
}

/// Why a message is not carried out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The client speaks another version of the messages.
    Version,
    /// The message is not one the client may send.
    Message,
}

/// The slot and the gamepad the message `bytes` plugs in.
pub fn read_plug(bytes: &[u8]) -> Result<(u8, Kind), Refusal> {
    match *bytes {
        [version, ..] if version != VERSION => Err(Refusal::Version),
        [_, slot, kind, 0] if slot < SLOTS => match Kind::from_byte(kind) {
            Some(kind) => Ok((slot, kind)),
            None => Err(Refusal::Message),
        },
        _ => Err(Refusal::Message),
    }
}

/// The message that takes the gamepad of `slot` away.
pub const fn unplug(slot: u8) -> [u8; 1] {
    [slot]
}

/// The slot the message `bytes` names first.
pub fn read_slot(bytes: &[u8]) -> Result<u8, Refusal> {
    match bytes.first() {
        Some(slot) if *slot < SLOTS => Ok(*slot),
        _ => Err(Refusal::Message),
    }
}

/// The message that gives the gamepad of `slot` the input report `report`, into `buffer`.
pub fn state<'a>(slot: u8, report: &[u8], buffer: &'a mut [u8; 1 + LONGEST_REPORT]) -> &'a [u8] {
    let size = report.len().min(LONGEST_REPORT);
    buffer[0] = slot;
    buffer[1..=size].copy_from_slice(&report[..size]);
    &buffer[..=size]
}

/// The input report in the message `bytes` for a gamepad of `kind`: the one it has, whole.
pub fn read_state(kind: Kind, bytes: &[u8]) -> Result<&[u8], Refusal> {
    let (number, size) = kind.device().input;
    match bytes.get(1..) {
        Some(report) if report.len() == size && report.first() == Some(&number) => Ok(report),
        _ => Err(Refusal::Message),
    }
}

/// ASCII as the hardware IDs hold it, `|` where a string ends.
const fn utf16<const N: usize>(text: &[u8; N]) -> [u16; N] {
    let mut out = [0; N];
    let mut at = 0;
    while at < N {
        out[at] = if text[at] == b'|' { 0 } else { text[at] as u16 };
        at += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [Kind; 2] = [Kind::Xbox, Kind::DualShock4];

    #[test]
    fn a_plug_is_read_as_it_was_written_and_no_other_is() {
        for kind in KINDS {
            assert_eq!(read_plug(&plug(3, kind)), Ok((3, kind)));
            assert_eq!(read_plug(&plug(SLOTS, kind)), Err(Refusal::Message));
        }
        let good = plug(0, Kind::Xbox);
        assert_eq!(read_plug(&[VERSION + 1, 0, 1, 0]), Err(Refusal::Version));
        for bad in [
            &good[..3],
            &[good.as_slice(), &[0]].concat(),
            &[],
            &[VERSION, 0, 0, 0],
            &[VERSION, 0, 3, 0],
            &[VERSION, 0, 1, 9],
        ] {
            assert_eq!(read_plug(bad), Err(Refusal::Message), "{bad:?}");
        }
    }

    #[test]
    fn a_state_is_the_whole_report_of_its_gamepad() {
        for kind in KINDS {
            let (number, size) = kind.device().input;
            let mut report = vec![7; size];
            report[0] = number;
            let mut buffer = [0; 1 + LONGEST_REPORT];
            let sent = state(2, &report, &mut buffer);
            assert_eq!(read_slot(sent), Ok(2));
            assert_eq!(read_state(kind, sent), Ok(report.as_slice()));
            assert_eq!(read_state(kind, &sent[..size]), Err(Refusal::Message));
            assert_eq!(
                read_state(kind, &[sent, &[0]].concat()),
                Err(Refusal::Message)
            );
            let mut other = sent.to_vec();
            other[1] = number + 1;
            assert_eq!(read_state(kind, &other), Err(Refusal::Message));
        }
        assert_eq!(read_slot(&unplug(SLOTS)), Err(Refusal::Message));
        assert_eq!(read_slot(&[]), Err(Refusal::Message));
        assert_eq!(read_state(Kind::Xbox, &[]), Err(Refusal::Message));
    }

    #[test]
    fn an_output_is_read_as_it_was_written_and_keeps_what_nobody_read() {
        let motors = Output {
            slot: 1,
            motors: Some((9, 8)),
            light: None,
        };
        let light = Output {
            slot: 1,
            motors: None,
            light: Some([1, 2, 3]),
        };
        for output in [motors, light, light.over(motors)] {
            assert_eq!(Output::from_bytes(&output.to_bytes()), Some(output));
        }
        assert_eq!(
            light.over(motors),
            Output {
                slot: 1,
                motors: Some((9, 8)),
                light: Some([1, 2, 3])
            }
        );
        let still = Output {
            motors: Some((0, 0)),
            ..motors
        };
        assert_eq!(still.over(motors), still, "the last word counts");
        assert_eq!(Output::from_bytes(&[SLOTS, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(Output::from_bytes(&[0; 7]), None);
    }

    /// The control codes and the interface as Windows' headers would make them.
    #[test]
    fn the_requests_have_their_codes() {
        assert_eq!(
            [IOCTL_PLUG, IOCTL_UNPLUG, IOCTL_STATE, IOCTL_OUTPUT],
            [0x22e400, 0x22e404, 0x22e408, 0x22e40c]
        );
    }

    /// What Windows makes of each descriptor: the reports the code here reads and writes, of the
    /// sizes it takes them to have, in whole bytes.
    #[test]
    fn each_descriptor_declares_the_reports_that_are_sent() {
        for kind in KINDS {
            let device = kind.device();
            let reports = hid::reports(device.descriptor);
            let (number, size) = device.input;
            assert_eq!(
                reports.input.get(&number),
                Some(&((size - 1) * 8)),
                "{kind:?}"
            );
            assert_eq!(reports.input.len(), 1, "{kind:?}");
            assert!(size <= LONGEST_REPORT);
            for (number, bits) in &reports.feature {
                let answer = kind
                    .feature(0, *number)
                    .unwrap_or_else(|| panic!("{kind:?} answers {number:#x}"));
                let answer = answer.bytes();
                assert_eq!(
                    (answer[0], (answer.len() - 1) * 8),
                    (*number, *bits),
                    "{kind:?}"
                );
            }
            let ids = device.hardware_ids;
            assert_eq!(ids[ids.len() - 2..], [0, 0], "{kind:?}");
            assert_eq!(hid::reports(device.descriptor).depth, 0);
        }
        let output = |kind: Kind| hid::reports(kind.device().descriptor).output;
        assert_eq!(
            output(Kind::Xbox)[&xbox::OUTPUT],
            (xbox::OUTPUT_SIZE - 1) * 8
        );
        assert_eq!(
            output(Kind::DualShock4)[&dualshock4::OUTPUT],
            (dualshock4::OUTPUT_SIZE - 1) * 8
        );
    }
}
