/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Who has a place in the session: how many pages may control it (`max_controllers`) and how many
//! may watch it (`max_viewers`), 0 for any number.
//!
//! A page is given its place before it is told its role, by the WebSockets handshake (which
//! WebTransport's is too) and by the signaling server's hello, all from the one table of a server,
//! [`Places`]. What comes of it is the connection's role, which every gate reads
//! ([`crate::input::authority`]), so nothing a page sends gets around it. The table is asked and
//! changed under one lock: of two pages that come for the last place at once, one gets it.
//!
//! **What counts.** A controller is a page whose role is one. Everything else that is connected is
//! a viewer: a `#shared` page, a `#playerN` page with its gamepad, a viewer's token, also one that
//! holds the mk token, and the view-only password. Agents, Computer Use, and the HTTP API have no
//! page and no place. One person's pages on several displays are one controller: the count is, for
//! each person, that of their pages on the display that has most of them. A session token says who
//! a person is, and without tokens the browser does, by an id its pages share.
//!
//! **Over a limit.** A page that comes as a controller when there is no place for one watches, and
//! is told so; where there is none to watch from either, or no sharing, it is refused with a
//! reason, as a viewer over its limit is. A place that comes free is nobody's until a page asks:
//! one that watches gets it by being reloaded, not by itself, so that nobody finds the keyboard in
//! their hands unasked, and a controller who comes back later has a chance to find it free.
//!
//! **Coming back.** A page that leaves keeps its place for [`HOLD`]: its tab comes back to it after
//! a reload or a cut, over whatever transport, and so does another tab of its browser on the same
//! display, which is the same person who closed one and opened the next. The page that is still
//! there when its tab comes back, as one behind a dead path is, counts for nothing beside it.
//! Between two transports no place runs out ([`Places::pause`]).
//!
//! **With tokens** the table has the last word. It names the role a page asks with, and its mk
//! token the one who types: of the pages of that token which have no place as a controller, the one
//! that was there first still types, as a viewer with that token does, unless another page of it
//! controls the session ([`Places::may_type`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::core::Role;
use crate::settings::settings;

/// How long the place of a page that left is kept for it. A reload takes a few seconds, and a cut
/// the server notices late is followed by the page's next attempts.
pub const HOLD: Duration = Duration::from_secs(15);

/// What a page is told that finds neither a place to control the session nor one to watch it from.
pub const NO_PLACE: &str = "This session already has all the people it takes.";
/// What a viewer is told over `max_viewers`.
pub const NO_VIEWER_PLACE: &str = "This session already has all the viewers it takes.";
/// What a page is told over `max_controllers` where nobody may watch.
pub const NO_CONTROLLER_PLACE: &str = "Every place to control this session is taken.";

/// The longest id of a tab or a browser kept of what a page says.
const ID_MAX: usize = 64;

/// Who a page says it is. Its ids are random and known to its own browser alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// The browser tab, which a reload keeps.
    pub tab: Option<String>,
    /// The browser, which all its tabs share.
    pub browser: Option<String>,
    /// The session token, `None` outside secure mode.
    pub token: Option<String>,
    /// The display it asks for.
    pub display: String,
}

/// An id as it is kept: none for an empty one, and cut to a bound.
pub fn page_id(said: Option<&str>) -> Option<String> {
    said.filter(|id| !id.is_empty())
        .map(|id| id.chars().take(ID_MAX).collect())
}

/// The limits, 0 for none, and whether one who finds no place as a controller may watch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub controllers: usize,
    pub viewers: usize,
    pub may_watch: bool,
}

impl Limits {
    /// The operator's, for the server's life. With tokens every role is the table's to give;
    /// without them a page watches where a view-only link would.
    pub fn from_settings() -> Limits {
        let s = settings();
        let secure = !s.master_token().is_empty();
        let most = |n: i64| usize::try_from(n).unwrap_or(0);
        Limits {
            controllers: most(s.max_controllers()),
            viewers: most(s.max_viewers()),
            may_watch: secure || (s.enable_sharing().on && s.enable_shared().on),
        }
    }
}

/// What a page was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seat {
    pub role: Role,
    /// Whether it came as a controller and watches for want of a place.
    pub limited: bool,
}

struct Entry {
    /// The connection, by the name its transport has for it.
    conn: String,
    page: Page,
    role: Role,
    /// Whether the page might control the session by its token and does not under a limit: what its
    /// token may type is then [`Places::may_type`]'s to say.
    capped: bool,
    left: Option<Instant>,
}

impl Entry {
    /// What tells this page from another: its tab, or the connection of one that names none.
    fn key(&self) -> &str {
        self.page.tab.as_deref().unwrap_or(&self.conn)
    }

