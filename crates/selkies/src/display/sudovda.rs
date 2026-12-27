/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A virtual monitor of the page's exact size, from SudoVDA where the user installed it, and one
//! beside it for a second page where the host has no other.
//!
//! The driver makes a monitor of any size and rate for a program that asks over its device
//! interface, which every account may open. What goes over it is laid out here: the numbers and the
//! structures are those of the driver's `sudovda-ioctl.h` (SudoMaker), which its author gives under
//! the MIT license, CC0, or as public domain, whichever is the least restrictive.
//!
//! A monitor offers the size it was made with, some fractions of it, and a list of common ones, so
//! one of another size is a new monitor: [`Own::fit`] makes it, makes it the primary display, and
//! only then takes the old one away, so that the desktop is never without a monitor and the windows
//! move from one to the other. A size the monitor offers is only a change of its mode.
//!
//! The driver takes every monitor away once no program has called it for its watchdog's time, which
//! is how one goes whose server crashed. That time is the user's to turn off and any program's call
//! starts it again, so a server also takes away what one before it left: a monitor is known by its
//! [`Slot`], which says whose it may be, and a slot no running program holds has no monitor. Nothing
//! here calls Windows, so it is tested on every platform.

/// How many monitors all the servers of a host can have, which is what the driver makes at most
/// unless told otherwise.
pub const SLOTS: u8 = 10;

/// The device interface the driver answers on, as the number of a GUID.
pub const INTERFACE: u128 = 0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d;

/// The driver's requests (`CTL_CODE(FILE_DEVICE_UNKNOWN, .., METHOD_BUFFERED, FILE_ANY_ACCESS)`).
pub mod request {
    pub const ADD: u32 = 0x0022_2000;
    pub const REMOVE: u32 = 0x0022_2004;
    pub const WATCHDOG: u32 = 0x0022_200c;
    pub const PING: u32 = 0x0022_2220;
    pub const PROTOCOL: u32 = 0x0022_23fc;
}

/// The protocol the structures here are of, major and minor.
const PROTOCOL: [u8; 2] = [0, 2];

/// Which of the hosts' monitors one is. Windows keeps a monitor's scale and place by the serial
/// number the driver makes of the identifier, so the few there are stay the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot(pub u8);

impl Slot {
    /// The identifier the driver knows the monitor by, in the memory layout of a GUID.
    pub fn identifier(self) -> [u8; 16] {
        let mut id = [
            0x00, 0x9c, 0x6e, 0x53, 0x0a, 0x7d, 0x4f, 0x4b, 0x9b, 0x21, 0x5e, 0xc1, 0x73, 0x08,
            0xd4, 0x00,
        ];
        id[0] = self.0;
        id[15] = self.0;
        id
    }
}

/// A size and a rate in hertz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub rate: u32,
}

impl Mode {
    /// The mode for a page of `width` by `height` that streams `fps` frames a second; `None` for
    /// what no monitor is. It runs at 60 hertz at least, since the desktop is drawn, and the
    /// pointer moved, no faster than the monitor shows it.
    pub fn of_page(width: i32, height: i32, fps: Option<f64>) -> Option<Self> {
        let side = |v: i32| u32::try_from(v).ok().filter(|v| (2..=16_384).contains(v));
        let rate = fps.filter(|fps| fps.is_finite()).unwrap_or(60.0);
        Some(Self {
            width: side(width)?,
            height: side(height)?,
            rate: rate.ceil().clamp(60.0, 500.0) as u32,
        })
    }
}

/// The monitor as Windows' display configuration numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// The adapter's locally unique identifier, low part and high.
    pub adapter: (u32, i32),
    pub id: u32,
}

