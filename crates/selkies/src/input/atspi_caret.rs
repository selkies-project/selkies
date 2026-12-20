/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The focused text field's caret on an X11 session, read off the accessibility bus
//! (`--atspi-caret`).
//!
//! An X11 application tells only its input method where its caret is, and Selkies is none.
//! AT-SPI tells anyone who listens: a toolkit that takes part emits `object:text-caret-moved` as
//! a field's caret moves and `object:state-changed:focused` as a field takes or loses the
//! focus, and answers `GetCharacterExtents` in root-window pixels, which on X11 are the
//! union-layout pixels pointer motion is injected in. [`watch`] listens for those and hands
//! each change to the input handler, which tells the pages as it tells them the Wayland
//! compositor's caret (`caret_message`).
//!
//! Who takes part: GTK 3 wherever the session runs an accessibility bus; Qt once
//! `org.a11y.Status.IsEnabled` is true, which [`watch`] sets where it reaches the session bus
//! (`pelorus::atspi::enable`); Chromium only when started with `--force-renderer-accessibility`
//! on such a session. GTK 4 reports its caret moves but answers no character's box, so its
//! fields are not followed. One that says nothing as it takes the focus (xterm, Chromium
//! started without the switch) cannot be followed either, so the caret is withdrawn whenever
//! the field that reported it loses the focus or its window is deactivated, and the page goes
//! back to the last click.
//!
//! A Chromium `contenteditable` editor keeps the focus on its editable root and reports its
//! caret moves from the paragraph the caret is in, which never takes the focus. A caret move
//! from another object of the focused field's application is followed once a walk up its
//! `Parent` reaches the field within [`ANCESTRY`] levels, as screen readers do, and its source
//! is asked where the caret is; the last source so confirmed is kept until the focus moves, so
//! the walk runs once per paragraph rather than once per keystroke.
//!
//! The bus is the one applications find: the `AT_SPI_BUS` property of the root window, which
//! the bus launcher sets, before the one the session bus hands out. The registry is told of
//! three events alone, since a toolkit emits only what someone listens for, and a burst of
//! them is drained before the one query for where the caret ended. A window moved under a
//! still caret emits nothing, so the caret follows it on its next move.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use log::{debug, info};
use pixelflux::sink::TextCaret;
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, Message, MessageStream, Structure, Variant};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const REGISTRY_PATH: &str = "/org/a11y/atspi/registry";
const EVENT_OBJECT: &str = "org.a11y.atspi.Event.Object";
const EVENT_WINDOW: &str = "org.a11y.atspi.Event.Window";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const TEXT: &str = "org.a11y.atspi.Text";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";

/// The events the registry is told this listener wants, so the toolkits emit them.
const EVENTS: &[&str] = &[
    "object:text-caret-moved",
    "object:state-changed:focused",
    "window:deactivate",
];

/// `ATSPI_STATE_FOCUSED`, a bit of the first word `GetState` answers.
const STATE_FOCUSED: u32 = 12;

/// `ATSPI_COORD_TYPE_SCREEN`: root-window pixels on X11.
const COORD_SCREEN: u32 = 0;

/// How long one call to an application may take; one that hangs costs its caret, never the
/// listener.
const CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// How many parents up from a caret move's source the focused field is looked for: Chromium's
/// paragraph is a child of the editable root that holds the focus.
const ANCESTRY: usize = 4;

/// How long after a bus that was not there, or went away, it is looked for again.
const RETRY: Duration = Duration::from_secs(5);

/// How many events wait to be read: a full queue holds up the replies behind it too.
const QUEUE: usize = 4096;

/// One object on the bus: the connection that owns it and its path there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Object {
    owner: String,
    path: String,
}

/// What one signal says, as far as the caret goes.
#[derive(Debug, PartialEq, Eq)]
enum Event {
    /// A field's caret moved to this character offset.
    Caret(Object, i32),
    /// An object took (true) or lost the focus.
    Focus(Object, bool),
    /// A window of this application lost the activation.
    Deactivate(Object),
    /// A connection left the bus.
    Gone(String),
}

/// The focused field as the events tell it, and whether its caret needs asking for again.
#[derive(Default)]
struct Tracker {
    focus: Option<Object>,
    /// The descendant of the focused field its caret moves were last confirmed to come from;
    /// None while the field reports its own.
    source: Option<Object>,
    /// The caret's offset in the source, else in the focused field, where an event said it;
    /// asked for otherwise.
    offset: Option<i32>,
    /// A caret move from another object of the focused field's application, which counts once
    /// a walk up its parents reaches the field.
    unconfirmed: Option<(Object, i32)>,
    /// An object whose caret moved while no focus was known: it, or the ancestor it reports
    /// for, takes the focus where its state says it is focused, since the listener can start
    /// after the focus last moved.
    candidate: Option<(Object, i32)>,
    dirty: bool,
}