    /// Who is at the page.
    fn person(&self) -> (&str, &str) {
        match (&self.page.token, &self.page.browser) {
            (Some(token), _) => ("token", token),
            (None, Some(browser)) => ("browser", browser),
            (None, None) => ("page", self.key()),
        }
    }

    /// Whether this page, which left, is the one `page` comes back as.
    fn comes_back_as(&self, page: &Page) -> bool {
        let same_tab = page.tab.is_some() && self.page.tab == page.tab;
        let same_browser = page.browser.is_some() && self.page.browser == page.browser;
        same_tab || (same_browser && self.page.display == page.display)
    }
}

/// How many controllers `entries` hold (module docs).
fn controllers<'a>(entries: impl Iterator<Item = &'a Entry>) -> usize {
    let mut people: HashMap<(&str, &str), HashMap<&str, HashSet<&str>>> = HashMap::new();
    for entry in entries.filter(|e| e.role == Role::Controller) {
        let displays = people.entry(entry.person()).or_default();
        let pages = displays.entry(&entry.page.display).or_default();
        pages.insert(entry.key());
    }
    let most = |displays: &HashMap<&str, HashSet<&str>>| displays.values().map(HashSet::len).max();
    people.values().filter_map(most).sum()
}

/// How many viewers `entries` hold.
fn viewers<'a>(entries: impl Iterator<Item = &'a Entry>) -> usize {
    let viewers = entries.filter(|e| e.role == Role::Viewer);
    viewers.map(Entry::key).collect::<HashSet<_>>().len()
}

/// Whether a count may go from `before` to `after` under `limit`. A page that adds nothing, as one
/// coming back beside itself, fits whatever the count is.
fn fits(before: usize, after: usize, limit: usize) -> bool {
    limit == 0 || after <= limit || after <= before
}

#[derive(Default)]
struct Table {
    /// Oldest first.
    entries: Vec<Entry>,
    /// Whether no transport serves, so that nobody can come back.
    paused: bool,
}

impl Table {
    fn forget_expired(&mut self, now: Instant) {
        if !self.paused {
            self.entries.retain(|e| {
                e.left
                    .is_none_or(|left| now.saturating_duration_since(left) < HOLD)
            });
        }
    }

    /// Whether `entry` fits beside the others, all but those it takes the place of.
    fn takes(&self, entry: &Entry, limits: Limits) -> bool {
        let others = || {
            self.entries.iter().filter(|e| {
                e.conn != entry.conn && !(e.left.is_some() && e.comes_back_as(&entry.page))
            })
        };
        let limit = match entry.role {
            Role::Controller => limits.controllers,
            Role::Collaborator | Role::Viewer => limits.viewers,
        };
        if limit == 0 {
            return true;
        }
        match entry.role {
            Role::Controller => fits(
                controllers(others()),
                controllers(others().chain([entry])),
                limit,
            ),
            Role::Collaborator | Role::Viewer => {
                fits(viewers(others()), viewers(others().chain([entry])), limit)
            }
        }
    }
}

/// The pages of one server, over every transport, and those awaited back; without limits by
/// default.
#[derive(Default)]
pub struct Places {
    limits: Limits,
    table: Mutex<Table>,
}

impl Places {
    pub fn new(limits: Limits) -> Arc<Places> {
        Arc::new(Places {
            limits,
            table: Mutex::default(),
        })
    }