/// The request for a monitor: its size, rate, identifier, name, and serial number.
pub fn add_request(slot: Slot, mode: Mode) -> [u8; 56] {
    let mut bytes = [0; 56];
    for (at, value) in [(0, mode.width), (4, mode.height), (8, mode.rate)] {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[12..28].copy_from_slice(&slot.identifier());
    bytes[28..35].copy_from_slice(b"Selkies");
    bytes[42..49].copy_from_slice(b"Selkies");
    bytes[49] = b'0' + slot.0;
    bytes
}

/// The `at`th number of an answer.
fn number(answer: &[u8], at: usize) -> Option<u32> {
    let bytes = answer.get(at * 4..at * 4 + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// The monitor the driver made.
pub fn added(answer: &[u8]) -> Option<Target> {
    Some(Target {
        adapter: (number(answer, 0)?, number(answer, 1)?.cast_signed()),
        id: number(answer, 2)?,
    })
}

/// Whether the driver speaks the protocol of the structures here. It changes the number with them.
pub fn speaks_protocol(answer: &[u8]) -> bool {
    answer.len() >= 4 && answer[..2] == PROTOCOL
}

/// How often to call the driver so that its watchdog, which waits for the seconds of its answer,
/// does not take the monitors away; `None` where it is turned off.
pub fn ping_every(answer: &[u8]) -> Option<std::time::Duration> {
    let seconds = number(answer, 0).filter(|seconds| *seconds > 0)?;
    Some(std::time::Duration::from_millis(u64::from(seconds) * 1000 / 4).min(MOST_BETWEEN_PINGS))
}

/// A driver whose watchdog waits for long is still asked this often whether it is there.
const MOST_BETWEEN_PINGS: std::time::Duration = std::time::Duration::from_secs(5);

/// The driver and the desktop, as [`Own`] uses them.
pub trait Host {
    /// Take a slot no program has, and take away the monitor a program that ended left there.
    fn claim(&mut self) -> Result<Slot, String>;
    /// Take the monitor of a slot away, where it has one, and give the slot back. The desktop shows
    /// it for a moment longer ([`Self::settle`]).
    fn remove(&mut self, slot: Slot);
    /// Wait until the display `gone` of a monitor that was taken away has left the desktop. Whoever
    /// looks at the others from then on finds them as Windows arranged them without it.
    fn settle(&mut self, gone: &str);
    /// Make a monitor and wait until the desktop has it; the name of its display.
    fn add(&mut self, slot: Slot, mode: Mode) -> Result<String, String>;
    /// The size the display of a name shows; `None` for one that is gone.
    fn size(&self, name: &str) -> Option<(u32, u32)>;
    /// Give a display a mode it offers; false where it does not, or Windows refuses.
    fn set(&mut self, name: &str, mode: Mode) -> bool;
    /// Make a display the primary one. `over_own` says that the one before is a monitor of this
    /// server's, which is no layout to come back to.
    fn promote(&mut self, name: &str, over_own: bool) -> Result<(), String>;
}

/// A monitor this server has.
#[derive(Default)]
pub struct Own {
    /// It stands beside the primary display and never takes that place; where is the layout's to say.
    beside: bool,
    /// Its slot, the name of its display, and the rate it was made with, the highest it has.
    monitor: Option<(Slot, String, u32)>,
}

impl Own {
    /// The one of a second page.
    pub fn beside() -> Self {
        Self {
            beside: true,
            monitor: None,
        }
    }

    /// The name of the monitor's display.
    pub fn name(&self) -> Option<&str> {
        self.monitor.as_ref().map(|(_, name, _)| name.as_str())
    }

    /// Have the page's display show `mode` on a monitor of this server's: the one there is, where
    /// it offers the size at that rate, or a new one in its place. Its size, which is the one
    /// before where no new one came to be.
    ///
    /// # Errors
    /// There is no monitor of this server's: the driver made none, or Windows did not take it.
    pub fn fit(&mut self, host: &mut impl Host, mode: Mode) -> Result<(u32, u32), String> {
        let wanted = (mode.width, mode.height);
        let shown = self.name().and_then(|name| host.size(name));
        let fast = matches!(&self.monitor, Some((.., rate)) if *rate >= mode.rate);
        if let (Some(size), Some(name)) = (shown.filter(|_| fast), self.name()) {
            let fits = size == wanted || host.set(name, mode);
            if fits && (self.beside || host.promote(name, false).is_ok()) {
                return Ok(wanted);
            }
        }
        match (self.replace(host, mode), shown) {
            (Err(_), Some(size)) => Ok(size),
            (made, _) => made,
        }
    }

    /// Put a new monitor in the place of the one there is, which goes only once the new one is the
    /// primary display, or there. Windows arranges the monitor that is left as it remembers it, so
    /// that one, the new one or the one before, is given its size and its place once more.
    fn replace(&mut self, host: &mut impl Host, mode: Mode) -> Result<(u32, u32), String> {
        let stood = self.name().and_then(|name| host.size(name));
        if stood.is_none() {
            self.remove(host);
        }
        let slot = host.claim()?;
        let name = host.add(slot, mode).inspect_err(|_| host.remove(slot))?;
        let made = self
            .arrange(host, &name, mode, stood.is_some())
            .and_then(|()| {
                let size = host.size(&name);
                size.ok_or_else(|| "the monitor is gone again".to_string())
            });
        // Where Windows refuses the second time, the monitor is still the one there is.
        match made {
            Ok(size) => {
                let before = self.monitor.replace((slot, name.clone(), mode.rate));
                let Some((old, gone, _)) = before else {
                    return Ok(size);
                };
                host.remove(old);
                host.settle(&gone);
                let _ = self.arrange(host, &name, mode, true);
                Ok(host.size(&name).unwrap_or(size))
            }
            Err(error) => {
                host.remove(slot);
                host.settle(&name);
                if let (Some((_, name, rate)), Some((width, height))) = (&self.monitor, stood) {
                    let before = Mode {
                        width,
                        height,
                        rate: *rate,
                    };
                    let _ = self.arrange(host, name, before, true);
                }
                Err(error)
            }
        }
    }

    /// Have the display `name` show `mode`, and be the primary one unless it stands beside that.
    fn arrange(
        &self,
        host: &mut impl Host,
        name: &str,
        mode: Mode,
        over_own: bool,
    ) -> Result<(), String> {
        if host.size(name) != Some((mode.width, mode.height)) {
            host.set(name, mode);
        }
        if self.beside {
            return Ok(());
        }
        host.promote(name, over_own)
    }

    /// Take the monitor away.
    pub fn remove(&mut self, host: &mut impl Host) {
        if let Some((slot, ..)) = self.monitor.take() {
            host.remove(slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: Mode = Mode {
        width: 1366,
        height: 1024,
        rate: 60,
    };

    /// A driver of a host with a monitor of its own, and what it was asked.
    #[derive(Default)]
    struct Fake {
        claimed: Vec<u8>,
        shown: Vec<(String, (u32, u32))>,
        offers: Vec<(u32, u32)>,
        primary: String,
        did: Vec<String>,
        makes_none: bool,
        /// The displays Windows does not take for the primary one.
        refuses_primary: &'static [&'static str],
        /// The size Windows remembers for every monitor of the driver's.
        remembered: Option<(u32, u32)>,
        /// Windows has yet to arrange the monitors one of them left.
        unsettled: bool,
    }

    impl Host for Fake {
        fn claim(&mut self) -> Result<Slot, String> {
            let slot = (0..SLOTS).find(|slot| !self.claimed.contains(slot));
            let slot = slot.ok_or("none is free")?;
            self.claimed.push(slot);
            Ok(Slot(slot))
        }

        fn remove(&mut self, slot: Slot) {
            self.claimed.retain(|claimed| *claimed != slot.0);
            self.shown
                .retain(|(name, _)| *name != format!("D{}", slot.0));
            self.did.push(format!("remove {}", slot.0));
            self.unsettled = true;
        }

        fn settle(&mut self, _: &str) {
            if std::mem::take(&mut self.unsettled) {
                self.rearrange();
            }
        }

        fn add(&mut self, slot: Slot, mode: Mode) -> Result<String, String> {
            if self.makes_none {
                return Err("too many".into());
            }
            let name = format!("D{}", slot.0);
            // Windows shows a new monitor in a mode of its own choice.
            self.shown.push((name.clone(), (640, 480)));
            self.offers.push((mode.width, mode.height));
            self.did.push(format!("add {}", slot.0));
            self.rearrange();
            Ok(name)
        }

        fn size(&self, name: &str) -> Option<(u32, u32)> {
            let shown = self.shown.iter().find(|(shown, _)| shown == name);
            shown.map(|(_, size)| *size)
        }

        fn set(&mut self, name: &str, mode: Mode) -> bool {
            let size = (mode.width, mode.height);
            let offered = self.offers.contains(&size);
            for (shown, at) in &mut self.shown {
                if offered && shown == name {
                    *at = size;
                }
            }
            offered
        }

        fn promote(&mut self, name: &str, over_own: bool) -> Result<(), String> {
            if self.refuses_primary.contains(&name) {
                return Err("refused".into());
            }
            if self.primary != name {
                self.primary = name.into();
                let over = if over_own { " over own" } else { "" };
                self.did.push(format!("promote {name}{over}"));
            }
            Ok(())
        }
    }

    impl Fake {
        fn did(&mut self) -> Vec<String> {
            std::mem::take(&mut self.did)
        }

        /// What Windows does as a monitor comes or goes: each has the size it remembers, and the
        /// host's own is the primary display.
        fn rearrange(&mut self) {
            let Some(remembered) = self.remembered else {
                return;
            };
            self.shown.iter_mut().for_each(|(_, at)| *at = remembered);
            self.primary = "the host's own".into();
        }
    }

    #[test]
    fn a_page_gets_a_monitor_of_its_size_which_goes_with_the_session() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        assert_eq!(own.fit(&mut host, PAGE), Ok((1366, 1024)));
        assert_eq!(host.did(), ["add 0", "promote D0"]);
        assert_eq!(own.fit(&mut host, PAGE), Ok((1366, 1024)));
        assert!(host.did().is_empty(), "the same size again changes nothing");
        own.remove(&mut host);
        own.remove(&mut host);
        assert_eq!(host.did(), ["remove 0"]);
        assert!(own.name().is_none() && host.claimed.is_empty());
    }

    #[test]
    fn another_size_is_another_monitor_and_the_desktop_is_never_without_one() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        own.fit(&mut host, PAGE).unwrap();
        host.did();
        let wider = Mode {
            width: 1500,
            ..PAGE
        };
        assert_eq!(own.fit(&mut host, wider), Ok((1500, 1024)));
        assert_eq!(host.did(), ["add 1", "promote D1 over own", "remove 0"]);
        assert_eq!(own.name(), Some("D1"));
        assert_eq!(own.fit(&mut host, PAGE), Ok((1366, 1024)));
        assert!(host.did().is_empty(), "a size it offers is a mode of it");
    }

    #[test]
    fn a_second_pages_monitor_never_takes_the_primarys_place() {
        let mut host = Fake::default();
        let (mut own, mut second) = (Own::default(), Own::beside());
        own.fit(&mut host, PAGE).unwrap();
        host.did();
        let wider = Mode {
            width: 1500,
            ..PAGE
        };
        assert_eq!(second.fit(&mut host, wider), Ok((1500, 1024)));
        assert_eq!(host.did(), ["add 1"]);
        let taller = Mode {
            height: 1200,
            ..PAGE
        };
        assert_eq!(second.fit(&mut host, taller), Ok((1366, 1200)));
        assert_eq!(host.did(), ["add 2", "remove 1"]);
        assert_eq!((host.primary.as_str(), own.name()), ("D0", Some("D0")));
        second.remove(&mut host);
        assert_eq!(host.did(), ["remove 2"]);
        assert_eq!(host.shown.len(), 1, "the primary's stays");
    }

    #[test]
    fn a_monitor_that_does_not_come_leaves_the_one_there_is() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        own.fit(&mut host, PAGE).unwrap();
        host.did();
        let wider = Mode {
            width: 1500,
            ..PAGE
        };
        host.makes_none = true;
        assert_eq!(own.fit(&mut host, wider), Ok((1366, 1024)));
        assert_eq!(host.did(), ["remove 1"], "its slot is free again");
        (host.makes_none, host.refuses_primary) = (false, &["D0", "D1"]);
        assert_eq!(own.fit(&mut host, wider), Ok((1366, 1024)));
        assert_eq!(host.did(), ["add 1", "remove 1"]);
        assert_eq!((own.name(), host.claimed.len()), (Some("D0"), 1));
        own.remove(&mut host);
        assert!(own.fit(&mut host, PAGE).is_err());
        assert!(host.shown.is_empty() && host.claimed.is_empty());
    }

    #[test]
    fn a_page_has_its_size_whatever_windows_remembers() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        host.remembered = Some((1024, 768));
        for width in [1366, 1500, 1200] {
            let mode = Mode { width, ..PAGE };
            assert_eq!(own.fit(&mut host, mode), Ok((width, 1024)));
            // What Windows does as the old one goes comes now, where `fit` did not wait for it.
            host.settle("the old one");
            let name = own.name().unwrap();
            assert_eq!(host.size(name), Some((width, 1024)));
            assert_eq!(host.primary, name);
        }
    }

    #[test]
    fn a_page_keeps_its_monitor_as_it_was_where_windows_refuses_the_new_one() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        own.fit(&mut host, PAGE).unwrap();
        (host.remembered, host.refuses_primary) = (Some((1024, 768)), &["D1"]);
        let wider = Mode {
            width: 1500,
            ..PAGE
        };
        assert_eq!(own.fit(&mut host, wider), Ok((1366, 1024)));
        host.settle("the new one");
        assert_eq!(host.shown, [("D0".to_string(), (1366, 1024))]);
        assert_eq!(host.primary, "D0");
    }

    #[test]
    fn a_monitor_the_driver_took_away_is_made_again() {
        let (mut own, mut host) = (Own::default(), Fake::default());
        own.fit(&mut host, PAGE).unwrap();
        host.did();
        host.shown.clear();
        host.primary.clear();
        assert_eq!(own.fit(&mut host, PAGE), Ok((1366, 1024)));
        assert_eq!(
            host.did(),
            ["remove 0", "add 0", "promote D0"],
            "over the host's own monitor, whose layout is saved"
        );
    }

    #[test]
    fn a_request_is_laid_out_as_the_driver_reads_it() {
        let bytes = add_request(Slot(3), PAGE);
        let text = |range: std::ops::Range<usize>| &bytes[range];
        assert_eq!(text(0..4), 1366u32.to_le_bytes());
        assert_eq!(text(4..8), 1024u32.to_le_bytes());
        assert_eq!(text(8..12), 60u32.to_le_bytes());
        assert_eq!(text(12..28), Slot(3).identifier());
        // Two texts of at most 13 bytes and a NUL.
        assert_eq!(text(28..42), b"Selkies\0\0\0\0\0\0\0");
        assert_eq!(text(42..56), b"Selkies3\0\0\0\0\0\0");
        let ids: std::collections::HashSet<_> = (0..SLOTS)
            .map(|slot| Slot(slot).identifier()[..4].to_vec())
            .collect();
        assert_eq!(ids.len(), usize::from(SLOTS), "a serial number each");
    }

    #[test]
    fn an_answer_is_read_and_a_short_one_refused() {
        let answer = [1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 5, 1, 0, 0];
        let target = Target {
            adapter: (1, -1),
            id: 261,
        };
        assert_eq!(added(&answer), Some(target));
        assert_eq!(added(&answer[..11]), None);
        assert!(speaks_protocol(&[0, 2, 1, 1]) && speaks_protocol(&[0, 2, 9, 0]));
        assert!(!speaks_protocol(&[0, 3, 0, 0]) && !speaks_protocol(&[0, 2]));
        let every = |seconds: u32| ping_every(&seconds.to_le_bytes());
        assert_eq!(every(3), Some(std::time::Duration::from_millis(750)));
        assert_eq!(every(3600), Some(MOST_BETWEEN_PINGS));
        assert_eq!((every(0), ping_every(&[])), (None, None));
    }

    #[test]
    fn a_page_asks_for_a_monitor_that_can_be() {
        let mode = |w, h, fps| Mode::of_page(w, h, fps).map(|m| (m.width, m.height, m.rate));
        assert_eq!(mode(1366, 1024, Some(30.0)), Some((1366, 1024, 60)));
        assert_eq!(mode(800, 600, Some(119.88)), Some((800, 600, 120)));
        assert_eq!(mode(800, 600, None), Some((800, 600, 60)));
        assert_eq!(mode(800, 600, Some(f64::NAN)), Some((800, 600, 60)));
        assert_eq!(mode(0, 600, None), None);
        assert_eq!(mode(800, -1, None), None);
        assert_eq!(mode(1_000_000, 600, None), None);
    }

    #[test]
    fn a_faster_stream_gets_a_faster_monitor() {
        let mut host = Fake::default();
        let mut own = Own::default();
        own.fit(&mut host, PAGE).unwrap();
        let before = host.did.len();
        let faster = Mode { rate: 144, ..PAGE };
        own.fit(&mut host, faster).unwrap();
        assert!(host.did.len() > before, "still at 60: {:?}", host.did);
    }
}
