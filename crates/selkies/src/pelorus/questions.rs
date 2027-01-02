/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an agent from outside asks the person at the desktop: a yes before something hard to undo
//! (`confirm`), and to do what only a person should, as signing in (`request_help`).
//!
//! The question shows in the pages of the session's controllers ([`super::presence`]), which have a
//! yes and a no for it and nothing to type into: a password or a code goes into the desktop, by the
//! person's own hand, and never through an agent's tool. So no answer holds a secret. What is asked
//! is a stranger's text: it is held to one short line ([`asked_text`]), and a page shows it as
//! plain words, quoted, apart from its own.
//!
//! An agent has one question at a time, which it therefore need not name. A call waits for the
//! answer as long as a client commonly has patience for, then says that there is none yet, and
//! `check_answer` waits on. The answer repeats the question, and is told again to who asks again,
//! until the next question or [`ANSWER_TIME`] after it came. A question that nobody answers in that
//! time is over, which counts as a no.

use std::time::Duration;

use serde_json::Value as Json;
use tokio::time::Instant;

use super::credentials::written_line;
use super::presence::{self, Agent, PATIENCE};
use super::tools::Output;

/// How long a question waits for an answer, and an answer for its agent, as a file dialog does.
const ANSWER_TIME: Duration = Duration::from_secs(15 * 60);

/// The most characters of a question. A longer one is refused, as what is cut off it could be what
/// matters.
const TEXT_MOST: usize = 240;

/// What an agent wants of the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A yes or a no.
    Confirm,
    /// To do something at the desktop, and to say that it is done.
    Help,
}

impl Kind {
    /// What the pages and the audit trail know it by.
    pub(super) const fn word(self) -> &'static str {
        match self {
            Kind::Confirm => "confirm",
            Kind::Help => "help",
        }
    }
}

/// One question, and its answer once there is one.
#[derive(Clone, Debug)]
pub(super) struct Question {
    /// A random number, so that an answer to a question of before finds none.
    pub(super) id: String,
    pub(super) kind: Kind,
    pub(super) text: String,
    /// When the question, or its answer, is over.
    over: Instant,
    answer: Option<(bool, Instant)>,
}

impl Question {
    pub(super) fn new(kind: Kind, text: String) -> Question {
        Question {
            id: format!("{:016x}", rand::random::<u64>()),
            kind,
            text,
            over: Instant::now() + ANSWER_TIME,
            answer: None,
        }
    }

    pub(super) const fn over(&self) -> Instant {
        self.over
    }

    /// Whether the person has yet to answer it.
    pub(super) fn waits(&self, now: Instant) -> bool {
        self.answer.is_none() && self.is_kept(now)
    }

    pub(super) fn is_kept(&self, now: Instant) -> bool {
        now < self.over
    }

    pub(super) fn is_same(&self, other: &Question) -> bool {
        (self.kind, &self.text) == (other.kind, &other.text)
    }

    pub(super) fn answer(&mut self, yes: bool) {
        let now = Instant::now();
        self.answer = Some((yes, now));
        self.over = now + ANSWER_TIME;
    }

    #[cfg(test)]
    pub(super) fn answered(&self) -> Option<bool> {
        self.answer.map(|(yes, _)| yes)
    }

    /// What its agent is told now.
    fn told(&self, now: Instant) -> String {
        let text = &self.text;
        let Some((yes, at)) = self.answer else {
            if !self.is_kept(now) {
                return format!(
                    "Nobody answered \"{text}\" in {} minutes, so it is over. Take that as a no.",
                    ANSWER_TIME.as_secs() / 60
                );
            }
            let left = (self.over - now).as_secs().div_ceil(60);
            let there = if presence::anyone_there() {
                ""
            } else {
                " Nobody has the desktop open now; the question shows to who opens it."
            };
            return format!(
                "The user has not answered \"{text}\" yet.{there} It waits {left} more minutes. Call \
                 `check_answer` to wait on, and do nothing that hangs on it until then."
            );
        };
        let ago = (now - at).as_secs();
        match (self.kind, yes) {
            (Kind::Confirm, true) => {
                format!("The user said yes to \"{text}\", {ago} seconds ago.")
            }
            (Kind::Confirm, false) => {
                format!("The user said no to \"{text}\", {ago} seconds ago. Do not do it.")
            }
            (Kind::Help, true) => format!(
                "The user says that this is done: \"{text}\", {ago} seconds ago. Look again before you go \
                 on."
            ),
            (Kind::Help, false) => {
                format!("The user will not do this: \"{text}\", {ago} seconds ago.")
            }
        }
    }
}

/// What an agent asks as the person is shown it: one line of no more than [`TEXT_MOST`] characters,
/// each run of spaces and line ends one space, without what only steers how a line is written.
fn asked_text(args: &Json, name: &str) -> Result<String, String> {
    let given = args.get(name).and_then(Json::as_str).unwrap_or("");
    if given.len() > TEXT_MOST * 16 {
        return Err(too_long(name));
    }
    let spaced = given.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = written_line(&spaced);
    if text.is_empty() {
        return Err(format!("`{name}` is required"));
    }
    if text.chars().count() > TEXT_MOST {
        return Err(too_long(name));
    }
    Ok(text)
}