    /// Give `page`, connecting as `conn`, a place as `asked`, or as a viewer where its session has
    /// no place for another controller. `granted` is the most its credential allows.
    ///
    /// # Errors
    /// What the page is told where it gets none.
    pub fn take(
        &self,
        conn: &str,
        page: Page,
        asked: Role,
        granted: Role,
    ) -> Result<Seat, &'static str> {
        self.take_at(conn, page, (asked, granted), Instant::now())
    }

    fn take_at(
        &self,
        conn: &str,
        page: Page,
        (asked, granted): (Role, Role),
        now: Instant,
    ) -> Result<Seat, &'static str> {
        let limits = self.limits;
        let mut table = self.table.lock();
        table.forget_expired(now);
        let mut entry = Entry {
            conn: conn.to_string(),
            page,
            role: asked,
            capped: false,
            left: None,
        };
        let mut limited = false;
        if asked == Role::Controller && !table.takes(&entry, limits) {
            if !limits.may_watch {
                return Err(NO_CONTROLLER_PLACE);
            }
            entry.role = Role::Viewer;
            limited = true;
        }
        if entry.role == Role::Viewer && !table.takes(&entry, limits) {
            return Err(if limited { NO_PLACE } else { NO_VIEWER_PLACE });
        }
        entry.capped =
            limits.controllers > 0 && granted == Role::Controller && entry.role == Role::Viewer;
        table.entries.retain(|e| {
            e.conn != entry.conn && !(e.left.is_some() && e.comes_back_as(&entry.page))
        });
        let role = entry.role;
        table.entries.push(entry);
        Ok(Seat { role, limited })
    }

    /// Have the page of `conn` go on to `display` on its connection; whether there is a place for
    /// it there, without which it stays counted where it was.
    pub fn go_to(&self, conn: &str, display: &str) -> bool {
        let mut table = self.table.lock();
        table.forget_expired(Instant::now());
        let Some(at) = table.entries.iter().position(|e| e.conn == conn) else {
            return true;
        };
        if table.entries[at].page.display == display {
            return true;
        }
        let before = controllers(table.entries.iter());
        let from = std::mem::replace(&mut table.entries[at].page.display, display.to_string());
        let after = controllers(table.entries.iter());
        let goes = fits(before, after, self.limits.controllers);
        if !goes {
            table.entries[at].page.display = from;
        }
        goes
    }

    /// The page of `conn` left; its place is kept for it a while ([`HOLD`]), unless it named nothing
    /// to know it again by, as one whose browser keeps nothing for it does.
    pub fn leave(&self, conn: &str) {
        self.leave_at(conn, Instant::now());
    }

    fn leave_at(&self, conn: &str, now: Instant) {
        let mut table = self.table.lock();
        table.forget_expired(now);
        table
            .entries
            .retain(|e| e.conn != conn || e.page.tab.is_some() || e.page.browser.is_some());
        for entry in table.entries.iter_mut().filter(|e| e.conn == conn) {
            entry.left.get_or_insert(now);
        }
    }

    /// The page of `conn` does not come back: another took what it had, or its token is no more.
    pub fn give_up(&self, conn: &str) {
        self.table.lock().entries.retain(|e| e.conn != conn);
    }

    /// Whether what the mk token allows is for the page of `conn` to use. It is, for every page but
    /// one that watches under the limit of controllers while another of its token controls the
    /// session, or watches too and was there before: the token may be everybody's.
    pub fn may_type(&self, conn: &str) -> bool {
        let table = self.table.lock();
        let Some(at) = table.entries.iter().position(|e| e.conn == conn) else {
            return true;
        };
        let own = &table.entries[at];
        if !own.capped {
            return true;
        }
        let another = |(i, e): (usize, &Entry)| {
            i != at
                && e.left.is_none()
                && e.page.token == own.page.token
                && e.key() != own.key()
                && (e.role == Role::Controller || i < at)
        };
        !table.entries.iter().enumerate().any(another)
    }

    /// The transport in force is about to end, and every page with it: from here on no place runs
    /// out.
    pub fn pause(&self) {
        let mut table = self.table.lock();
        table.forget_expired(Instant::now());
        table.paused = true;
    }

    /// A transport serves again: every page that left has [`HOLD`] from now.
    pub fn resume(&self) {
        let mut table = self.table.lock();
        if std::mem::take(&mut table.paused) {
            let now = Instant::now();
            for entry in table.entries.iter_mut().filter(|e| e.left.is_some()) {
                entry.left = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATER: Duration = Duration::from_secs(16);

    /// A table for `controllers` and `viewers`, where a page without a place to control watches.
    fn places(controllers: usize, viewers: usize) -> Arc<Places> {
        Places::new(Limits {
            controllers,
            viewers,
            may_watch: true,
        })
    }

    /// The page of `tab` in `browser`, on the primary.
    fn page(tab: &str, browser: &str) -> Page {
        Page {
            tab: page_id(Some(tab)),
            browser: page_id(Some(browser)),
            token: None,
            display: "primary".into(),
        }
    }

    fn on(display: &str, page: Page) -> Page {
        Page {
            display: display.into(),
            ..page
        }
    }

    fn of(token: &str, page: Page) -> Page {
        Page {
            token: Some(token.into()),
            ..page
        }
    }

    /// What a page that asks to control the session is given.
    fn asks(places: &Places, conn: &str, page: Page) -> Result<Seat, &'static str> {
        places.take(conn, page, Role::Controller, Role::Controller)
    }

    const CONTROLS: Result<Seat, &str> = Ok(Seat {
        role: Role::Controller,
        limited: false,
    });
    const WATCHES: Result<Seat, &str> = Ok(Seat {
        role: Role::Viewer,
        limited: true,
    });
    const VIEWS: Result<Seat, &str> = Ok(Seat {
        role: Role::Viewer,
        limited: false,
    });

    fn views(places: &Places, conn: &str, page: Page) -> Result<Seat, &'static str> {
        places.take(conn, page, Role::Viewer, Role::Viewer)
    }

    #[test]
    fn without_limits_every_page_gets_what_it_asks_for() {
        let places = Places::default();
        for n in 0..20 {
            let (conn, tab) = (n.to_string(), format!("t{n}"));
            assert_eq!(asks(&places, &conn, page(&tab, &tab)), CONTROLS);
            assert_eq!(views(&places, &format!("v{n}"), page(&tab, "b")), VIEWS);
        }
        assert_eq!(asks(&places, "x", Page::default()), CONTROLS);
    }

    #[test]
    fn a_page_over_the_limit_of_controllers_watches_and_one_over_that_of_viewers_is_refused() {
        let places = places(1, 1);
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        assert_eq!(asks(&places, "2", page("b", "B")), WATCHES);
        assert_eq!(asks(&places, "3", page("c", "C")), Err(NO_PLACE));
        assert_eq!(
            views(&places, "4", page("d", "D")),
            Err(NO_VIEWER_PLACE),
            "who watches for want of a place is a viewer like any other"
        );
        places.give_up("2");
        assert_eq!(views(&places, "4", page("d", "D")), VIEWS);
    }

    #[test]
    fn where_nobody_may_watch_a_page_over_the_limit_is_refused() {
        let places = Places::new(Limits {
            controllers: 1,
            ..Limits::default()
        });
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        assert_eq!(asks(&places, "2", page("b", "B")), Err(NO_CONTROLLER_PLACE));
    }

    #[test]
    fn of_pages_that_come_at_once_one_gets_the_last_place() {
        for _ in 0..50 {
            let places = places(1, 0);
            let gate = std::sync::Barrier::new(8);
            let drive = std::thread::scope(|threads| {
                let arrivals: Vec<_> = (0..8)
                    .map(|n| {
                        let (places, gate) = (&places, &gate);
                        threads.spawn(move || {
                            let name = n.to_string();
                            gate.wait();
                            asks(places, &name, page(&name, &name)) == CONTROLS
                        })
                    })
                    .collect();
                let drives = arrivals.into_iter().map(|a| a.join().unwrap());
                drives.filter(|drives| *drives).count()
            });
            assert_eq!(drive, 1);
        }
    }

    /// A reload's old socket may end before the new one comes, after it, or, behind a path that
    /// died, long after.
    #[test]
    fn a_page_that_comes_back_has_its_place_whenever_its_last_connection_ends() {
        let places = places(1, 1);
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        assert_eq!(views(&places, "v1", page("v", "V")), VIEWS);
        places.leave("1");
        places.leave("v1");
        assert_eq!(asks(&places, "2", page("b", "B")), Err(NO_PLACE));
        assert_eq!(asks(&places, "3", page("a", "A")), CONTROLS);
        assert_eq!(views(&places, "v2", page("v", "V")), VIEWS);
        assert_eq!(asks(&places, "4", page("a", "A")), CONTROLS, "over a ghost");
        assert_eq!(views(&places, "v3", page("v", "V")), VIEWS, "over a ghost");
        places.leave("3");
        places.leave("v2");
        assert_eq!(
            asks(&places, "5", page("b", "B")),
            Err(NO_PLACE),
            "a ghost's end frees nothing"
        );
    }

    #[test]
    fn a_place_is_kept_for_a_while_and_free_after() {
        let places = places(1, 0);
        let start = Instant::now();
        let asks_at = |conn: &str, tab: &str, now| {
            let roles = (Role::Controller, Role::Controller);
            places.take_at(conn, page(tab, tab), roles, now)
        };
        assert_eq!(asks_at("1", "a", start), CONTROLS);
        places.leave_at("1", start);
        assert_eq!(
            asks_at("2", "b", start + Duration::from_secs(14)),
            WATCHES,
            "it is kept"
        );
        assert_eq!(
            asks_at("3", "b", start + LATER),
            CONTROLS,
            "who watched has it by a reload"
        );
        assert_eq!(
            asks_at("4", "a", start + LATER),
            WATCHES,
            "it came too late"
        );
    }

    #[test]
    fn a_new_tab_of_the_browser_that_left_is_the_same_person() {
        let places = places(1, 0);
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        assert_eq!(
            asks(&places, "2", page("b", "A")),
            WATCHES,
            "while the first is there, a second page of a display is one more"
        );
        places.give_up("2");
        places.leave("1");
        assert_eq!(asks(&places, "3", page("b", "A")), CONTROLS);
    }

    #[test]
    fn one_person_with_several_displays_is_one_controller() {
        let places = places(1, 0);
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        let second = || on("display2", page("b", "A"));
        assert_eq!(asks(&places, "2", second()), CONTROLS);
        assert_eq!(asks(&places, "3", on("display3", page("c", "A"))), CONTROLS);
        assert_eq!(
            asks(&places, "4", on("display2", page("d", "D"))),
            WATCHES,
            "a stranger's display is no way in"
        );
        places.give_up("1");
        assert_eq!(
            asks(&places, "5", page("e", "E")),
            WATCHES,
            "who has a display left is still there"
        );
        assert_eq!(asks(&places, "6", page("a", "A")), CONTROLS);
    }

    #[test]
    fn a_page_that_goes_to_another_display_takes_no_second_place() {
        let places = places(1, 0);
        assert_eq!(asks(&places, "1", page("a", "A")), CONTROLS);
        assert!(places.go_to("1", "display2"));
        assert!(places.go_to("1", "primary"));
        assert_eq!(asks(&places, "2", on("display2", page("b", "A"))), CONTROLS);
        assert!(
            !places.go_to("2", "primary"),
            "saying another display than it takes is no way to a second place"
        );
        assert!(places.go_to("2", "display3"));
    }

    #[test]
    fn pages_that_say_nothing_of_themselves_are_each_their_own() {
        let places = places(1, 1);
        let silent = || on("primary", Page::default());
        assert_eq!(asks(&places, "1", silent()), CONTROLS);
        assert_eq!(asks(&places, "2", silent()), WATCHES);
        assert_eq!(views(&places, "3", silent()), Err(NO_VIEWER_PLACE));
        places.leave("1");
        assert_eq!(
            asks(&places, "4", silent()),
            CONTROLS,
            "nobody could come back to the place, so it is not kept"
        );
    }

    #[test]
    fn no_place_runs_out_between_two_transports() {
        let places = places(1, 0);
        let long_ago = Instant::now().checked_sub(LATER).unwrap();
        let roles = (Role::Controller, Role::Controller);
        assert_eq!(
            places.take_at("1", page("a", "A"), roles, long_ago),
            CONTROLS
        );
        places.pause();
        places.leave_at("1", long_ago);
        places.resume();
        assert_eq!(asks(&places, "2", page("b", "B")), WATCHES);
        assert_eq!(asks(&places, "3", page("a", "A")), CONTROLS);
    }

    /// With tokens a person is their token, wherever they are at work.
    #[test]
    fn a_token_is_a_person_on_any_device() {
        let places = places(1, 0);
        assert_eq!(asks(&places, "1", of("t", page("a", "A"))), CONTROLS);
        let tablet = on("display2", of("t", page("b", "B")));
        assert_eq!(asks(&places, "2", tablet), CONTROLS);
        assert_eq!(
            asks(&places, "3", of("t", page("c", "C"))),
            WATCHES,
            "one token handed to everybody is still one place"
        );
        assert_eq!(
            asks(&places, "4", on("display2", of("u", page("d", "A")))),
            WATCHES,
            "the browser says nothing where a token does"
        );
    }

    /// The table gives the keyboard to one token. Under a limit one page of it types: the one that
    /// controls the session, else the first to come.
    #[test]
    fn of_the_pages_of_the_mk_token_that_only_watch_the_first_types() {
        let places = places(1, 0);
        assert_eq!(asks(&places, "1", of("t", page("a", "A"))), CONTROLS);
        assert_eq!(asks(&places, "2", of("mk", page("b", "B"))), WATCHES);
        assert_eq!(asks(&places, "3", of("mk", page("c", "C"))), WATCHES);
        assert!(places.may_type("1"));
        assert!(places.may_type("2"), "else nobody could");
        assert!(!places.may_type("3"));
        places.give_up("1");
        assert_eq!(asks(&places, "4", of("mk", page("d", "D"))), CONTROLS);
        assert!(places.may_type("4") && !places.may_type("2"));
        let viewer = of("v", page("e", "E"));
        assert_eq!(views(&places, "5", viewer.clone()), VIEWS);
        assert_eq!(views(&places, "6", viewer), VIEWS);
        assert!(
            places.may_type("5") && places.may_type("6"),
            "a viewer's token is the table's alone to judge"
        );
    }

    #[test]
    fn an_id_is_cut_and_an_empty_one_is_none() {
        assert_eq!(page_id(Some("")), None);
        assert_eq!(page_id(None), None);
        assert_eq!(page_id(Some(&"é".repeat(99))).unwrap().chars().count(), 64);
    }
}
