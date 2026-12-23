/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! ALSA sequencer sink: an input as a port of the kernel's MIDI sequencer.
//!
//! The sequencer is spoken to through `/dev/snd/seq` itself, so nothing here needs libasound. It
//! has no session of its own: every program allowed to open the device sees the port, whichever
//! user or container it runs in, which is why the port exists only where the device was given to
//! the session. An event goes to the port's subscribers as it is written, so the input writes each
//! message when it is due.

use std::ffi::{c_int, c_ulong, c_void};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr;

use super::Message;

const DEVICE: &str = "/dev/snd/seq";

const IOC_WRITE: c_ulong = 1;
const IOC_READ: c_ulong = 2;

/// `_IOC(direction, 'S', nr, size)`, the encoding `<sound/asequencer.h>` gives its ioctls.
const fn ioc(direction: c_ulong, nr: c_ulong, size: usize) -> c_ulong {
    (direction << 30) | ((size as c_ulong) << 16) | ((b'S' as c_ulong) << 8) | nr
}

const CLIENT_ID: c_ulong = ioc(IOC_READ, 0x01, size_of::<c_int>());
const GET_CLIENT_INFO: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x10, size_of::<ClientInfo>());
const SET_CLIENT_INFO: c_ulong = ioc(IOC_WRITE, 0x11, size_of::<ClientInfo>());
const CREATE_PORT: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x20, size_of::<PortInfo>());

/// Programs may read the port, and subscribe to it.
const CAP_READ: u32 = 1 | 1 << 5;
/// Generic MIDI, which programs look for when they list the inputs there are.
const TYPE_MIDI: u32 = 1 << 1;
/// Hardware, and a connection to a device: what the kernel's own driver says of the port of a
/// device plugged in.
const TYPE_DEVICE: u32 = 1 << 16 | 1 << 19;
/// Made by a program.
const TYPE_SOFTWARE: u32 = 1 << 17;

const QUEUE_DIRECT: u8 = 253;
const ADDRESS_UNKNOWN: u8 = 253;
const ADDRESS_SUBSCRIBERS: u8 = 254;
const LENGTH_VARIABLE: u8 = 1 << 2;

const EVENT_NOTE_ON: u8 = 6;
const EVENT_NOTE_OFF: u8 = 7;
const EVENT_KEY_PRESSURE: u8 = 8;
const EVENT_CONTROLLER: u8 = 10;
const EVENT_PROGRAM_CHANGE: u8 = 11;
const EVENT_CHANNEL_PRESSURE: u8 = 12;
const EVENT_PITCH_BEND: u8 = 13;
const EVENT_SONG_POSITION: u8 = 20;
const EVENT_SONG_SELECT: u8 = 21;
const EVENT_QUARTER_FRAME: u8 = 22;
const EVENT_START: u8 = 30;
const EVENT_CONTINUE: u8 = 31;
const EVENT_STOP: u8 = 32;
const EVENT_CLOCK: u8 = 36;
const EVENT_TUNE_REQUEST: u8 = 40;
const EVENT_RESET: u8 = 41;
const EVENT_SENSING: u8 = 42;
const EVENT_SYSEX: u8 = 130;

/// `struct snd_seq_event`, by the bytes of its fields.
const EVENT_LEN: usize = 28;
const EVENT_DATA: usize = 16;
/// The pieces a SysEx goes out in, which its readers join until its end: the kernel's own driver
/// sends them this size, and a longer event may not fit in a reader's queue.
const SYSEX_PIECE: usize = 256;

/// What the kernel keeps a name in, the zero that ends it included.
pub(super) const NAME_LEN: usize = 64;

/// `struct snd_seq_client_info`.
#[repr(C)]
struct ClientInfo {
    client: c_int,
    kind: c_int,
    name: [u8; NAME_LEN],
    rest: [u32; 29],
}

/// `struct snd_seq_port_info`.
#[repr(C)]
struct PortInfo {
    client: u8,
    port: u8,
    name: [u8; NAME_LEN],
    capability: u32,
    kind: u32,
    midi_channels: c_int,
    midi_voices: c_int,
    synth_voices: c_int,
    read_use: c_int,
    write_use: c_int,
    kernel: *mut c_void,
    flags: u32,
    time_queue: u8,
    direction: u8,
    ump_group: u8,
    reserved: [u8; 57],
}

/// `name` as the kernel keeps one: cut where a character ends, so that a zero follows it.
fn fixed(name: &str) -> [u8; NAME_LEN] {
    let mut out = [0; NAME_LEN];
    let mut len = name.len().min(NAME_LEN - 1);
    while !name.is_char_boundary(len) {
        len -= 1;
    }
    out[..len].copy_from_slice(&name.as_bytes()[..len]);
    out
}

/// # Safety
/// `argument` is what `request` takes.
unsafe fn ioctl<T>(file: &File, request: c_ulong, argument: &mut T) -> io::Result<()> {
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, ptr::from_mut(argument)) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// An input's port; the kernel removes it with the file that made it.
pub struct Port {
    file: File,
    port: u8,
    alone: bool,
}

