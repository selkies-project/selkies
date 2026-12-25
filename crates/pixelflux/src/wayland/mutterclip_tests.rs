//! The clipboard worker against a stand-in for Mutter's remote-desktop session and the
//! clipboard manager behind it, in the order Mutter sends its signals, and [`MutterBus`] against a
//! session on a private bus.

use std::io::{BufRead, Read, Write};
use std::time::Instant;

use zbus::Type as _;
use zbus::wire::StructureBuilder;

use super::*;

/// Who owns the stand-in's selection, and what reading it gives.
#[derive(Clone)]
enum Owned {
    Nobody,
    Session(Vec<String>),
    Program(Vec<Entry>),
}

/// Where the pipe of a granted transfer goes: the program that pastes.
type Paster = mpsc::Sender<OwnedFd>;

struct DeskState {
    owned: Owned,
    enabled: bool,
    ended: bool,
    /// Mutter's copy of the selection.
    kept: Option<Entry>,
    events: VecDeque<Event>,
    serial: u32,
    asked: HashMap<u32, Paster>,
    calls: Vec<String>,
    /// A program that never writes what it is asked for.
    hung: bool,
    /// The session's worker is kept from its events and its work.
    stalled: bool,
    /// Write ends held open by such a program.
    held_open: Vec<OwnedFd>,
    /// The worker waits for an event with nothing left to do.
    idle: bool,
    /// The worker has returned.
    gone: bool,
    /// A program copies this as Mutter starts serving the next read, which then reads it.
    copied_on_read: Option<Vec<Entry>>,
    /// Mutter refuses `SetSelection` and leaves the selection as it was.
    refuses_select: bool,
    /// A change of this side's lands on the hub right after the worker found nothing more to do.
    clear_lands_when_quiet: bool,
}

/// Mutter's selection, its clipboard manager, and one session on them.
#[derive(Clone)]
struct Desk(Arc<Mutex<DeskState>>);

