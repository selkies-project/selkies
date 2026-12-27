/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Follows the sound's devices: which there are, and whether the ones in use still work.
//!
//! No system tells this in one way, so a thread looks for them every other second while a session
//! is on. A device that goes, by its own word or by standing still, is left for the system's own,
//! and one the user picked is taken again once it is back ([`InUse`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _};
use cpal::{Device, ErrorKind};
use parking_lot::Mutex;
use selkies_ui::state::{AudioDeviceEntry, AudioDevicesState};

use crate::sound_aside::{Aside, Making};

/// How often the devices are looked for.
const LOOK: Duration = Duration::from_secs(2);
/// How long after a device was opened or did not open one is tried again.
const AGAIN: Duration = Duration::from_secs(1);
/// After so many in a row that did not open, that is doubled so many times: a sound server that
/// starts anew is back by then, and where there is none each try is for nothing.
const RARER: (u32, u32) = (10, 3);
/// How long a device may take nothing before it is held to be gone: not every one says so.
const STILL: Duration = Duration::from_secs(2);
/// How long one may take to open before the user is told.
const SLOW: Duration = Duration::from_secs(5);
/// How long it may say nothing but errors: one may be as it begins, before its delay is known.
const FAILS: Duration = Duration::from_millis(200);
/// So many times within so long it may run dry, before more is to be asked for at a time.
const DRY: (u32, Duration) = (4, Duration::from_secs(10));

/// What an open device's own thread says of it: that it is lost, how often it had its turn, and
/// that it runs dry over and over.
#[derive(Clone, Default)]
pub struct Alive {
    lost: Arc<AtomicBool>,
    turns: Arc<AtomicU32>,
    dry: Arc<AtomicBool>,
    /// Whether it can be opened with more room, so that one that runs dry is given up.
    has_deeper: bool,
    /// The way its sound goes, which is left with it where that is not the usual one.
    #[cfg(target_os = "linux")]
    route: Option<crate::pipewire::Route>,
}

impl Alive {
    /// One that is given up for running dry where it `has_deeper` ways to be opened.
    pub fn of_depth(has_deeper: bool) -> Self {
        Self {
            has_deeper,
            ..Self::default()
        }
    }

    /// One that plays by `PipeWire`'s own interface.
    #[cfg(target_os = "linux")]
    pub fn by(route: crate::pipewire::Route) -> Self {
        Self {
            route: Some(route),
            ..Self::default()
        }
    }

    /// The device is lost for the reason `why`, and the way its sound went with it.
    #[cfg(target_os = "linux")]
    pub fn leave(&self, why: &str) {
        if let Some(route) = &self.route {
            route.leave(why);
        }
        self.lost.store(true, Ordering::Relaxed);
    }

