/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Who is at work on the desktop: the agents, and the person they give way to.
//!
//! Every tool call passes [`Agent::begin`], whoever makes it: the chat's own run, a script on the
//! API, or an agent over MCP. A call waits there while a person has paused the agents, and one that
//! acts waits while a person uses the pointer or the keyboard through a page ([`person_acted`]),
//! until they have been still for [`QUIET`]. What a person did may have changed what the call was
//! aimed at, so a call that gave way does nothing and says to look again. A call in several parts
//! asks between them ([`Turn::go_on`]): a pause holds it there, and it stops where a person took
//! over. One that is done as the agents are paused is answered once they go on ([`Turn::held`]).
//!
//! What goes to the pointer and the keyboard goes in parts that each let go of every button and key
//! they press, and are never cut short: a pause, a stop, a revocation, or a client that goes away
//! ends a call between two of them, and the turn lasts until the part under way is over
//! ([`Turn::part`]), so nothing stays held down and no other call comes in between.
//!
//! The controller pages of the primary display are told who is at work as an `agents` announcement
//! ([`KIND`]), the same over both transports, and a page that joins is told the latest
//! ([`pending_announcement`]). Its `state` is `none`, `working`, `waiting` (for a person who is at
//! the desktop), `paused`, or `stopped`, and `names` are the agents'. A page answers with
//! `agent,<control>` ([`Control`]). Stopping ends the calls under way and the chat's runs; the
//! agents that come from outside, which nothing here can end, are refused each call from then on
//! until a person lets them go on.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::{Value as Json, json};
use tokio::sync::{MutexGuard, watch};
use tokio::time::Instant;

/// The announcement's kind.
pub const KIND: &str = "agents";

/// How long a person's pointer and keyboard are still before an agent acts again.
const QUIET: Duration = Duration::from_secs(3);

/// How long a call from outside waits for a person before it is answered that one is there, below
/// the minute a client commonly gives a call.
const PATIENCE: Duration = Duration::from_secs(25);

/// How long a call of the chat's own run waits, which has no client's patience to keep to.
const RUN_PATIENCE: Duration = Duration::from_secs(600);

/// How long after its last call an agent still counts as at work: a model thinks between two.
const LINGER: Duration = Duration::from_secs(20);

const STOPPED: &str =
    "The user stopped the agents. Do nothing more until the user asks you to go on.";
const GAVE_WAY: &str = "The user was using the desktop, so nothing was done, and what you last saw may have \
                        changed. Look again before you go on.";
const TAKEN_OVER: &str = "The user took the pointer or the keyboard part of the way through, so the rest was \
                          not done. Look again before you go on.";

const PAUSED: &str = "The user paused the agents. Wait a while, then try again.";
const PAUSED_PART_WAY: &str = "The user paused the agents part of the way through, so the rest was not done. \
                               Wait a while, then look again before you go on.";
const PAUSED_AFTER: &str = "The user paused the agents as this was done, so its result is held back. Wait a \
                            while, then look again before you go on.";
const BUSY: &str = "The user is using the desktop. Wait a while, then look again before you go on.";

/// Who is at the desktop, and what a person has asked of the agents.
struct Desk {
    state: watch::Sender<State>,
    /// When a person last used the pointer or the keyboard, in milliseconds since `epoch`; 0 for
    /// never.
    person: AtomicU64,
    epoch: Instant,
    /// One tool call at a time.
    acting: tokio::sync::Mutex<()>,
}

static DESK: LazyLock<Desk> = LazyLock::new(Desk::new);

#[derive(Clone, Debug, Default)]
struct State {
    paused: bool,
    /// Agents from outside are refused until a person lets them go on.
    stopped: bool,
    /// How often a person has stopped the agents: a run ends once this passes where it began.
    stops: u64,
    present: Vec<Present>,
}

/// An agent as the pages are told of it.
#[derive(Clone, Debug)]
struct Present {
    id: String,
    name: String,
    outside: bool,
    /// Its calls under way, and those of them that wait for a person.
    calls: usize,
    waiting: usize,
    seen: Instant,
}

impl Present {
    fn at_work(&self, now: Instant) -> bool {
        self.calls > 0 || now < self.seen + LINGER
    }
}