impl Port {
    /// Make a port called `name`, for an input that is there `alone` or beside its PipeWire node;
    /// fails where the session has no sequencer.
    pub fn open(name: &str, alone: bool) -> io::Result<Port> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(DEVICE)?;
        let name = fixed(name);
        let mut client: c_int = 0;
        let mut info = ClientInfo {
            client,
            kind: 0,
            name,
            rest: [0; 29],
        };
        let mut port = PortInfo {
            client: 0,
            port: 0,
            name,
            capability: CAP_READ,
            kind: TYPE_MIDI | if alone { TYPE_DEVICE } else { TYPE_SOFTWARE },
            midi_channels: 16,
            midi_voices: 0,
            synth_voices: 0,
            read_use: 0,
            write_use: 0,
            kernel: ptr::null_mut(),
            flags: 0,
            time_queue: 0,
            direction: 0,
            ump_group: 0,
            reserved: [0; 57],
        };
        // SAFETY: each ioctl is given the structure its number encodes.
        unsafe {
            ioctl(&file, CLIENT_ID, &mut client)?;
            info.client = client;
            ioctl(&file, GET_CLIENT_INFO, &mut info)?;
            info.name = name;
            ioctl(&file, SET_CLIENT_INFO, &mut info)?;
            port.client = client as u8;
            ioctl(&file, CREATE_PORT, &mut port)?;
        }
        Ok(Port {
            file,
            port: port.port,
            alone,
        })
    }

    /// Whether the port was made for an input with no node.
    pub fn alone(&self) -> bool {
        self.alone
    }

    /// Give a message to the port's subscribers. One that the sequencer refuses is lost, as it is
    /// for a subscriber that does not read.
    pub fn play(&self, message: &Message) {
        encode(self.port, message.bytes(), |event| {
            let _ = (&self.file).write(event);
        });
    }
}