    /// The device took or gave sound.
    pub fn turn(&self) {
        self.turns.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn turns(&self) -> u32 {
        self.turns.load(Ordering::Relaxed)
    }

    fn lose(&self) {
        #[cfg(target_os = "linux")]
        self.leave("its device took no sound any more");
        self.lost.store(true, Ordering::Relaxed);
    }

    /// What hears the errors of the device, of the `kind` that is named.
    pub fn listener(&self, kind: &'static str) -> impl FnMut(cpal::Error) + Send + 'static {
        let alive = self.clone();
        // The turns it had when it began to fail, and since when that is.
        let mut fails: Option<(u32, Instant)> = None;
        // How often it ran dry, and since when that is counted.
        let mut dry: Option<(u32, Instant)> = None;
        move |err| {
            if err.kind() == ErrorKind::Xrun && alive.has_deeper {
                let now = Instant::now();
                dry = dry.filter(|(_, since)| now.saturating_duration_since(*since) <= DRY.1);
                let (times, _) = dry.get_or_insert((0, now));
                *times += 1;
                if *times == DRY.0 {
                    log::info!(target: "audio", "the {kind} runs dry; it is opened with more room");
                    alive.dry.store(true, Ordering::Relaxed);
                    alive.lose();
                }
                return;
            }
            let is_gone = match err.kind() {
                ErrorKind::DeviceNotAvailable
                | ErrorKind::StreamInvalidated
                | ErrorKind::HostUnavailable
                | ErrorKind::PermissionDenied => true,
                ErrorKind::BackendError => {
                    let (turns, now) = (alive.turns.load(Ordering::Relaxed), Instant::now());
                    fails = fails.filter(|(at, _)| *at == turns);
                    let (_, since) = *fails.get_or_insert((turns, now));
                    now.saturating_duration_since(since) > FAILS
                }
                _ => false,
            };
            if !is_gone {
                log::debug!(target: "audio", "the {kind} says: {err}");
                if err.kind() == ErrorKind::BackendError {
                    // Its thread asks again at once.
                    std::thread::sleep(Duration::from_millis(2));
                }
            } else if !alive.lost.swap(true, Ordering::Relaxed) {
                log::warn!(target: "audio", "the {kind} is lost: {err}");
            }
        }
    }
}

/// The device in use, `S` being what holds it open.
pub struct InUse<S: Send + 'static> {
    open: Option<Open<S>>,
    opening: Option<Opening<S>>,
    /// When one is tried again.
    again: Option<Instant>,
    /// How often in a row none opened, and with how many devices there.
    failed: (u32, usize),
    aside: Aside,
}

/// A device that is being opened.
struct Opening<S> {
    made: Making<Opened<S>>,
    since: Instant,
    is_slow: bool,
    /// Whether it is in the place of one that ran dry.
    was_dry: bool,
    asked: Option<String>,
}

/// What came of opening one.
pub type Opened<S> = Result<(S, Alive), String>;

struct Open<S> {
    stream: S,
    alive: Alive,
    /// The turns it had when that was looked at last, and since when they are as many.
    seen: (u32, Instant),
    /// The device that was asked for, or none for the system's own.
    asked: Option<String>,
}

impl<S: Send + 'static> Default for InUse<S> {
    fn default() -> Self {
        Self {
            open: None,
            opening: None,
            again: None,
            failed: (0, 0),
            aside: Aside::default(),
        }
    }
}

impl<S> Open<S> {
    fn works(&mut self, now: Instant) -> bool {
        let turns = self.alive.turns.load(Ordering::Relaxed);
        if turns != self.seen.0 {
            self.seen = (turns, now);
        } else if now.saturating_duration_since(self.seen.1) > STILL {
            self.alive.lose();
        }
        !self.alive.lost.load(Ordering::Relaxed)
    }
}

impl<S: Send + 'static> InUse<S> {
    /// Lets go of the device; the next one may be opened at once.
    pub fn close(&mut self) {
        (self.opening, self.again) = (None, None);
        self.failed = (0, 0);
        if let Some(open) = self.open.take() {
            self.aside.let_go(open.stream);
        }
    }

    /// Whether the one in use is given up for running dry, until another is open.
    pub fn is_dry(&self) -> bool {
        let open = self.open.as_ref();
        open.is_some_and(|open| open.alive.dry.load(Ordering::Relaxed))
            || self.opening.as_ref().is_some_and(|new| new.was_dry)
    }

    /// What came of the one that is being opened, or that it takes long, which is said once.
    fn hear(&mut self, now: Instant) -> Option<Result<(), String>> {
        let opening = self.opening.as_mut()?;
        let outcome = match opening.made.take() {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                let is_late = now.saturating_duration_since(opening.since) > SLOW;
                let is_news = is_late && !std::mem::replace(&mut opening.is_slow, is_late);
                return is_news.then(|| {
                    opening.was_dry = false;
                    Err("the system does not answer".to_owned())
                });
            }
            Err(why) => Err(why.to_owned()),
        };
        let asked = self.opening.take().and_then(|opening| opening.asked);
        let failed = if outcome.is_ok() {
            0
        } else {
            self.failed.0 + 1
        };
        let rarer = failed.saturating_sub(RARER.0).min(RARER.1);
        self.failed.0 = failed;
        self.again = Some(now + AGAIN * 2u32.pow(rarer));
        Some(outcome.map(|(stream, alive)| {
            self.open = Some(Open {
                stream,
                alive,
                seen: (0, now),
                asked,
            });
        }))
    }

    /// Keeps the device the user `picked` open, or the system's own where that is not among those
    /// `there`. `open` is given the one to open, or none for the system's own, on a thread
    /// of its own. Returns what came of that once it is known.
    pub fn tend(
        &mut self,
        there: &[AudioDeviceEntry],
        picked: &str,
        now: Instant,
        open: impl FnOnce(Option<&str>) -> Opened<S> + Send + 'static,
    ) -> Option<Result<(), String>> {
        if self.opening.is_some() {
            return self.hear(now);
        }
        let is_there = there.iter().any(|device| device.id == picked);
        let wanted = is_there.then(|| picked.to_owned());
        let works = self.open.as_mut().is_some_and(|open| open.works(now));
        let is_right = self.open.as_ref().is_some_and(|open| open.asked == wanted);
        if works && is_right {
            return None;
        }
        if std::mem::replace(&mut self.failed.1, there.len()) != there.len()
            && self.failed.0 > RARER.0
        {
            self.again = None;
        }
        // One that works is changed for another at once, one that does not is not tried all the time.
        if !works && self.again.is_some_and(|again| now < again) {
            return None;
        }
        let (was_dry, failed) = (self.is_dry(), self.failed);
        self.close();
        self.failed = failed;
        let asked = wanted.clone();
        self.opening = Some(Opening {
            made: self.aside.make(move || open(wanted.as_deref())),
            since: now,
            is_slow: false,
            was_dry,
            asked,
        });
        None
    }
}