fn too_long(name: &str) -> String {
    format!("`{name}` is shown to the user whole, so keep it to {TEXT_MOST} characters.")
}

/// Whether the tool `name` is one of these.
pub(super) fn is_one(name: &str) -> bool {
    matches!(name, "confirm" | "request_help" | "check_answer")
}

/// Carries out the tool `name`, one of these, for `agent`, whose call is under way.
pub(super) async fn call(name: &str, args: &Json, agent: &Agent) -> Output {
    let (kind, field) = match name {
        "confirm" => (Kind::Confirm, "question"),
        "request_help" => (Kind::Help, "what"),
        _ if args.get("withdraw").and_then(Json::as_bool) == Some(true) => {
            return Output::ok(if agent.withdraw() {
                "The question is taken back. It has no answer, so do not do what it was about."
            } else {
                "No question of yours was waiting."
            });
        }
        _ => return heard(agent).await,
    };
    let asked = asked_text(args, field).map(|text| Question::new(kind, text));
    match asked.and_then(|asked| Ok(agent.ask(asked)?)) {
        Ok(()) => heard(agent).await,
        Err(why) => Output::fail(why),
    }
}

/// Waits for the answer to the question `agent` has, and says what there is.
async fn heard(agent: &Agent) -> Output {
    // Kept beside the wait, which ends as the question is gone.
    let Some(asked) = agent.question() else {
        return Output::fail("You have asked the user nothing, or its answer is long over.");
    };
    let _ = tokio::time::timeout(PATIENCE, agent.heard()).await;
    let now = Instant::now();
    match agent.question().filter(|now| now.id == asked.id) {
        Some(asked) => Output::ok(asked.told(now)),
        None if asked.is_kept(now) => Output::fail(
            "The question was taken back. It has no answer, so do not do what it was about.",
        ),
        None => Output::ok(asked.told(now)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_question_is_one_short_line_or_none() {
        let text = |text: &str| asked_text(&json!({"question": text}), "question");
        assert_eq!(text("  Delete\r\n\n  this? ").unwrap(), "Delete this?");
        assert_eq!(text("a\u{202e}b\u{200b}c\u{1b}[1m").unwrap(), "abc[1m");
        assert_eq!(text("<b>Hi</b>").unwrap(), "<b>Hi</b>", "words as they are");
        assert!(text("").is_err() && text("\u{200b} \n").is_err());
        assert!(asked_text(&json!({"question": 1}), "question").is_err());
        assert!(text(&"가".repeat(TEXT_MOST)).is_ok());
        assert!(text(&"x".repeat(TEXT_MOST + 1)).is_err(), "none is cut");
        assert!(text(&" ".repeat(1_000_000)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_repeats_what_it_is_to() {
        for (kind, yes, words) in [
            (Kind::Confirm, true, "said yes to \"Go?\""),
            (Kind::Confirm, false, "Do not do it"),
            (Kind::Help, true, "Look again"),
            (Kind::Help, false, "will not do this"),
        ] {
            let mut asked = Question::new(kind, "Go?".into());
            let told = asked.told(Instant::now());
            assert!(
                told.contains("has not answered") && told.contains("15 more"),
                "{told}"
            );
            asked.answer(yes);
            tokio::time::sleep(Duration::from_secs(7)).await;
            let told = asked.told(Instant::now());
            assert!(
                told.contains(words) && told.contains("7 seconds ago"),
                "{told}"
            );
        }
        let asked = Question::new(Kind::Confirm, "Go?".into());
        tokio::time::sleep(ANSWER_TIME).await;
        assert!(asked.told(Instant::now()).contains("as a no"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_waits_for_the_answer_and_a_later_one_collects_it() {
        let agent = Agent::outside("questions", "Q");
        let ask = async |name: &str, args: Json| {
            let _turn = agent.begin_beside().await.unwrap();
            call(name, &args, &agent).await
        };
        assert!(
            ask("check_answer", json!({})).await.failed,
            "none was asked"
        );
        let asked = json!({"question": "Delete it?"});
        let began = Instant::now();
        let pending = ask("confirm", asked).await;
        assert!(pending.text.contains("has not answered") && !pending.failed);
        assert!(began.elapsed() >= PATIENCE && began.elapsed() < PATIENCE * 2);
        let id = agent.question().unwrap().id;
        let later = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            presence::answer(&id, true);
        };
        let (answer, ()) = tokio::join!(ask("check_answer", json!({})), later);
        assert!(
            answer.text.contains("said yes to \"Delete it?\""),
            "{}",
            answer.text
        );
        let again = ask("check_answer", json!({})).await;
        assert!(
            again.text.contains("said yes"),
            "its client may have lost it"
        );

        let taken = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            ask("check_answer", json!({"withdraw": true})).await
        };
        let (help, taken) = tokio::join!(ask("request_help", json!({"what": "Sign in"})), taken);
        assert!(help.failed && !taken.failed, "{help:?} {taken:?}");
    }
}