/// What a person does about the agents (`agent,<control>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Pause,
    /// Undoes a pause and a stop alike.
    Resume,
    Stop,
}

impl Control {
    pub fn parse(word: &str) -> Option<Control> {
        match word {
            "pause" => Some(Control::Pause),
            "resume" => Some(Control::Resume),
            "stop" => Some(Control::Stop),
            _ => None,
        }
    }
}

impl Desk {
    fn new() -> Desk {
        Desk {
            state: watch::Sender::new(State::default()),
            person: AtomicU64::new(0),
            epoch: Instant::now(),
            acting: tokio::sync::Mutex::const_new(()),
        }
    }

    fn person_acted(&self) {
        let at = self.epoch.elapsed().as_millis() as u64;
        self.person.store(at.max(1), Ordering::Relaxed);
    }

    /// How long until the person has been still long enough, `None` where they have been.
    fn person_there(&self) -> Option<Duration> {
        let at = self.person.load(Ordering::Relaxed);
        if at == 0 {
            return None;
        }
        (Duration::from_millis(at) + QUIET)
            .checked_sub(self.epoch.elapsed())
            .filter(|left| !left.is_zero())
    }

    fn control(&self, control: Control) {
        self.state.send_modify(|state| match control {
            Control::Pause => state.paused = true,
            Control::Resume => {
                state.paused = false;
                state.stopped = false;
            }
            Control::Stop => {
                state.paused = false;
                state.stopped |= state.present.iter().any(|present| present.outside);
                state.stops += 1;
            }
        });
    }
}

/// A person used the pointer or the keyboard on a page of this session.
pub fn person_acted() {
    DESK.person_acted();
}

/// Carry out what a person asked of the agents.
pub fn control(control: Control) {
    let what = match control {
        Control::Pause => "pause",
        Control::Resume => "go on",
        Control::Stop => "stop",
    };
    log::info!(target: "pelorus", "a page asked the agents to {what}");
    DESK.control(control);
}

/// Who makes a tool call.
#[derive(Clone)]
pub struct Agent {
    desk: &'static Desk,
    id: String,
    name: String,
    /// For the chat's own run, how often the agents had been stopped as it began.
    run: Option<u64>,
}

impl Agent {
    /// An agent from outside, `id` telling it from others of its name.
    pub fn outside(id: impl Into<String>, name: impl Into<String>) -> Agent {
        Agent::outside_at(&DESK, id.into(), name.into())
    }

    fn outside_at(desk: &'static Desk, id: String, name: String) -> Agent {
        Agent {
            desk,
            id,
            name,
            run: None,
        }
    }

    /// A run of the chat, which a stop ends; the next is a person's to begin and is not held back.
    pub fn run(session: &str) -> Agent {
        Agent::run_at(&DESK, session)
    }

    fn run_at(desk: &'static Desk, session: &str) -> Agent {
        Agent {
            desk,
            id: format!("run:{session}"),
            name: "Pelorus".to_string(),
            run: Some(desk.state.borrow().stops),
        }
    }

    /// Whether a person has stopped this agent.
    pub fn stopped(&self) -> bool {
        self.is_stopped(&self.desk.state.borrow())
    }

    fn patience(&self) -> Duration {
        if self.run.is_some() {
            RUN_PATIENCE
        } else {
            PATIENCE
        }
    }

    fn is_stopped(&self, state: &State) -> bool {
        match self.run {
            Some(began) => state.stops > began,
            None => state.stopped,
        }
    }

    /// Take the turn of one call, which `acts` or only reads, or the sentence it is refused with.
    pub async fn begin(&self, acts: bool) -> Result<Turn, String> {
        self.enter(acts, true).await
    }

    /// Begin a call that only waits for the screen, which others are carried out beside: it would
    /// hold them up for as long as it likes. A pause and a stop hold for it as for any other.
    pub async fn begin_beside(&self) -> Result<Turn, String> {
        self.enter(false, false).await
    }