impl<S: Send + 'static> Drop for InUse<S> {
    fn drop(&mut self) {
        self.close();
    }
}

/// The outputs and the microphones there are.
type There = [Vec<AudioDeviceEntry>; 2];

/// Looks for the devices on a thread of its own, as a system may take long to say. The thread ends
/// as this is dropped.
pub struct Devices {
    found: Arc<Found>,
    thread: Option<std::thread::Thread>,
}

#[derive(Default)]
struct Found {
    /// What there is, where it is not what there was.
    changed: Mutex<Option<There>>,
    looks: AtomicBool,
    done: AtomicBool,
}

impl Devices {
    /// Looks once, and then as [`Self::look`] says.
    #[must_use]
    pub fn begin() -> Self {
        #[cfg(target_os = "linux")]
        crate::sound_cookie::provide();
        let found = Arc::new(Found::default());
        let finds = Arc::clone(&found);
        let thread = std::thread::Builder::new()
            .name("selkies-sound-devices".to_owned())
            .spawn(move || finds.watch());
        let thread = thread
            .inspect_err(|err| log::warn!(target: "audio", "no thread looks for devices: {err}"));
        Self {
            found,
            thread: thread.ok().map(|thread| thread.thread().clone()),
        }
    }

    /// Goes on looking, or waits until that is wanted again.
    pub fn look(&self, looks: bool) {
        if self.found.looks.swap(looks, Ordering::Relaxed) != looks {
            self.wake();
        }
    }

    fn wake(&self) {
        if let Some(thread) = &self.thread {
            thread.unpark();
        }
    }

    /// Puts the devices into `known` where they changed, and returns whether they did.
    pub fn take(&self, known: &mut AudioDevicesState) -> bool {
        let Some([outputs, inputs]) = self.found.changed.lock().take() else {
            return false;
        };
        (known.outputs, known.inputs) = (outputs, inputs);
        true
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        self.found.done.store(true, Ordering::Relaxed);
        self.wake();
    }
}

impl Found {
    fn watch(&self) {
        let (mut last, mut host) = (None, None);
        while !self.done.load(Ordering::Relaxed) {
            let now = there_now(&mut host);
            if last.as_ref() != Some(&now) {
                let [outputs, inputs] = [now[0].len(), now[1].len()];
                log::debug!(target: "audio", "there are {outputs} outputs and {inputs} microphones");
                *self.changed.lock() = Some(now.clone());
                last = Some(now);
            }
            if self.looks.load(Ordering::Relaxed) {
                std::thread::park_timeout(LOOK);
            } else {
                std::thread::park();
            }
        }
    }
}

/// Whether a host is a connection to a sound server, which is kept from one look to the next: the
/// library leaves the thread, the memory, and the files of most that are let go of behind.
fn is_kept(host: &cpal::Host) -> bool {
    #[cfg(target_os = "linux")]
    {
        host.id() == cpal::HostId::PulseAudio
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        false
    }
}

/// The devices there are, by the connection that is `kept` where it still answers. Without one the
/// system is asked anew each time, as a sound server may have begun.
fn there_now(kept: &mut Option<cpal::Host>) -> There {
    if let Some(there) = kept.as_ref().and_then(listed) {
        return there;
    }
    let host = cpal::default_host();
    let there = listed(&host).unwrap_or_default();
    *kept = is_kept(&host).then_some(host);
    there
}