impl Tracker {
    fn apply(&mut self, event: Event) {
        match event {
            Event::Caret(object, offset) => match &self.focus {
                Some(focus) if *focus == object => self.moved(None, offset),
                Some(_) if self.source.as_ref() == Some(&object) => {
                    self.moved(Some(object), offset)
                }
                Some(focus) if focus.owner == object.owner => {
                    self.unconfirmed = Some((object, offset));
                }
                Some(_) => {}
                None => self.candidate = Some((object, offset)),
            },
            Event::Focus(object, true) => {
                self.focus = Some(object);
                self.source = None;
                self.offset = None;
                self.unconfirmed = None;
                self.candidate = None;
                self.dirty = true;
            }
            Event::Focus(object, false) => {
                if self.focus.as_ref() == Some(&object) {
                    self.clear();
                }
            }
            // A deactivation comes from the window, not the field, and another application's
            // field can take the focus before it arrives.
            Event::Deactivate(window) => {
                if self.focus.as_ref().is_some_and(|f| f.owner == window.owner) {
                    self.clear();
                }
            }
            Event::Gone(owner) => {
                if self.focus.as_ref().is_some_and(|f| f.owner == owner) {
                    self.clear();
                }
                if self
                    .candidate
                    .as_ref()
                    .is_some_and(|(c, _)| c.owner == owner)
                {
                    self.candidate = None;
                }
            }
        }
    }

    /// The focused field's caret moved to `offset` in `source`, the field itself where None.
    fn moved(&mut self, source: Option<Object>, offset: i32) {
        self.source = source;
        self.offset = Some(offset);
        self.unconfirmed = None;
        self.dirty = true;
    }

    fn clear(&mut self) {
        self.focus = None;
        self.source = None;
        self.offset = None;
        self.unconfirmed = None;
        self.dirty = true;
    }
}

/// Read what a signal says: the AT-SPI event signals carry `(kind, detail1, detail2, any_data,
/// ...)`, the last fields differing between versions.
fn parse(message: &Message) -> Option<Event> {
    let header = message.header();
    let member = header.member()?.as_str().to_owned();
    let interface = header.interface()?.as_str().to_owned();
    let body = message.body();
    if interface == DBUS {
        let (name, _old, new): (String, String, String) = body.deserialize().ok()?;
        return (new.is_empty() && name.starts_with(':')).then_some(Event::Gone(name));
    }
    let object = Object {
        owner: header.sender()?.as_str().to_owned(),
        path: header.path()?.as_str().to_owned(),
    };
    let fields: Structure<'_> = body.deserialize().ok()?;
    let fields = fields.fields();
    let kind = match fields.first()? {
        Variant::Str(s) => s.as_str(),
        _ => return None,
    };
    let detail1 = match fields.get(1)? {
        Variant::I32(v) => *v,
        _ => return None,
    };
    match (interface.as_str(), member.as_str()) {
        (EVENT_OBJECT, "TextCaretMoved") => Some(Event::Caret(object, detail1)),
        (EVENT_OBJECT, "StateChanged") if kind == "focused" => {
            Some(Event::Focus(object, detail1 != 0))
        }
        (EVENT_WINDOW, "Deactivate") => Some(Event::Deactivate(object)),
        _ => None,
    }
}

/// Listen on the session's accessibility bus for as long as the server runs, calling `report`
/// with each change of the focused field's caret, in root-window pixels, and None once no
/// field reports one. `session_bus` names the session bus where the server knows it, read
/// again on each attempt, since the window manager starts one after the input handler.
/// Returns at once; the listening runs on a thread of its own, which reads each event where
/// it arrives rather than waking a task of the runtime for it.
pub fn watch(
    display: Option<String>,
    session_bus: impl Fn() -> Option<String> + Send + 'static,
    report: Arc<dyn Fn(Option<TextCaret>) + Send + Sync>,
) {
    let spawned = std::thread::Builder::new()
        .name("atspi-caret".into())
        .spawn(move || {
            let mut missing_logged = false;
            // What the pages were told last, kept across buses so a bus that keeps failing
            // withdraws the caret once.
            let mut told: Option<Option<TextCaret>> = None;
            let mut tell = |caret: Option<TextCaret>| {
                if told != Some(caret) {
                    told = Some(caret);
                    report(caret);
                }
            };
            loop {
                match bus_address(display.as_deref(), session_bus().as_deref()) {
                    Some(address) => {
                        missing_logged = false;
                        match zbus::block_on(listen(&address, &mut tell)) {
                            Ok(()) => debug!(target: "input", "The accessibility bus closed"),
                            Err(e) => debug!(target: "input", "The accessibility bus failed: {e}"),
                        }
                        tell(None);
                    }
                    None if !missing_logged => {
                        info!(target: "input", "No accessibility bus yet; the text caret of X11 applications follows once one runs");
                        missing_logged = true;
                    }
                    None => {}
                }
                std::thread::sleep(RETRY);
            }
        });
    if let Err(e) = spawned {
        info!(target: "input", "The text caret of X11 applications is not followed: {e}");
    }
}