impl Desk {
    fn new() -> Self {
        Desk(Arc::new(Mutex::new(DeskState {
            owned: Owned::Nobody,
            enabled: false,
            ended: false,
            kept: None,
            events: VecDeque::new(),
            serial: 0,
            asked: HashMap::new(),
            calls: Vec::new(),
            hung: false,
            stalled: false,
            held_open: Vec::new(),
            idle: false,
            gone: false,
            copied_on_read: None,
            refuses_select: false,
            clear_lands_when_quiet: false,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, DeskState> {
        self.0.lock().unwrap()
    }

    /// Change the owner: the session hears of it, then the clipboard manager fetches its copy.
    fn own(&self, owned: Owned) {
        let mut d = self.lock();
        d.owned = owned.clone();
        let (mimes, own) = match &owned {
            Owned::Nobody => (Vec::new(), false),
            Owned::Session(m) => (m.clone(), true),
            Owned::Program(e) => (e.iter().map(|(m, _)| m.clone()).collect(), false),
        };
        if d.enabled {
            d.events.push_back(Event::Owner {
                mimes: mimes.clone(),
                own,
            });
        }
        match owned {
            Owned::Nobody => {
                if let Some(kept) = d.kept.clone() {
                    drop(d);
                    self.own(Owned::Program(vec![kept]));
                }
            }
            Owned::Session(_) => {
                d.kept = None;
                let Some(best) = kept_mime(&mimes).map(str::to_string) else {
                    return;
                };
                let pipe = ask(&mut d, &best);
                drop(d);
                let me = self.clone();
                std::thread::spawn(move || {
                    if let Ok(fd) = pipe.recv() {
                        let mut data = Vec::new();
                        let _ = std::fs::File::from(fd).read_to_end(&mut data);
                        me.lock().kept = Some((best, data));
                    }
                });
            }
            Owned::Program(e) => {
                d.kept = kept_mime(&mimes)
                    .and_then(|best| e.iter().find(|(m, _)| m == best))
                    .cloned();
            }
        }
    }

    /// A program of the desktop copies.
    fn copy(&self, entries: &[(&str, &[u8])]) {
        self.own(Owned::Program(owned(entries)));
    }

    /// A program pastes this session's selection as `mime`: the pipe it gets.
    fn paste(&self, mime: &str) -> mpsc::Receiver<OwnedFd> {
        ask(&mut self.lock(), mime)
    }

    /// What pasting gives a program: this session's data, or the owning program's.
    fn pasted(&self, mime: &str) -> Vec<u8> {
        let owned = self.lock().owned.clone();
        match owned {
            Owned::Nobody => Vec::new(),
            Owned::Program(e) => e
                .into_iter()
                .find(|(m, _)| m == mime)
                .map(|(_, d)| d)
                .unwrap_or_default(),
            Owned::Session(_) => {
                let mut data = Vec::new();
                let fd = self
                    .paste(mime)
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                std::fs::File::from(fd).read_to_end(&mut data).unwrap();
                data
            }
        }
    }

    /// The session ends, as the stop button ends it: its source goes after its signals did.
    fn end(&self) {
        {
            let mut d = self.lock();
            d.enabled = false;
            d.ended = true;
            d.events.push_back(Event::Ended);
        }
        if matches!(self.lock().owned, Owned::Session(_)) {
            self.own(Owned::Nobody);
        }
    }

    fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    /// Wait until Mutter's clipboard manager has fetched its copy of this session's selection, a
    /// paste like any other while it lasts.
    fn wait_kept(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.lock().kept.is_none() {
            assert!(Instant::now() < deadline, "the copy was never fetched");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait until the session has been called with `call`.
    fn wait_for_call(&self, call: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.calls().iter().any(|c| c == call) {
            assert!(
                Instant::now() < deadline,
                "never called {call}: {:?}",
                self.calls()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn ask(d: &mut DeskState, mime: &str) -> mpsc::Receiver<OwnedFd> {
    let (tx, rx) = mpsc::channel();
    d.serial += 1;
    let serial = d.serial;
    d.asked.insert(serial, tx);
    d.events.push_back(Event::Transfer {
        mime: mime.to_string(),
        serial,
    });
    rx
}

/// Mutter's session methods on the stand-in. Enabling the clipboard with no types announces the
/// current owner before any change that follows, as Mutter does, and a call on an ended session
/// queues its `Closed` ahead of the refusal.
impl Bus for Desk {
    fn enable(&mut self, mimes: &[String]) -> Result<(), String> {
        self.lock()
            .calls
            .push(format!("enable {}", mimes.join(",")));
        if mimes.is_empty() {
            let owned = self.lock().owned.clone();
            if let Owned::Program(e) = owned {
                self.lock().events.push_back(Event::Owner {
                    mimes: e.into_iter().map(|(m, _)| m).collect(),
                    own: false,
                });
            }
        } else {
            self.own(Owned::Session(mimes.to_vec()));
        }
        self.lock().enabled = true;
        Ok(())
    }

    fn select(&mut self, mimes: &[String]) -> Result<(), String> {
        {
            let mut d = self.lock();
            if d.ended {
                d.events.push_back(Event::Ended);
                return Err("no such session".into());
            }
            d.calls.push(format!("select {}", mimes.join(",")));
            if d.refuses_select {
                return Err("refused".into());
            }
            d.asked.clear();
        }
        if !mimes.is_empty() {
            self.own(Owned::Session(mimes.to_vec()));
        } else if matches!(self.lock().owned, Owned::Session(_)) {
            self.own(Owned::Nobody);
        }
        Ok(())
    }

    fn read(&mut self, mime: &str) -> Result<OwnedFd, String> {
        let copied = self.lock().copied_on_read.take();
        if let Some(entries) = copied {
            self.own(Owned::Program(entries));
        }
        let mut d = self.lock();
        d.calls.push(format!("read {mime}"));
        let Owned::Program(entries) = &d.owned else {
            return Err("Tried to read own selection".into());
        };
        let data = entries
            .iter()
            .find(|(m, _)| m == mime)
            .map(|(_, data)| data.clone())
            .unwrap_or_default();
        let (rd, wr) = std::io::pipe().unwrap();
        if d.hung {
            d.held_open.push(wr.into());
        } else {
            std::thread::spawn(move || {
                let mut wr = wr;
                let _ = wr.write_all(&data);
            });
        }
        Ok(rd.into())
    }

    fn transfer(&mut self, serial: u32) -> Result<OwnedFd, String> {
        let paster = self.lock().asked.remove(&serial).ok_or("no such request")?;
        let (rd, wr) = std::io::pipe().unwrap();
        let _ = paster.send(rd.into());
        Ok(wr.into())
    }

    fn finisher(&self, _serial: u32) -> Box<dyn FnOnce(bool) + Send> {
        Box::new(|_| {})
    }

    fn next(&mut self, hub: &Hub, link: &Arc<Link>, wait: bool) -> Option<Event> {
        loop {
            {
                let mut d = self.lock();
                if !d.stalled
                    && let Some(event) = d.events.pop_front()
                {
                    d.idle = false;
                    return Some(event);
                }
            }
            if !self.lock().stalled {
                if link.stopped() {
                    return Some(Event::Ended);
                }
                if hub.has_work(link) {
                    self.lock().idle = false;
                    return Some(Event::Work);
                }
                if !wait {
                    if std::mem::take(&mut self.lock().clear_lands_when_quiet) {
                        let mut s = hub.lock();
                        s.no += 1;
                        s.todo = Some((s.no, Todo::Clear));
                    }
                    return None;
                }
                self.lock().idle = true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn ready(&mut self) -> Option<Event> {
        self.lock().events.pop_front()
    }
}

fn owned(entries: &[(&str, &[u8])]) -> Vec<Entry> {
    entries
        .iter()
        .map(|(m, d)| ((*m).to_string(), d.to_vec()))
        .collect()
}

/// A hub whose watch records what it is told, and the sessions it has carried.
struct Rig {
    hub: Arc<Hub>,
    told: Arc<Mutex<Vec<Vec<String>>>>,
    desks: Mutex<Vec<(Desk, Arc<Link>)>>,
}

impl Rig {
    fn new() -> Self {
        let rig = Rig::with_hub(Arc::default());
        let told = rig.told.clone();
        rig.hub
            .watch(Arc::new(move |m: Vec<String>| told.lock().unwrap().push(m)));
        rig
    }

    /// A rig on `hub`, with no watch of its own.
    fn with_hub(hub: Arc<Hub>) -> Self {
        Rig {
            hub,
            told: Arc::default(),
            desks: Mutex::default(),
        }
    }

    fn session(&self, desk: &Desk) -> ClipboardLink {
        let link = Arc::new(Link::default());
        self.hub.link(&link);
        let (hub, worker, bus) = (self.hub.clone(), link.clone(), desk.clone());
        std::thread::spawn(move || {
            carry(&hub, &worker, bus.clone());
            bus.lock().gone = true;
        });
        self.desks
            .lock()
            .unwrap()
            .push((desk.clone(), link.clone()));
        self.settle();
        ClipboardLink {
            hub: self.hub.clone(),
            link,
        }
    }

    /// Wait until every session's worker has gone through everything there is: it waits for an
    /// event with none queued and nothing for it in the hub, or has returned. A check that
    /// something did not happen reads the state then. While nothing wants the clipboard a worker
    /// only waits for that, which shows nowhere, so a check that it did nothing then watches over
    /// a window instead.
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.quiet() {
            assert!(Instant::now() < deadline, "a worker never went quiet");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn quiet(&self) -> bool {
        let wanted = self.hub.lock().wanted;
        self.desks.lock().unwrap().iter().all(|(desk, link)| {
            let (gone, waiting) = {
                let d = desk.lock();
                (d.gone, d.idle && !d.stalled && d.events.is_empty())
            };
            gone || !wanted || (waiting && !self.hub.has_work(link))
        })
    }

    fn told(&self) -> Vec<Vec<String>> {
        self.settle();
        std::mem::take(&mut *self.told.lock().unwrap())
    }
}

const UTF8: &str = "text/plain;charset=utf-8";
const COPY: &[(&str, &[u8])] = &[(UTF8, b"ours"), ("text/html", b"<b>ours</b>")];
/// The type KeePassXC and KDE's tools mark a password with.
const HINT: &str = CLIPBOARD_SECRET_HINTS[0];
const SECRET: &[(&str, &[u8])] = &[(UTF8, b"hunter2"), (HINT, b"secret")];

#[test]
fn a_copy_in_the_desktop_is_reported_and_read() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    rig.told();
    desk.copy(&[(UTF8, "h\u{e9}llo \u{1f600}".as_bytes())]);
    assert_eq!(rig.told(), [[UTF8]]);
    assert_eq!(rig.hub.types().unwrap(), [UTF8]);
    assert_eq!(
        rig.hub.read(UTF8).unwrap().unwrap(),
        "h\u{e9}llo \u{1f600}".as_bytes()
    );
    assert_eq!(rig.hub.read("image/png").unwrap(), None);
}

#[test]
fn a_write_is_pasted_by_the_desktop_and_never_reported_back() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    rig.told();
    let large = vec![b'x'; 1 << 20];
    rig.hub
        .write(owned(&[("image/png", &large), (UTF8, b"two")]))
        .unwrap();
    rig.hub
        .write(owned(&[("image/png", &large), (UTF8, b"three")]))
        .unwrap();
    assert_eq!(desk.pasted("image/png"), large);
    assert_eq!(desk.pasted(UTF8), b"three");
    assert_eq!(desk.pasted("text/html"), b"", "a type never offered");
    assert!(rig.told().is_empty(), "an echo of this side's own writes");
}

/// Mutter refuses to read a session its own selection, which the typing route has to put back.
#[test]
fn this_sides_own_selection_reads_back_without_asking_mutter() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    rig.hub.write(owned(COPY)).unwrap();
    assert_eq!(rig.hub.types().unwrap(), [UTF8, "text/html"]);
    assert_eq!(rig.hub.read(UTF8).unwrap().unwrap(), b"ours");
    assert!(!desk.calls().iter().any(|c| c.starts_with("read")));
}

/// What this side offered goes with the session that offered it; the next session finds Mutter's
/// copy of it, which nobody copied, and reads it from Mutter.
#[test]
fn a_session_that_ends_takes_this_sides_selection_with_it() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let first = rig.session(&desk);
    rig.hub.write(owned(COPY)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.lock().kept.is_none() {
        assert!(Instant::now() < deadline, "Mutter never kept a copy");
        std::thread::sleep(Duration::from_millis(2));
    }
    desk.end();
    rig.settle();
    drop(first);
    rig.told();

    let next = Desk::new();
    let left = desk.lock().owned.clone();
    next.own(left);
    let _second = rig.session(&next);
    assert_eq!(rig.told(), [Vec::<String>::new()]);
    assert_eq!(rig.hub.types().unwrap(), [UTF8]);
    assert_eq!(rig.hub.read(UTF8).unwrap().unwrap(), b"ours");
    assert!(next.calls().iter().any(|c| c.starts_with("read")));
}

/// Mutter's copy of a password, which takes its place once the program that copied it quits, has
/// lost the mark that keeps it out of the page's sight, so it reads as nothing.
#[test]
fn a_secret_its_owner_took_back_stays_gone() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    desk.copy(SECRET);
    rig.told();
    desk.own(Owned::Nobody);
    assert_eq!(desk.pasted(UTF8), b"hunter2", "Mutter kept a copy");
    assert!(rig.told().iter().all(Vec::is_empty));
    assert!(rig.hub.types().unwrap().is_empty());
    assert_eq!(rig.hub.read(UTF8).unwrap(), None);
    desk.copy(&[(UTF8, b"theirs")]);
    assert_eq!(rig.told(), [[UTF8]], "what is copied next is told");
}

/// The same holds for a password the page wrote and then cleared: Mutter keeps a copy of this
/// side's selection too.
#[test]
fn a_secret_this_side_wrote_and_cleared_stays_gone() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    rig.hub.write(owned(SECRET)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.lock().kept.is_none() {
        assert!(Instant::now() < deadline, "Mutter never kept a copy");
        std::thread::sleep(Duration::from_millis(2));
    }
    rig.told();
    rig.hub.clear().unwrap();
    assert_eq!(desk.pasted(UTF8), b"hunter2", "Mutter kept a copy");
    assert!(rig.told().iter().all(Vec::is_empty));
    assert!(rig.hub.types().unwrap().is_empty());
    assert_eq!(rig.hub.read(UTF8).unwrap(), None);
}

/// A read gives the bytes of the selection whose types its caller was told, or nothing: the caller
/// decides from those types whether the bytes are a password, so another selection's bytes, read
/// in their place, could be one it takes for plain text. Here a password is copied over plain text
/// while the read is on its way: before the worker reported it, as Mutter serves the read, and
/// after the worker reported it but before the caller asked for the types again.
#[test]
fn a_read_never_gives_a_selection_its_caller_was_not_told_of() {
    let mut leaked = Vec::new();
    for when in ["unreported", "while served", "reported"] {
        let (rig, desk) = (Rig::new(), Desk::new());
        let _session = rig.session(&desk);
        desk.copy(&[(UTF8, b"plain")]);
        rig.told();
        let read = match when {
            "unreported" => {
                desk.lock().stalled = true;
                desk.copy(SECRET);
                let hub = rig.hub.clone();
                let reader = std::thread::spawn(move || {
                    assert_eq!(hub.types().unwrap(), [UTF8]);
                    hub.read(UTF8)
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while rig.hub.lock().read.is_none() {
                    assert!(Instant::now() < deadline, "the read never reached the hub");
                    std::thread::sleep(Duration::from_millis(1));
                }
                desk.lock().stalled = false;
                reader.join().unwrap()
            }
            "while served" => {
                assert_eq!(rig.hub.types().unwrap(), [UTF8]);
                desk.lock().copied_on_read = Some(owned(SECRET));
                rig.hub.read(UTF8)
            }
            _ => {
                assert_eq!(rig.hub.types().unwrap(), [UTF8]);
                desk.copy(SECRET);
                assert_eq!(rig.told(), [[UTF8, HINT]]);
                rig.hub.read(UTF8)
            }
        };
        if read.unwrap().as_deref() == Some(&b"hunter2"[..]) {
            leaked.push(when);
        }
    }
    assert!(
        leaked.is_empty(),
        "the password was read as plain text: {leaked:?}"
    );
}

/// Mutter's copy of a password stays hidden from the next session too: a page that reloads or
/// reconnects opens a new remote-desktop session, whose worker is told of Mutter's copy as the
/// owner it found, whether the password's program quit before the session before ended or after.
#[test]
fn a_secret_its_owner_took_back_stays_gone_in_the_next_session() {
    let mut shown = Vec::new();
    for quit in ["in the session", "between sessions"] {
        let (rig, desk) = (Rig::new(), Desk::new());
        let first = rig.session(&desk);
        desk.copy(SECRET);
        rig.told();
        if quit == "in the session" {
            desk.own(Owned::Nobody);
            rig.told();
        }
        desk.end();
        rig.settle();
        drop(first);
        let next = Desk::new();
        next.own(Owned::Program(owned(&[(UTF8, b"hunter2")])));
        let _second = rig.session(&next);
        rig.told();
        let types = rig.hub.types().unwrap();
        if !types.is_empty() || rig.hub.read(UTF8).unwrap().is_some() {
            shown.push((quit, types));
        }
    }
    assert!(
        shown.is_empty(),
        "Mutter's copy of the password is shown: {shown:?}"
    );
}

/// Clearing drops this side's selection alone: a program's selection, which Mutter keeps and
/// announces no change of, still reads as it was.
#[test]
fn a_clear_leaves_a_programs_selection_alone() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    desk.copy(&[(UTF8, b"theirs")]);
    rig.told();
    rig.hub.clear().unwrap();
    assert_eq!(desk.pasted(UTF8), b"theirs");
    assert_eq!(rig.hub.types().unwrap(), [UTF8]);
    assert_eq!(rig.hub.read(UTF8).unwrap().as_deref(), Some(&b"theirs"[..]));
}

/// A password whose program copied and quit while the session closed: the signals came before
/// the close and were taken in after it, so the next session still knows the copy for what it may
/// be.
#[test]
fn a_secret_that_went_as_the_session_closed_stays_gone_in_the_next() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let first = rig.session(&desk);
    rig.told();
    desk.lock().stalled = true;
    desk.copy(SECRET);
    desk.own(Owned::Nobody);
    drop(first);
    desk.lock().stalled = false;
    rig.settle();
    let next = Desk::new();
    next.own(Owned::Program(owned(&[(UTF8, b"hunter2")])));
    let _second = rig.session(&next);
    rig.told();
    let types = rig.hub.types().unwrap();
    let read = rig.hub.read(UTF8).unwrap();
    assert!(
        types.is_empty() && read.is_none(),
        "Mutter's copy of the password is shown: {types:?}, {read:?}"
    );
}

/// A change of owner the worker took up while a change of this side's waited is reported once
/// that change is made, rather than dropped: the types the watch last heard of would stand over
/// what may be Mutter's copy of a password.
#[test]
fn a_change_of_owner_beside_a_clear_is_still_reported() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    desk.copy(&[(UTF8, b"plain")]);
    rig.told();
    desk.lock().stalled = true;
    desk.copy(SECRET);
    desk.own(Owned::Nobody);
    desk.lock().clear_lands_when_quiet = true;
    desk.lock().stalled = false;
    rig.settle();
    let types = rig.hub.types().unwrap();
    let read = rig.hub.read(UTF8).unwrap();
    assert!(
        types.is_empty() && read.is_none(),
        "Mutter's copy of the password is shown: {types:?}, {read:?}"
    );
}

/// A reader told the desktop's types reads nothing of a selection this side wrote after: it
/// judged a plain text, and this side's may be a password.
#[test]
fn a_read_never_gives_this_sides_selection_to_a_caller_told_of_another() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    desk.copy(&[(UTF8, b"plain")]);
    rig.told();
    assert_eq!(rig.hub.types().unwrap(), [UTF8]);
    rig.hub.write(owned(SECRET)).unwrap();
    assert_eq!(rig.hub.read(UTF8).unwrap(), None);
    assert_eq!(rig.hub.types().unwrap(), [UTF8, HINT]);
    assert_eq!(
        rig.hub.read(UTF8).unwrap().as_deref(),
        Some(&b"hunter2"[..])
    );
}

/// What the desktop held before the session opened is for the watch to compare, not a copy,
/// whether this side held something in a session before or not.
#[test]
fn a_selection_older_than_the_session_is_looked_at() {
    for before in [false, true] {
        let (rig, desk) = (Rig::new(), Desk::new());
        if before {
            let first = rig.session(&desk);
            rig.hub.write(owned(COPY)).unwrap();
            desk.end();
            rig.settle();
            drop(first);
        }
        let next = Desk::new();
        next.copy(&[(UTF8, b"theirs"), ("text/plain", b"theirs")]);
        rig.told();
        let _session = rig.session(&next);
        assert_eq!(rig.told(), [Vec::<String>::new()], "before {before}");
        assert_eq!(rig.hub.types().unwrap(), [UTF8, "text/plain"]);
        assert_eq!(rig.hub.read(UTF8).unwrap().unwrap(), b"theirs");
    }
}

#[test]
fn a_write_without_a_session_waits_for_the_next_one() {
    let (rig, desk) = (Rig::new(), Desk::new());
    desk.copy(&[(UTF8, b"older")]);
    rig.hub.write(owned(&[(UTF8, b"old")])).unwrap();
    rig.hub.write(owned(COPY)).unwrap();
    assert_eq!(rig.hub.types().unwrap(), [UTF8, "text/html"]);
    assert_eq!(rig.hub.read(UTF8).unwrap().unwrap(), b"ours");
    let _session = rig.session(&desk);
    rig.settle();
    assert_eq!(desk.calls(), [format!("enable {UTF8},text/html")]);
    assert_eq!(desk.pasted(UTF8), b"ours");
    assert!(rig.told().is_empty());
}

/// A change the session ends under is neither lost nor reported as failed.
#[test]
fn a_write_the_session_ends_under_goes_to_the_next() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _first = rig.session(&desk);
    {
        let mut d = desk.lock();
        d.ended = true;
        d.enabled = false;
    }
    rig.hub.write(owned(COPY)).unwrap();
    let next = Desk::new();
    let _second = rig.session(&next);
    assert_eq!(next.pasted(UTF8), b"ours");
}

/// A write the worker did not get to in time failed for its caller, so it never happens, and the
/// clipboard stays what it was, or what the desktop made it meanwhile.
#[test]
fn a_write_that_timed_out_is_withdrawn() {
    for meanwhile in [false, true] {
        let (rig, desk) = (Rig::new(), Desk::new());
        let _session = rig.session(&desk);
        desk.copy(&[(UTF8, b"theirs")]);
        rig.told();
        desk.lock().stalled = true;
        assert!(rig.hub.write(owned(COPY)).is_err());
        if meanwhile {
            desk.copy(&[(UTF8, b"newer")]);
        }
        desk.lock().stalled = false;
        rig.settle();
        let want: &[u8] = if meanwhile { b"newer" } else { b"theirs" };
        assert_eq!(desk.pasted(UTF8), want);
        assert_eq!(rig.hub.types().unwrap(), [UTF8]);
        assert_eq!(rig.hub.read(UTF8).unwrap().unwrap(), want);
        rig.hub.write(owned(COPY)).unwrap();
        assert_eq!(desk.pasted(UTF8), b"ours", "the next write is made");
    }
}

/// A server whose policy moves no clipboard watches, reads, and writes nothing, so the session's
/// clipboard stays off; the first of those turns it on.
#[test]
fn a_clipboard_nothing_used_is_never_enabled() {
    let (rig, desk) = (Rig::with_hub(Arc::default()), Desk::new());
    let _session = rig.session(&desk);
    rig.hub.clear().unwrap();
    desk.copy(&[(UTF8, b"theirs")]);
    let window = Instant::now() + Duration::from_millis(300);
    while Instant::now() < window {
        assert!(desk.calls().is_empty(), "{:?}", desk.calls());
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.hub.types().unwrap(), Vec::<String>::new());
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.calls() != ["enable "] {
        assert!(Instant::now() < deadline, "{:?}", desk.calls());
        std::thread::sleep(Duration::from_millis(2));
    }
    rig.settle();
    assert_eq!(rig.hub.types().unwrap(), [UTF8]);
}

/// Programs that ask for the clipboard and never take it hold neither the worker nor, past a
/// number of them, any more memory.
#[test]
fn hung_pasters_hold_up_nothing_and_are_bounded() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    let large = vec![b'x'; 4 << 20];
    rig.hub
        .write(owned(&[("image/x-own", &large), (UTF8, b"small")]))
        .unwrap();
    desk.wait_kept();
    let mut hung: Vec<OwnedFd> = (0..PASTES_MAX - 1)
        .map(|_| desk.paste("image/x-own").recv().unwrap())
        .collect();
    rig.settle();
    assert_eq!(desk.pasted(UTF8), b"small", "served beside the hung ones");
    rig.settle();
    hung.push(desk.paste("image/x-own").recv().unwrap());
    rig.settle();
    assert_eq!(desk.pasted(UTF8), b"", "one too many gets nothing at once");
    let start = Instant::now();
    rig.hub.write(owned(&[(UTF8, b"next")])).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// A program that owns the clipboard and never answers costs its reader a bounded wait, and the
/// clipboard still changes meanwhile.
#[test]
fn a_hung_owner_fails_its_reader_alone() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    desk.lock().hung = true;
    desk.copy(&[(UTF8, b"never")]);
    rig.settle();
    let hub = rig.hub.clone();
    let start = Instant::now();
    let reader = std::thread::spawn(move || {
        hub.types()?;
        hub.read(UTF8)
    });
    desk.wait_for_call(&format!("read {UTF8}"));
    rig.hub.write(owned(COPY)).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(reader.join().unwrap().is_err());
    assert!(start.elapsed() < IO_TIMEOUT + Duration::from_secs(2));
}

#[test]
fn a_refused_clipboard_fails_until_another_session_opens() {
    let rig = Rig::new();
    let link = Arc::new(Link::default());
    rig.hub.link(&link);
    rig.hub.refuse(&link, "no".into());
    assert!(rig.hub.write(owned(COPY)).is_err());
    assert!(rig.hub.types().is_err());
    let desk = Desk::new();
    let _session = rig.session(&desk);
    rig.hub.write(owned(COPY)).unwrap();
    assert_eq!(desk.pasted(UTF8), b"ours");
}

/// A write Mutter refuses is not made: a paste of the selection this side held before never gets
/// its bytes, and neither does a read, as its caller was told it failed.
#[test]
fn a_refused_write_is_neither_pasted_nor_read_back() {
    let (rig, desk) = (Rig::new(), Desk::new());
    let _session = rig.session(&desk);
    rig.hub.write(owned(COPY)).unwrap();
    desk.lock().refuses_select = true;
    assert!(rig.hub.write(owned(&[(UTF8, b"refused")])).is_err());
    assert_ne!(desk.pasted(UTF8), b"refused");
    assert_ne!(
        rig.hub.read(UTF8).unwrap().as_deref(),
        Some(&b"refused"[..])
    );

    let rig = Rig::new();
    let link = Arc::new(Link::default());
    rig.hub.link(&link);
    rig.hub.refuse(&link, "no".into());
    assert!(rig.hub.write(owned(COPY)).is_err());
    assert!(
        !matches!(rig.hub.read(UTF8), Ok(Some(_))),
        "a write to a clipboard Mutter refused reads back"
    );
}

/// Mutter documents `mime-types` as an array of strings and sends a structure holding one.
#[test]
fn both_shapes_of_mutters_mime_list_are_read() {
    let list = Variant::from(vec![UTF8, "image/png"]);
    let wrapped = Variant::Structure(
        StructureBuilder::new()
            .append_field(list.try_clone().unwrap())
            .build()
            .unwrap(),
    );
    assert_eq!(wrapped.value_signature().to_string(), "(as)");
    assert_eq!(<Vec<&str>>::SIGNATURE.to_string(), "as");
    for (types, own) in [(list, true), (wrapped, false)] {
        let options = HashMap::from([
            (
                "mime-types".to_string(),
                OwnedVariant::try_from(types).unwrap(),
            ),
            ("session-is-owner".to_string(), OwnedVariant::from(own)),
        ]);
        let Event::Owner { mimes, own: said } = owner_event(&options) else {
            panic!("not a change of owner");
        };
        assert_eq!(
            (mimes.as_slice(), said),
            ([UTF8, "image/png"].map(String::from).as_slice(), own)
        );
    }
    assert!(matches!(
        owner_event(&HashMap::new()),
        Event::Owner { mimes, own: false } if mimes.is_empty()
    ));
}

/// Mutter ends a transfer by closing its pipe after 15 s, which reads like the end of the data:
/// one that trickles has to fail before that.
#[test]
fn a_trickling_source_fails_at_the_total_limit() {
    let (rd, mut wr) = std::io::pipe().unwrap();
    std::thread::spawn(move || {
        for _ in 0..100 {
            if wr.write_all(b"x").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let start = Instant::now();
    let read = read_fd_within(
        &rd.into(),
        Duration::from_millis(200),
        Duration::from_millis(300),
        READ_CAP_MAX,
    );
    assert!(read.is_err());
    assert!(start.elapsed() < Duration::from_millis(900));
}

/// The host is named by a path or by a name under `XDG_RUNTIME_DIR`, and a caller may spell it the
/// other way: either spelling of one socket is that socket, and another is not.
#[test]
fn a_socket_is_the_host_by_either_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-host");
    let other = dir.path().join("wayland-other");
    let _host = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let _other = std::os::unix::net::UnixListener::bind(&other).unwrap();
    let path = socket.to_str().unwrap();
    let roundabout = dir.path().join(".").join("wayland-host");
    let roundabout = roundabout.to_str().unwrap();
    let slot = HostSlot::default();
    assert!(slot.hub_for(path).is_err(), "no host is connected");
    slot.set(Some(HostClipboard::new(path, Some(Arc::default()))));
    assert!(slot.hub_for(path).unwrap().is_some());
    assert!(slot.hub_for(roundabout).unwrap().is_some());
    assert!(slot.hub_for(other.to_str().unwrap()).unwrap().is_none());
    slot.set(Some(HostClipboard::new(roundabout, None)));
    assert!(slot.hub_for(path).unwrap().is_none(), "a host without one");
    slot.set(None);
    assert!(slot.hub_for(path).is_err());
}

/// A host that goes and comes back on its socket, as a restarted GNOME Shell does, gets a new hub:
/// the watch armed on the one before still hears of its copies, since the server's watch stays
/// armed while the socket answers.
#[test]
fn a_host_that_comes_back_keeps_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-host");
    let _host = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let path = socket.to_str().unwrap();
    let slot = HostSlot::default();
    let before = Rig::new();
    slot.set(Some(HostClipboard::new(path, Some(before.hub.clone()))));
    slot.set(None);
    let after = Rig {
        told: before.told,
        ..Rig::with_hub(Arc::default())
    };
    slot.set(Some(HostClipboard::new(path, Some(after.hub.clone()))));
    let desk = Desk::new();
    let _session = after.session(&desk);
    after.told();
    desk.copy(&[(UTF8, b"after the restart")]);
    assert_eq!(after.told(), [[UTF8]]);
}

/// A host that comes back once without the clipboard methods, or once on another socket, leaves
/// the watch for the one after it on the socket that does carry the clipboard.
#[test]
fn a_host_that_comes_back_without_a_clipboard_keeps_the_watch_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-host");
    let other = dir.path().join("wayland-other");
    let _host = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let _other = std::os::unix::net::UnixListener::bind(&other).unwrap();
    let path = socket.to_str().unwrap();
    for between in [
        HostClipboard::new(path, None),
        HostClipboard::new(other.to_str().unwrap(), Some(Arc::default())),
    ] {
        let slot = HostSlot::default();
        let before = Rig::new();
        slot.set(Some(HostClipboard::new(path, Some(before.hub.clone()))));
        slot.set(None);
        slot.set(Some(between));
        slot.set(None);
        let after = Rig {
            told: before.told,
            ..Rig::with_hub(Arc::default())
        };
        slot.set(Some(HostClipboard::new(path, Some(after.hub.clone()))));
        let desk = Desk::new();
        let _session = after.session(&desk);
        after.told();
        desk.copy(&[(UTF8, b"after the restart")]);
        assert_eq!(after.told(), [[UTF8]]);
    }
}

/// A session bus of the test's own, ended with it.
struct PrivateBus {
    daemon: std::process::Child,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs");
        let mut address = String::new();
        std::io::BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .expect("it says its address");
        PrivateBus {
            daemon,
            address: address.trim().to_string(),
        }
    }

    fn connect(&self) -> zbus::Connection {
        zbus::block_on(zbus::connection::Builder::address(self.address.as_str()).build())
            .expect("a connection to the private bus")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

const SESSION_PATH: &str = "/org/gnome/Mutter/RemoteDesktop/Session/1";
const SESSION_IFACE: &str = "org.gnome.Mutter.RemoteDesktop.Session";
/// More changes of owner ahead of one reply than a zbus connection queues for a stream (64).
const BURST: usize = 100;

/// A remote-desktop session that announces `burst` changes of owner before it answers
/// `SetSelection`, as a program copying in a loop has Mutter do, and answers every other call.
/// `calls` is made before anything calls the session: a connection hands a message only to the
/// streams that exist as it arrives.
fn burst_before_replies(
    server: &zbus::Connection,
    mut calls: zbus::MessageStream,
    asked: mpsc::Sender<()>,
    burst: usize,
) {
    let options = HashMap::from([("mime-types", Variant::from(vec![UTF8]))]);
    while let Some(Ok(call)) = zbus::block_on(std::future::poll_fn(|cx| {
        Pin::new(&mut calls).poll_next(cx)
    })) {
        let header = call.header();
        if header.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        if header.member().is_some_and(|m| m == "SetSelection") {
            let _ = asked.send(());
            for _ in 0..burst {
                let _ = zbus::block_on(server.emit_signal(
                    None::<&str>,
                    SESSION_PATH,
                    SESSION_IFACE,
                    "SelectionOwnerChanged",
                    &(&options,),
                ));
            }
        }
        let _ = zbus::block_on(server.reply(&header, &()));
    }
}

/// The worker's calls share the session's connection with the input calls, and Mutter may send
/// more signals ahead of a reply than that connection queues: the worker reads them while it
/// waits, so neither its call nor an input call beside it stalls.
#[test]
fn a_burst_of_signals_stalls_no_call_on_the_session() {
    let bus = PrivateBus::start();
    let (server, client) = (bus.connect(), bus.connect());
    let name = server.unique_name().unwrap().to_string();
    let calls = zbus::MessageStream::from(&server);
    let (asked, selecting) = mpsc::channel();
    std::thread::spawn(move || burst_before_replies(&server, calls, asked, BURST));
    let remote = zbus::block_on(Proxy::new(&client, name, SESSION_PATH, SESSION_IFACE)).unwrap();
    let input = remote.clone();
    let mut mutter = MutterBus::new(remote).unwrap();
    let (selected, select) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = mutter.select(&[UTF8.to_string()]);
        let mut owners = 0;
        while let Some(event) = mutter.ready() {
            owners += usize::from(matches!(event, Event::Owner { .. }));
        }
        let _ = selected.send((outcome, owners));
    });
    selecting
        .recv_timeout(Duration::from_secs(5))
        .expect("the session is asked to take the selection");
    let (typed, typing) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = zbus::block_on(input.call_method("NotifyKeyboardKeysym", &(0x61u32, true)));
        let _ = typed.send(outcome.map(drop).map_err(|e| e.to_string()));
    });
    let (outcome, owners) = select
        .recv_timeout(Duration::from_secs(5))
        .expect("SetSelection returns");
    outcome.unwrap();
    assert_eq!(owners, BURST, "every change of owner is taken in");
    typing
        .recv_timeout(Duration::from_secs(5))
        .expect("the input call beside it returns")
        .unwrap();
}

/// Changes of owner past what the worker holds while it waits for one reply take no more room:
/// a program copying in a loop has Mutter announce them as fast as it can.
#[test]
fn a_flood_of_owner_changes_takes_bounded_room() {
    let bus = PrivateBus::start();
    let (server, client) = (bus.connect(), bus.connect());
    let name = server.unique_name().unwrap().to_string();
    let calls = zbus::MessageStream::from(&server);
    let (asked, _selecting) = mpsc::channel();
    std::thread::spawn(move || burst_before_replies(&server, calls, asked, 2 * SIGNALS_MAX));
    let remote = zbus::block_on(Proxy::new(&client, name, SESSION_PATH, SESSION_IFACE)).unwrap();
    let mut mutter = MutterBus::new(remote).unwrap();
    mutter.select(&[UTF8.to_string()]).unwrap();
    assert!(
        mutter.signals.queue.len() <= SIGNALS_MAX + 1,
        "{} held",
        mutter.signals.queue.len()
    );
}

/// Where changes of owner were dropped, the selection reads as nothing until the next change, and
/// a next offering a single type Mutter keeps a copy under, after an owner went, reads as nothing
/// too: the password whose copy it may be went in the gap.
#[test]
fn a_gap_in_the_changes_of_owner_hides_what_may_be_a_password() {
    let mimes = |m: &[&str]| m.iter().map(|m| (*m).to_string()).collect::<Vec<_>>();
    let mut owner = Owner::default();
    owner.changed(mimes(&[UTF8, HINT]), false);
    owner.lost();
    assert!(owner.mimes.is_empty());
    owner.changed(Vec::new(), false);
    owner.changed(mimes(&[UTF8]), false);
    assert!(
        owner.mimes.is_empty(),
        "what may be Mutter's copy of a password"
    );
    owner.changed(mimes(&[UTF8, "text/plain"]), false);
    assert_eq!(
        owner.mimes,
        mimes(&[UTF8, "text/plain"]),
        "the next copy is seen"
    );
}

/// A remote-desktop session that answers every call but `SetSelection`, which it never answers.
fn silent_on_select(server: &zbus::Connection, mut calls: zbus::MessageStream) {
    while let Some(Ok(call)) = zbus::block_on(std::future::poll_fn(|cx| {
        Pin::new(&mut calls).poll_next(cx)
    })) {
        let header = call.header();
        if header.message_type() == zbus::message::Type::MethodCall
            && header.member().is_some_and(|m| m != "SetSelection")
        {
            let _ = zbus::block_on(server.reply(&header, &()));
        }
    }
}

/// A call Mutter never answers fails in bounded time, and the worker's next call still goes out,
/// so one lost reply does not hold the clipboard up for the rest of the session.
#[test]
fn an_unanswered_call_fails_in_bounded_time() {
    let bus = PrivateBus::start();
    let (server, client) = (bus.connect(), bus.connect());
    let name = server.unique_name().unwrap().to_string();
    let calls = zbus::MessageStream::from(&server);
    std::thread::spawn(move || silent_on_select(&server, calls));
    let remote = zbus::block_on(Proxy::new(&client, name, SESSION_PATH, SESSION_IFACE)).unwrap();
    let mut mutter = MutterBus::new(remote).unwrap();
    let (done, outcome) = mpsc::channel();
    std::thread::spawn(move || {
        let selected = mutter.select(&[UTF8.to_string()]);
        let _ = done.send((selected, mutter.enable(&[])));
    });
    let (selected, enabled) = outcome
        .recv_timeout(IO_TIMEOUT + Duration::from_secs(5))
        .expect("the unanswered call returns");
    assert!(selected.is_err());
    enabled.unwrap();
}