/// The devices of a host, or none where it does not say.
fn listed(host: &cpal::Host) -> Option<There> {
    let entry = |device: Device| {
        let label = device.to_string();
        let id = device
            .id()
            .map_or_else(|_| label.clone(), |id| id.to_string());
        AudioDeviceEntry { id, label }
    };
    let outputs = host.output_devices().map(|all| all.map(entry).collect());
    let inputs = host.input_devices().map(|all| all.map(entry).collect());
    match (outputs, inputs) {
        (Err(_), Err(_)) => None,
        (outputs, inputs) => Some([outputs.unwrap_or_default(), inputs.unwrap_or_default()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The threads of this process that were begun by the one named here, which bear its name.
    #[cfg(target_os = "linux")]
    fn threads_named(name: &str) -> usize {
        let tasks = std::fs::read_dir("/proc/self/task").expect("its threads");
        let names = tasks.flatten().map(|task| task.path().join("comm"));
        let names = names.filter_map(|comm| std::fs::read_to_string(comm).ok());
        names.filter(|comm| comm.trim_end() == name).count()
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a live host audio server"]
    fn looking_for_devices_leaves_nothing_behind() {
        let looks = || {
            let mut host = None;
            let first = there_now(&mut host);
            assert!(host.is_some() && !first[0].is_empty(), "{first:?}");
            for _ in 0..60 {
                assert_eq!(there_now(&mut host), first);
            }
            threads_named("looks")
        };
        let thread = std::thread::Builder::new().name("looks".to_owned());
        let threads = thread.spawn(looks).expect("a thread").join();
        // Its own, and that of the one connection.
        assert!(threads.expect("it looked") <= 3);
    }

    /// Devices that open or not, and what was asked of them.
    #[derive(Default)]
    struct Bench {
        device: InUse<()>,
        asked: Arc<Mutex<Vec<Option<String>>>>,
        alive: Alive,
        fails: bool,
    }

    impl Bench {
        fn tend(&mut self, there: &[&str], picked: &str, now: Instant) {
            let there: Vec<_> = there
                .iter()
                .map(|id| AudioDeviceEntry {
                    id: (*id).to_owned(),
                    label: String::new(),
                })
                .collect();
            let (asked, fails) = (Arc::clone(&self.asked), self.fails);
            let new = Alive::default();
            let alive = new.clone();
            let began = self.device.opening.is_none();
            self.device.tend(&there, picked, now, move |id| {
                asked.lock().push(id.map(str::to_owned));
                if fails {
                    return Err("busy".to_owned());
                }
                Ok(((), alive))
            });
            if began && self.device.opening.is_some() {
                self.alive = new;
                opened(&mut self.device, now);
            }
        }

        fn asked(&mut self) -> Vec<Option<String>> {
            std::mem::take(&mut *self.asked.lock())
        }
    }

    /// Waits until what is being opened is, or is not.
    fn opened(device: &mut InUse<()>, now: Instant) {
        while device.opening.is_some() {
            std::thread::sleep(Duration::from_millis(1));
            device.hear(now);
        }
    }

    #[test]
    fn a_system_that_does_not_answer_is_said_once_and_holds_up_nobody() {
        let (go, goes) = std::sync::mpsc::channel::<()>();
        let (mut device, now) = (InUse::default(), Instant::now());
        let begun = device.tend(&[], "", now, move |_| {
            let _ = goes.recv();
            Ok(((), Alive::default()))
        });
        assert_eq!(begun, None);
        let never = |_: Option<&str>| -> Opened<()> { unreachable!("one is being opened") };
        assert_eq!(device.tend(&[], "", at(now, 4_000), never), None);
        let said = device.tend(&[], "", at(now, 5_100), never);
        assert!(said.is_some_and(|said| said.is_err()));
        assert_eq!(device.tend(&[], "", at(now, 9_000), never), None, "once");
        go.send(()).expect("it waits");
        opened(&mut device, at(now, 9_100));
        assert!(device.open.is_some(), "it answers after all");
    }

    fn at(begun: Instant, ms: u64) -> Instant {
        begun + Duration::from_millis(ms)
    }

    #[test]
    fn a_picked_device_that_goes_is_left_and_taken_again_once_it_is_back() {
        let (mut bench, now) = (Bench::default(), Instant::now());
        bench.tend(&["a", "b"], "", now);
        assert_eq!(bench.asked(), [None], "the system's own");
        bench.alive.turn();
        bench.tend(&["a", "b"], "b", at(now, 10));
        assert_eq!(bench.asked(), [Some("b".to_owned())], "at once");
        bench.alive.turn();
        bench.tend(&["a"], "b", at(now, 500));
        assert_eq!(bench.asked(), [None], "it was pulled out");
        bench.alive.turn();
        bench.tend(&["a"], "b", at(now, 900));
        assert!(bench.asked().is_empty());
        bench.alive.turn();
        bench.tend(&["a", "b"], "b", at(now, 1300));
        assert_eq!(bench.asked(), [Some("b".to_owned())]);
    }

    #[test]
    fn a_device_that_is_lost_or_stands_still_is_opened_anew_but_not_all_the_time() {
        let (mut bench, now) = (Bench::default(), Instant::now());
        bench.tend(&[], "", now);
        for ms in (0..6000).step_by(100) {
            bench.alive.turn();
            bench.tend(&[], "", at(now, ms));
        }
        assert_eq!(bench.asked().len(), 1, "it works");
        bench.alive.lose();
        bench.tend(&[], "", at(now, 6000));
        assert_eq!(bench.asked().len(), 1, "it said that it is lost");
        for ms in (6100..8000).step_by(100) {
            bench.tend(&[], "", at(now, ms));
        }
        assert!(bench.asked().is_empty(), "it may take a while to begin");
        bench.tend(&[], "", at(now, 8100));
        assert_eq!(bench.asked().len(), 1, "it said nothing");
        bench.fails = true;
        for ms in (10_200..20_200).step_by(100) {
            bench.tend(&[], "", at(now, ms));
        }
        assert_eq!(bench.asked().len(), 10, "once a second");
        for ms in (20_200..60_200).step_by(100) {
            bench.tend(&[], "", at(now, ms));
        }
        assert_eq!(bench.asked().len(), 7, "after 1, 2, 4, and then every 8");
        bench.tend(&["a"], "", at(now, 60_200));
        assert_eq!(bench.asked().len(), 1, "another device is there");
    }

    #[test]
    fn a_device_is_lost_by_errors_that_go_on_and_not_by_one() {
        let alive = Alive::default();
        let is_lost = || alive.lost.load(Ordering::Relaxed);
        let mut says = alive.listener("sound output");
        says(ErrorKind::BackendError.into());
        std::thread::sleep(FAILS + Duration::from_millis(20));
        alive.turn();
        says(ErrorKind::BackendError.into());
        says(ErrorKind::Xrun.into());
        assert!(!is_lost(), "it played between them");
        std::thread::sleep(FAILS + Duration::from_millis(20));
        says(ErrorKind::BackendError.into());
        assert!(is_lost());

        let alive = Alive::default();
        alive.listener("sound output")(ErrorKind::DeviceNotAvailable.into());
        assert!(alive.lost.load(Ordering::Relaxed), "it is gone by its word");
    }

    #[test]
    fn a_device_that_runs_dry_over_and_over_is_opened_with_more_room() {
        let mut bench = Bench::default();
        let now = Instant::now();
        bench.tend(&[], "", now);
        bench.alive.turn();
        let runs_dry = |alive: &Alive, times: u32| {
            let mut says = alive.listener("sound output");
            (0..times).for_each(|_| says(ErrorKind::Xrun.into()));
        };
        runs_dry(&bench.alive, 2 * DRY.0);
        assert!(!bench.device.is_dry(), "there is no more to be had");

        let (mut device, alive) = (InUse::default(), Alive::of_depth(true));
        let first = alive.clone();
        device.tend(&[], "", now, move |_| Ok(((), first)));
        opened(&mut device, now);
        runs_dry(&alive, DRY.0 - 1);
        assert!(!device.is_dry(), "now and then is nothing");
        runs_dry(&alive, DRY.0);
        assert!(device.is_dry());
        device.tend(&[], "", at(now, 1100), |_| Ok(((), Alive::default())));
        assert!(device.is_dry(), "until the other is open");
        opened(&mut device, at(now, 1100));
        assert!(!device.is_dry());
    }
}