    async fn enter(&self, acts: bool, alone: bool) -> Result<Turn, String> {
        let desk = self.desk;
        let call = Call::enter(self);
        let mut state = desk.state.subscribe();
        let deadline = Instant::now() + self.patience();
        let mut one = None;
        let mut gave_way = false;
        loop {
            let paused = {
                let state = state.borrow_and_update();
                if self.is_stopped(&state) {
                    return Err(STOPPED.to_string());
                }
                state.paused
            };
            let person = desk.person_there().filter(|_| acts);
            if !paused && person.is_none() {
                if gave_way {
                    return Err(GAVE_WAY.to_string());
                }
                // Whoever held the turn before may have held it for long, so the rest is asked again
                // once it is here.
                let one_taken = one.take();
                if one_taken.is_some() || !alone {
                    return Ok(Turn {
                        agent: self.clone(),
                        began: desk.epoch.elapsed(),
                        one: one_taken.map(Arc::new),
                        _call: call,
                    });
                }
                let next = desk.acting.lock();
                tokio::pin!(next);
                one = loop {
                    tokio::select! {
                        one = &mut next => break Some(one),
                        _ = state.changed() => {
                            let state = state.borrow_and_update();
                            if state.paused || self.is_stopped(&state) {
                                break None;
                            }
                        }
                    }
                };
                continue;
            }
            one = None;
            gave_way |= person.is_some();
            call.waits(person.is_some());
            let now = Instant::now();
            if now >= deadline {
                return Err(if paused { PAUSED } else { BUSY }.to_string());
            }
            let until = person.map_or(deadline, |left| deadline.min(now + left));
            tokio::select! {
                _ = state.changed() => {}
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }
}

/// A call as the pages are told of it, for as long as it is under way.
struct Call {
    desk: &'static Desk,
    id: String,
    waiting: AtomicBool,
}

impl Call {
    fn enter(agent: &Agent) -> Call {
        let now = Instant::now();
        agent.desk.state.send_modify(|state| {
            state.present.retain(|present| present.at_work(now));
            match state.present.iter_mut().find(|p| p.id == agent.id) {
                Some(present) => present.calls += 1,
                None => {
                    log::info!(target: "pelorus", "{} is at work on the desktop", agent.name);
                    state.present.push(Present {
                        id: agent.id.clone(),
                        name: agent.name.clone(),
                        outside: agent.run.is_none(),
                        calls: 1,
                        waiting: 0,
                        seen: now,
                    });
                }
            }
        });
        Call {
            desk: agent.desk,
            id: agent.id.clone(),
            waiting: AtomicBool::new(false),
        }
    }

    /// Whether the call waits for a person now.
    fn waits(&self, waits: bool) {
        if self.waiting.swap(waits, Ordering::Relaxed) == waits {
            return;
        }
        self.with(|present| {
            if waits {
                present.waiting += 1;
            } else {
                present.waiting -= 1;
            }
        });
    }

    fn with(&self, change: impl FnOnce(&mut Present)) {
        self.desk.state.send_modify(|state| {
            if let Some(present) = state.present.iter_mut().find(|p| p.id == self.id) {
                change(present);
            }
        });
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.waits(false);
        self.with(|present| {
            present.calls -= 1;
            present.seen = Instant::now();
        });
    }
}

/// Holds the turn while a part of its call is carried out; none is held by a call beside others.
pub type Part = Option<Arc<MutexGuard<'static, ()>>>;

/// The turn of one call: no other is carried out while it is held, but for those that only wait
/// ([`Agent::begin_beside`]).
pub struct Turn {
    agent: Agent,
    began: Duration,
    one: Part,
    _call: Call,
}

impl Turn {
    /// Taken along by what cannot be ended on its way, which holds the turn until it is over.
    pub fn part(&self) -> Part {
        self.one.clone()
    }

    /// Whether the next part of the call may be carried out, once a pause is over, or why not.
    pub async fn go_on(&self) -> Result<(), &'static str> {
        self.resumed(PAUSED_PART_WAY).await?;
        let person = self.agent.desk.person.load(Ordering::Relaxed);
        if Duration::from_millis(person) > self.began {
            return Err(TAKEN_OVER);
        }
        Ok(())
    }

    /// Holds the answer of a call that is done back for as long as the agents are paused.
    pub async fn held(&self) -> Result<(), &'static str> {
        self.resumed(PAUSED_AFTER).await
    }

