/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The MIDI inputs of Linux (the ALSA sequencer), Windows (WinMM), and macOS (CoreMIDI).

use std::any::Any;

use midir::{MidiInput, MidiInputPort};

use super::{Heard, Input, Machine};

/// What this program is called among the MIDI programs of the machine.
const NAME: &str = "Selkies";

struct System {
    /// What asks for the inputs there are; each that is opened has one of its own.
    list: MidiInput,
}

/// The MIDI of this system, unless it has none, as a Linux without a sequencer.
pub fn machine() -> Option<Box<dyn Machine>> {
    match MidiInput::new(NAME) {
        Ok(list) => Some(Box::new(System { list })),
        Err(error) => {
            log::warn!(target: "midi", "this system has no MIDI: {error}");
            None
        }
    }
}

impl Machine for System {
    fn inputs(&mut self) -> Vec<Input> {
        let ports = self.list.ports();
        let named = |port: &MidiInputPort| {
            let name = self.list.port_name(port).ok()?;
            Some(Input {
                id: port.id(),
                name: plain(&name),
            })
        };
        ports.iter().filter_map(named).collect()
    }

    fn open(&mut self, id: &str, mut heard: Heard) -> Option<Box<dyn Any + Send>> {
        let port = self.list.find_port_by_id(id)?;
        let input = MidiInput::new(NAME).ok()?;
        let played = move |_: u64, message: &[u8], (): &mut ()| heard(message);
        match input.connect(&port, NAME, played, ()) {
            Ok(open) => Some(Box::new(open)),
            Err(error) => {
                log::debug!(target: "midi", "a MIDI input does not open: {error}");
                None
            }
        }
    }
}

/// The name of a device without what is only so until it is plugged in again: on Linux a port comes as
/// `<device>:<port> <number>:<number>`, and the port mostly has the device's name in its own.
fn plain(name: &str) -> String {
    if !cfg!(target_os = "linux") {
        return name.to_owned();
    }
    let numbers = |end: &str| {
        let parts = end.split_once(':');
        parts.is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
    };
    let named = match name.rsplit_once(' ') {
        Some((named, end)) if numbers(end) => named,
        _ => name,
    };
    let mut colons = named.match_indices(':');
    let own = colons.find(|(at, _)| named[at + 1..].starts_with(&named[..*at]));
    match own {
        Some((at, _)) => named[at + 1..].to_owned(),
        None => named.replacen(':', " ", 1),
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::sync::mpsc::channel;
    use std::thread::sleep;
    use std::time::Duration;

    use midir::MidiOutput;
    use midir::os::unix::VirtualOutput;

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_device_has_one_name_wherever_it_is_plugged_in() {
        assert_eq!(plain("LPK25:LPK25 MIDI 1 24:0"), "LPK25 MIDI 1");
        assert_eq!(plain("Launchkey MK3:Port 2 28:1"), "Launchkey MK3 Port 2");
        assert_eq!(plain("a:b:a:b c 20:0"), "a:b c");
        assert_eq!(plain("Keys"), "Keys");
    }

    /// Plays a device of this program's own, where the system has MIDI at all.
    #[test]
    fn the_systems_own_midi_is_heard() {
        let Some(mut machine) = machine() else {
            eprintln!("this system has no MIDI to try");
            return;
        };
        let name = format!("selkies-try-{}", std::process::id());
        let output = MidiOutput::new(&name).expect("MIDI");
        let mut keys = output.create_virtual(&name).expect("a device");
        let mut find = || {
            // Some systems tell of a new one a moment later.
            for _ in 0..40 {
                let there = machine.inputs();
                if let Some(input) = there.into_iter().find(|one| one.name.contains(&name)) {
                    return Some(input);
                }
                sleep(Duration::from_millis(50));
            }
            None
        };
        let input = find().expect("the device among the inputs");
        let (heard, hears) = channel();
        let heard: Heard = Box::new(move |message| {
            let _ = heard.send(message.to_vec());
        });
        let open = machine.open(&input.id, heard).expect("an open input");

        let note = [0x90, 60, 100];
        keys.send(&note).expect("a note");
        let within = Duration::from_secs(5);
        assert_eq!(hears.recv_timeout(within).as_deref(), Ok(&note[..]));

        let mut long = vec![1; 3_000];
        (long[0], long[2_999]) = (0xf0, 0xf7);
        keys.send(&long).expect("a long message");
        let mut got = Vec::new();
        while got.len() < long.len() {
            got.extend(hears.recv_timeout(within).expect("the rest of it"));
        }
        assert_eq!(got, long);

        drop(open);
        keys.close();
        let there = machine.inputs();
        assert!(there.iter().all(|one| one.id != input.id), "it is gone");
    }
}