/// The accessibility bus applications find: the root window's `AT_SPI_BUS`, else the one the
/// session bus hands out. Asking the session bus also turns accessibility on, which Qt and
/// Gecko follow, and starts the bus where none runs yet.
fn bus_address(display: Option<&str>, session_bus: Option<&str>) -> Option<String> {
    let handed = session_bus.and_then(|bus| pelorus::atspi::enable(Some(bus)).ok());
    root_bus_address(display).or(handed)
}

/// The `AT_SPI_BUS` property of the X display's root window.
fn root_bus_address(display: Option<&str>) -> Option<String> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    let (conn, screen) = x11rb::connect(display).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let atom = conn
        .intern_atom(true, b"AT_SPI_BUS")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == u32::from(AtomEnum::NONE) {
        return None;
    }
    let reply = conn
        .get_property(false, root, atom, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    String::from_utf8(reply.value)
        .ok()
        .filter(|address| !address.is_empty())
}

/// Follow the caret on the bus at `address` until the bus goes away.
async fn listen(address: &str, tell: &mut impl FnMut(Option<TextCaret>)) -> zbus::Result<()> {
    let conn = zbus::connection::Builder::address(address)
        .method_timeout(CALL_TIMEOUT)
        .build()
        .await?;
    // Every signal on one stream, so a window's deactivation and the focus a field of the same
    // application takes next keep their order: only the events registered below are emitted,
    // and toolkits keep their objects under paths of their own (GTK 4 under its application's).
    let signals = MatchRule::builder().msg_type(MessageType::Signal).build()?;
    let mut events =
        MessageStream::for_match_rule(signals, &conn, NonZeroUsize::new(QUEUE)).await?;
    for event in EVENTS {
        conn.call_method(
            Some(REGISTRY),
            REGISTRY_PATH,
            Some(REGISTRY),
            "RegisterEvent",
            &(*event,),
        )
        .await?;
    }
    info!(target: "input", "Following the text caret of X11 applications on the accessibility bus");
    let mut tracker = Tracker::default();
    while let Some(message) = events.next().await {
        if let Some(event) = parse(&message?) {
            tracker.apply(event);
        }
        while let Some(Some(message)) = events.next().now_or_never() {
            if let Some(event) = parse(&message?) {
                tracker.apply(event);
            }
        }
        if tracker.focus.is_none()
            && let Some((object, offset)) = tracker.candidate.take()
        {
            if focused(&conn, &object).await {
                tracker.focus = Some(object);
                tracker.moved(None, offset);
            } else if let Some(field) = ancestor(
                &object,
                async |o| parent_of(&conn, o).await,
                async |o| focused(&conn, o).await,
            )
            .await
            {
                tracker.focus = Some(field);
                tracker.moved(Some(object), offset);
            }
        }
        if let Some((object, offset)) = tracker.unconfirmed.take()
            && let Some(focus) = &tracker.focus
            && ancestor(
                &object,
                async |o| parent_of(&conn, o).await,
                async |o| o == focus,
            )
            .await
            .is_some()
        {
            tracker.moved(Some(object), offset);
        }
        if !std::mem::take(&mut tracker.dirty) {
            continue;
        }
        let caret = match &tracker.focus {
            Some(focus) => {
                let object = tracker.source.as_ref().unwrap_or(focus);
                caret_of(&conn, object, tracker.offset).await
            }
            None => None,
        };
        tell(caret);
    }
    Ok(())
}

async fn call<B, R>(
    conn: &Connection,
    object: &Object,
    interface: &str,
    method: &str,
    body: &B,
) -> Option<R>
where
    B: serde::Serialize + zbus::DynamicType,
    R: serde::de::DeserializeOwned + zbus::Type,
{
    let reply = conn
        .call_method(
            Some(object.owner.as_str()),
            object.path.as_str(),
            Some(interface),
            method,
            body,
        )
        .await
        .ok()?;
    reply.body().deserialize::<R>().ok()
}