    /// Resolves as soon as the agents are not paused, or with `why` where that takes too long.
    async fn resumed(&self, why: &'static str) -> Result<(), &'static str> {
        let mut state = self.agent.desk.state.subscribe();
        let deadline = Instant::now() + self.agent.patience();
        loop {
            {
                let state = state.borrow_and_update();
                if self.agent.is_stopped(&state) {
                    return Err(STOPPED);
                }
                if !state.paused {
                    return Ok(());
                }
            }
            tokio::select! {
                _ = state.changed() => {}
                () = tokio::time::sleep_until(deadline) => return Err(why),
            }
        }
    }

    /// Resolves once a person stops the agents, with what the call is then answered.
    pub async fn stopped(&self) -> &'static str {
        let mut state = self.agent.desk.state.subscribe();
        while !self.agent.is_stopped(&state.borrow_and_update()) {
            if state.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        STOPPED
    }
}

/// What the pages are told, and when it next changes by itself.
fn status(state: &State, now: Instant) -> (Json, Option<Instant>) {
    let present: Vec<&Present> = state.present.iter().filter(|p| p.at_work(now)).collect();
    let run = present.iter().any(|p| !p.outside);
    let word = if state.stopped && !run {
        "stopped"
    } else if state.paused {
        "paused"
    } else if present.is_empty() {
        "none"
    } else if present.iter().any(|p| p.waiting > 0) {
        "waiting"
    } else {
        "working"
    };
    let mut names: Vec<&str> = present.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let again = present
        .iter()
        .filter(|p| p.calls == 0)
        .map(|p| p.seen + LINGER)
        .min();
    (json!({"state": word, "names": names}), again)
}

/// What a page that joins is told, none where no agent is at work and nothing holds one back.
pub fn pending_announcement() -> Option<(String, Json)> {
    let (payload, _) = status(&DESK.state.borrow(), Instant::now());
    (payload["state"] != "none").then(|| (KIND.to_string(), payload))
}

/// Tell the pages through `announce` of each change of who is at work.
pub async fn tell(announce: impl Fn(&str, Json)) {
    tell_of(&DESK, announce).await;
}

async fn tell_of(desk: &Desk, announce: impl Fn(&str, Json)) {
    let mut state = desk.state.subscribe();
    let mut told = status(&State::default(), Instant::now()).0;
    loop {
        let (payload, again) = status(&state.borrow_and_update(), Instant::now());
        if payload != told {
            announce(KIND, payload.clone());
            told = payload;
        }
        let lapses = async {
            match again {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = state.changed() => if changed.is_err() { return },
            () = lapses => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn desk() -> &'static Desk {
        Box::leak(Box::new(Desk::new()))
    }

    fn outside(desk: &'static Desk) -> Agent {
        Agent::outside_at(desk, "a1".into(), "Helper".into())
    }

    #[tokio::test(start_paused = true)]
    async fn an_agent_waits_for_a_person_and_then_looks_again() {
        let desk = desk();
        let agent = outside(desk);
        desk.person_acted();
        assert!(agent.begin(false).await.is_ok(), "a look disturbs nobody");
        let began = Instant::now();
        assert_eq!(agent.begin(true).await.err().unwrap(), GAVE_WAY);
        assert!(began.elapsed() >= QUIET && began.elapsed() < QUIET * 2);
        assert!(agent.begin(true).await.is_ok(), "the desktop is free");
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_is_answered_while_the_person_stays() {
        let desk = desk();
        desk.person_acted();
        let typing = async {
            loop {
                desk.person_acted();
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        let agent = outside(desk);
        tokio::select! {
            () = typing => {}
            refused = agent.begin(true) => assert_eq!(refused.err().unwrap(), BUSY),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_a_call_until_the_person_lets_it_go_on() {
        let desk = desk();
        let agent = outside(desk);
        desk.control(Control::Pause);
        let held = tokio::spawn(async move { agent.begin(false).await.map(|_| ()) });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!held.is_finished());
        desk.control(Control::Resume);
        assert_eq!(held.await.unwrap(), Ok(()));
        desk.control(Control::Pause);
        assert_eq!(outside(desk).begin(false).await.err().unwrap(), PAUSED);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_what_is_under_way_and_holds_agents_from_outside() {
        let desk = desk();
        let (agent, run) = (outside(desk), Agent::run_at(desk, "s"));
        let turn = agent.begin(true).await.unwrap();
        let waiting = tokio::spawn({
            let run = run.clone();
            async move { run.begin(true).await.map(|_| ()) }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        desk.control(Control::Stop);
        assert_eq!(turn.stopped().await, STOPPED);
        assert_eq!(turn.go_on().await, Err(STOPPED));
        assert_eq!(waiting.await.unwrap(), Err(STOPPED.to_string()));
        drop(turn);
        assert!(run.stopped());
        assert!(agent.begin(false).await.is_err(), "until it is let go on");
        let next = Agent::run_at(desk, "s");
        assert!(next.begin(true).await.is_ok(), "a person began this one");
        desk.control(Control::Resume);
        assert!(agent.begin(true).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_of_a_run_alone_holds_nothing_afterwards() {
        let desk = desk();
        drop(Agent::run_at(desk, "s").begin(true).await);
        desk.control(Control::Stop);
        assert!(outside(desk).begin(true).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_person_who_takes_over_ends_the_rest_of_a_call() {
        let desk = desk();
        let turn = outside(desk).begin(true).await.unwrap();
        assert_eq!(turn.go_on().await, Ok(()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        desk.person_acted();
        assert_eq!(turn.go_on().await, Err(TAKEN_OVER));
        assert_eq!(turn.held().await, Ok(()), "what was done is told");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_a_call_that_is_on_its_way() {
        let desk = desk();
        let turn = outside(desk).begin(true).await.unwrap();
        for person_acts in [false, true] {
            desk.control(Control::Pause);
            let began = Instant::now();
            let resume = async {
                tokio::time::sleep(Duration::from_secs(9)).await;
                if person_acts {
                    desk.person_acted();
                }
                desk.control(Control::Resume);
            };
            let (next, held, ()) = tokio::join!(turn.go_on(), turn.held(), resume);
            assert!(began.elapsed() >= Duration::from_secs(9));
            let wanted = if person_acts { Err(TAKEN_OVER) } else { Ok(()) };
            assert_eq!((next, held), (wanted, Ok(())));
        }
        desk.control(Control::Pause);
        assert_eq!(turn.go_on().await, Err(PAUSED_PART_WAY));
        assert_eq!(turn.held().await, Err(PAUSED_AFTER));
    }

    #[tokio::test(start_paused = true)]
    async fn no_call_begins_before_the_last_part_of_another_is_over() {
        let desk = desk();
        let turn = outside(desk).begin(true).await.unwrap();
        let part = turn.part();
        drop(turn);
        let next = tokio::spawn(async move { outside(desk).begin(true).await.is_ok() });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!next.is_finished());
        drop(part);
        assert!(next.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_only_waits_holds_nobody_up_and_is_stopped_like_any() {
        let desk = desk();
        let watching = outside(desk).begin_beside().await.unwrap();
        let acting = outside(desk).begin(true).await.unwrap();
        let beside = outside(desk).begin_beside().await;
        assert!(beside.is_ok(), "nor is it held up itself");
        drop(acting);
        desk.control(Control::Stop);
        assert_eq!(watching.stopped().await, STOPPED);
        assert!(outside(desk).begin_beside().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_pages_are_told_who_is_at_work_and_when_nobody_is() {
        let desk = desk();
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        tokio::spawn(tell_of(desk, move |kind, payload| {
            assert_eq!(kind, KIND);
            heard.lock().unwrap().push(payload);
        }));
        tokio::time::sleep(Duration::from_millis(1)).await;
        for _ in 0..3 {
            drop(outside(desk).begin(true).await);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        desk.control(Control::Pause);
        tokio::time::sleep(Duration::from_secs(1)).await;
        desk.control(Control::Resume);
        tokio::time::sleep(LINGER * 2).await;
        let told = told.lock().unwrap();
        let states: Vec<&str> = told.iter().map(|t| t["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["working", "paused", "working", "none"]);
        assert_eq!(told[0]["names"], json!(["Helper"]));
        assert_eq!(told[3]["names"], json!([]));
    }
}