/// The events `message` makes on `port`, each with the bytes that follow it in one write.
fn encode(port: u8, message: &[u8], mut write: impl FnMut(&[u8])) {
    let &[status, ref data @ ..] = message else {
        return;
    };
    let mut event = [0; EVENT_LEN];
    event[3] = QUEUE_DIRECT;
    // The source's port, then where the event goes; the kernel fills in the source's client.
    event[13..16].copy_from_slice(&[port, ADDRESS_SUBSCRIBERS, ADDRESS_UNKNOWN]);
    if status == super::message::SYSEX {
        event[0] = EVENT_SYSEX;
        event[1] = LENGTH_VARIABLE;
        for piece in message.chunks(SYSEX_PIECE) {
            let len = piece.len() as u32;
            event[EVENT_DATA..EVENT_DATA + 4].copy_from_slice(&len.to_ne_bytes());
            write(&[&event, piece].concat());
        }
        return;
    }
    let first = data.first().copied().unwrap_or(0);
    let second = data.get(1).copied().unwrap_or(0);
    let both = i32::from(second) << 7 | i32::from(first);
    let (kind, param, value) = match status {
        0x80..=0xAF => {
            event[0] =
                [EVENT_NOTE_OFF, EVENT_NOTE_ON, EVENT_KEY_PRESSURE][usize::from(status >> 4) - 0x8];
            event[EVENT_DATA..EVENT_DATA + 3].copy_from_slice(&[status & 0x0F, first, second]);
            write(&event);
            return;
        }
        0xB0..=0xBF => (EVENT_CONTROLLER, u32::from(first), i32::from(second)),
        0xC0..=0xCF => (EVENT_PROGRAM_CHANGE, 0, i32::from(first)),
        0xD0..=0xDF => (EVENT_CHANNEL_PRESSURE, 0, i32::from(first)),
        0xE0..=0xEF => (EVENT_PITCH_BEND, 0, both - 8192),
        0xF1 => (EVENT_QUARTER_FRAME, 0, i32::from(first)),
        0xF2 => (EVENT_SONG_POSITION, 0, both),
        0xF3 => (EVENT_SONG_SELECT, 0, i32::from(first)),
        0xF6 => (EVENT_TUNE_REQUEST, 0, 0),
        0xF8 => (EVENT_CLOCK, 0, 0),
        0xFA => (EVENT_START, 0, 0),
        0xFB => (EVENT_CONTINUE, 0, 0),
        0xFC => (EVENT_STOP, 0, 0),
        0xFE => (EVENT_SENSING, 0, 0),
        0xFF => (EVENT_RESET, 0, 0),
        _ => return,
    };
    event[0] = kind;
    event[EVENT_DATA] = if status < 0xF0 { status & 0x0F } else { 0 };
    event[EVENT_DATA + 4..EVENT_DATA + 8].copy_from_slice(&param.to_ne_bytes());
    event[EVENT_DATA + 8..].copy_from_slice(&value.to_ne_bytes());
    write(&event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn structures_and_numbers_match_the_kernel_s() {
        assert_eq!(size_of::<ClientInfo>(), 188);
        assert_eq!(offset_of!(ClientInfo, name), 8);
        assert_eq!(size_of::<PortInfo>(), 168);
        assert_eq!(offset_of!(PortInfo, name), 2);
        assert_eq!(offset_of!(PortInfo, capability), 68);
        assert_eq!(offset_of!(PortInfo, midi_channels), 76);
        assert_eq!(offset_of!(PortInfo, kernel), 96);
        assert_eq!(offset_of!(PortInfo, flags), 104);
        assert_eq!(CLIENT_ID, 0x8004_5301);
        assert_eq!(GET_CLIENT_INFO, 0xc0bc_5310);
        assert_eq!(SET_CLIENT_INFO, 0x40bc_5311);
        assert_eq!(CREATE_PORT, 0xc0a8_5320);
    }

    #[test]
    fn a_name_is_cut_where_a_character_ends() {
        assert_eq!(&fixed("Selkies MIDI Keys")[..18], b"Selkies MIDI Keys\0");
        let long = format!("{}ü", "x".repeat(62));
        assert_eq!(fixed(&long)[60..], *b"xx\0\0", "no half of the last one");
    }

    /// The events a message makes: kind, channel, and either the note's two bytes or the parameter
    /// and value.
    fn events(message: &[u8]) -> Vec<Vec<u8>> {
        let mut events = Vec::new();
        encode(3, message, |event| events.push(event.to_vec()));
        for event in &events {
            assert_eq!(
                event[2..16],
                [0, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 254, 253],
                "sent at once, from port 3 to its subscribers"
            );
        }
        events
    }

    #[test]
    fn each_message_becomes_its_event() {
        for (message, kind, note) in [
            (&[0x90, 60, 100], EVENT_NOTE_ON, [0, 60, 100]),
            (&[0x8F, 61, 5], EVENT_NOTE_OFF, [15, 61, 5]),
            (&[0xA2, 62, 7], EVENT_KEY_PRESSURE, [2, 62, 7]),
        ] {
            let [event] = &events(message)[..] else {
                panic!("one event for {message:x?}");
            };
            assert_eq!((event[0], event[1]), (kind, 0), "{message:x?}");
            assert_eq!(event[16..19], note, "{message:x?}");
        }
        for (message, kind, channel, param, value) in [
            (&[0xB1, 7, 90][..], EVENT_CONTROLLER, 1, 7, 90),
            (&[0xC4, 12], EVENT_PROGRAM_CHANGE, 4, 0, 12),
            (&[0xD9, 33], EVENT_CHANNEL_PRESSURE, 9, 0, 33),
            (&[0xE0, 0, 64], EVENT_PITCH_BEND, 0, 0, 0),
            (&[0xE0, 0, 0], EVENT_PITCH_BEND, 0, 0, -8192),
            (&[0xE0, 127, 127], EVENT_PITCH_BEND, 0, 0, 8191),
            (&[0xF1, 0x23], EVENT_QUARTER_FRAME, 0, 0, 0x23),
            (&[0xF2, 5, 1], EVENT_SONG_POSITION, 0, 0, 133),
            (&[0xF3, 9], EVENT_SONG_SELECT, 0, 0, 9),
            (&[0xF6], EVENT_TUNE_REQUEST, 0, 0, 0),
            (&[0xF8], EVENT_CLOCK, 0, 0, 0),
            (&[0xFA], EVENT_START, 0, 0, 0),
            (&[0xFB], EVENT_CONTINUE, 0, 0, 0),
            (&[0xFC], EVENT_STOP, 0, 0, 0),
            (&[0xFE], EVENT_SENSING, 0, 0, 0),
            (&[0xFF], EVENT_RESET, 0, 0, 0),
        ] {
            let [event] = &events(message)[..] else {
                panic!("one event for {message:x?}");
            };
            assert_eq!(event.len(), EVENT_LEN);
            assert_eq!((event[0], event[1], event[16]), (kind, 0, channel));
            let cell = |at: usize| event[at..at + 4].try_into().unwrap();
            assert_eq!(u32::from_ne_bytes(cell(20)), param, "{message:x?}");
            assert_eq!(i32::from_ne_bytes(cell(24)), value, "{message:x?}");
        }
    }

    #[test]
    fn a_sysex_goes_out_in_pieces() {
        let sysex = [&[0xF0][..], &[5; 600], &[0xF7]].concat();
        let pieces = events(&sysex);
        let mut joined = Vec::new();
        for piece in &pieces {
            assert_eq!((piece[0], piece[1]), (EVENT_SYSEX, LENGTH_VARIABLE));
            let len = u32::from_ne_bytes(piece[16..20].try_into().unwrap()) as usize;
            assert_eq!(piece.len(), EVENT_LEN + len);
            joined.extend_from_slice(&piece[EVENT_LEN..]);
        }
        assert_eq!(pieces.len(), 3);
        assert_eq!(joined, sysex);
    }
}