async fn int_property(conn: &Connection, object: &Object, name: &str) -> Option<i32> {
    let value: zbus::OwnedVariant = call(conn, object, PROPERTIES, "Get", &(TEXT, name)).await?;
    i32::try_from(&value).ok()
}

/// Whether the object's state says it has the focus.
async fn focused(conn: &Connection, object: &Object) -> bool {
    call::<_, Vec<u32>>(conn, object, ACCESSIBLE, "GetState", &())
        .await
        .and_then(|words| words.first().copied())
        .is_some_and(|word| word & (1 << STATE_FOCUSED) != 0)
}

/// The object's accessible parent, or None where it has none or does not answer.
async fn parent_of(conn: &Connection, object: &Object) -> Option<Object> {
    let value: zbus::OwnedVariant =
        call(conn, object, PROPERTIES, "Get", &(ACCESSIBLE, "Parent")).await?;
    let (owner, path) = <(String, zbus::OwnedObjectPath)>::try_from(value).ok()?;
    Some(Object {
        owner,
        path: path.as_str().to_owned(),
    })
}

/// The nearest of the first [`ANCESTRY`] ancestors of `object` that `wanted` takes, the walk
/// stopping at the first parent another connection owns.
async fn ancestor(
    object: &Object,
    parent: impl AsyncFn(&Object) -> Option<Object>,
    wanted: impl AsyncFn(&Object) -> bool,
) -> Option<Object> {
    let mut at = parent(object).await?;
    for level in 1..=ANCESTRY {
        if at.owner != object.owner {
            return None;
        }
        if wanted(&at).await {
            return Some(at);
        }
        if level < ANCESTRY {
            at = parent(&at).await?;
        }
    }
    None
}

/// Where a field's caret is: at the left of the character at its offset, else at the right of
/// the one before it (a caret at the end of the text stands after the last character, whose
/// own box is empty); None for an object with no text, or one that places neither (GTK 4
/// answers no character's box at all).
async fn caret_of(conn: &Connection, object: &Object, offset: Option<i32>) -> Option<TextCaret> {
    let offset = match offset {
        Some(offset) => offset,
        None => int_property(conn, object, "CaretOffset").await?,
    };
    // An empty box places nothing; KTextEditor answers a width with no height, which still
    // places the caret.
    if offset >= 0
        && let Some((x, y, w, h)) = extents(conn, object, offset).await
        && (w > 0 || h > 0)
    {
        return Some(TextCaret {
            x,
            y,
            width: 0,
            height: h.max(0),
        });
    }
    if offset > 0
        && let Some((x, y, w, h)) = extents(conn, object, offset - 1).await
        && (w > 0 || h > 0)
    {
        return Some(TextCaret {
            x: x + w,
            y,
            width: 0,
            height: h.max(0),
        });
    }
    None
}

/// The box of the character at `offset`, in root-window pixels.
async fn extents(conn: &Connection, object: &Object, offset: i32) -> Option<(i32, i32, i32, i32)> {
    call(
        conn,
        object,
        TEXT,
        "GetCharacterExtents",
        &(offset, COORD_SCREEN),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(owner: &str, path: &str) -> Object {
        Object {
            owner: owner.into(),
            path: path.into(),
        }
    }

    /// The focused field's caret moves are followed; another field's are not.
    #[test]
    fn follows_the_focused_field_alone() {
        let mut t = Tracker::default();
        t.apply(Event::Focus(object(":1.5", "/a/1"), true));
        assert!(t.dirty && t.offset.is_none());
        t.dirty = false;
        t.apply(Event::Caret(object(":1.5", "/a/1"), 3));
        assert_eq!((t.dirty, t.offset), (true, Some(3)));
        t.dirty = false;
        t.apply(Event::Caret(object(":1.7", "/term"), 900));
        assert_eq!(
            (t.dirty, t.offset, t.candidate.is_none()),
            (false, Some(3), true)
        );
    }

    /// The caret is withdrawn when its field loses the focus, its window is deactivated, or its
    /// application leaves the bus, and not when another application's window is deactivated.
    #[test]
    fn withdraws_on_focus_loss_deactivation_and_exit() {
        let field = object(":1.5", "/a/1");
        for gone in [
            Event::Focus(field.clone(), false),
            Event::Deactivate(object(":1.5", "/a/window")),
            Event::Gone(":1.5".into()),
        ] {
            let mut t = Tracker::default();
            t.apply(Event::Focus(field.clone(), true));
            t.dirty = false;
            t.apply(gone);
            assert!(t.dirty && t.focus.is_none());
        }
        let mut t = Tracker::default();
        t.apply(Event::Focus(field.clone(), true));
        t.dirty = false;
        t.apply(Event::Deactivate(object(":1.9", "/b/window")));
        t.apply(Event::Focus(object(":1.5", "/a/2"), false));
        assert!(!t.dirty && t.focus == Some(field));
    }

    /// A caret that moves while no focus is known is a candidate the state check decides.
    #[test]
    fn a_caret_moved_before_any_focus_is_a_candidate() {
        let mut t = Tracker::default();
        t.apply(Event::Caret(object(":1.5", "/a/1"), 4));
        assert_eq!(t.candidate, Some((object(":1.5", "/a/1"), 4)));
        assert!(!t.dirty);
        t.apply(Event::Gone(":1.5".into()));
        assert_eq!(t.candidate, None);
    }

    /// A caret move from another object of the focused field's application waits for the walk
    /// up its parents; once confirmed, its source's moves are followed without another walk,
    /// and another application's are not.
    #[test]
    fn a_descendant_of_the_focused_field_reports_its_caret_once_confirmed() {
        let mut t = Tracker::default();
        t.apply(Event::Focus(object(":1.5", "/editor"), true));
        t.dirty = false;
        t.apply(Event::Caret(object(":1.5", "/editor/p1"), 2));
        assert_eq!(t.unconfirmed, Some((object(":1.5", "/editor/p1"), 2)));
        assert!(!t.dirty && t.source.is_none());
        let (source, offset) = t.unconfirmed.take().unwrap();
        t.moved(Some(source), offset);
        t.dirty = false;
        t.apply(Event::Caret(object(":1.5", "/editor/p1"), 3));
        assert_eq!(
            (t.dirty, t.offset, &t.source, &t.unconfirmed),
            (true, Some(3), &Some(object(":1.5", "/editor/p1")), &None)
        );
        t.dirty = false;
        t.apply(Event::Caret(object(":1.7", "/term"), 900));
        assert!(!t.dirty && t.unconfirmed.is_none());
        t.apply(Event::Caret(object(":1.5", "/editor/p2"), 0));
        assert_eq!(t.unconfirmed, Some((object(":1.5", "/editor/p2"), 0)));
        assert_eq!(t.offset, Some(3), "the confirmed source stands until then");
    }

    /// The confirmed source is dropped when the focus moves, is lost, or the field reports its
    /// own caret again.
    #[test]
    fn a_confirmed_source_is_dropped_with_the_focus() {
        let source = object(":1.5", "/editor/p1");
        let mut t = Tracker::default();
        t.apply(Event::Focus(object(":1.5", "/editor"), true));
        t.moved(Some(source.clone()), 1);
        t.apply(Event::Caret(object(":1.5", "/editor"), 4));
        assert_eq!((&t.source, t.offset), (&None, Some(4)));
        for change in [
            Event::Focus(object(":1.5", "/search"), true),
            Event::Focus(object(":1.5", "/editor"), false),
        ] {
            let mut t = Tracker::default();
            t.apply(Event::Focus(object(":1.5", "/editor"), true));
            t.moved(Some(source.clone()), 1);
            t.apply(Event::Caret(object(":1.5", "/editor/p2"), 0));
            t.apply(change);
            assert!(t.source.is_none() && t.unconfirmed.is_none());
            t.apply(Event::Caret(source.clone(), 2));
            assert_ne!(t.offset, Some(2), "a dropped source is walked again");
        }
    }

    /// The walk takes the nearest wanted ancestor within its limit and never leaves the
    /// application.
    #[test]
    fn the_walk_ends_at_its_limit_and_at_another_application() {
        let walk = |from: &str, wanted: &str, foreign: &str| {
            ancestor(
                &object(":1.5", from),
                async |o| {
                    let path = o.path.rsplit_once('/')?.0;
                    let owner = if path == foreign { ":1.7" } else { ":1.5" };
                    (!path.is_empty()).then(|| object(owner, path))
                },
                async |o| o.path.ends_with(wanted),
            )
            .now_or_never()
            .unwrap()
            .map(|o| o.path)
        };
        assert_eq!(walk("/e/1/2/3/4", "/e", ""), Some("/e".into()));
        assert_eq!(walk("/e/1/2/3/4/5", "/e", ""), None, "past the limit");
        assert_eq!(walk("/e/x/e/1", "/e", ""), Some("/e/x/e".into()));
        assert_eq!(walk("/e/1/2", "/e", "/e/1"), None, "another application");
        assert_eq!(
            walk("/e", "/e", ""),
            None,
            "the object itself is no ancestor"
        );
    }
}
