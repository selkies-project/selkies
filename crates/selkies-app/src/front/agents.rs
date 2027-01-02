/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The agents at work on the session's desktop, as the server tells its controllers of them, and what
//! the user asks of them: to pause, to go on, or to stop. The server's answer is what it tells next.
//!
//! What one of them asks the user is a notice of its own, with the agent's words apart from the
//! client's, and its buttons answer it. They count as the other notices' do, once they have been in
//! their place for a moment ([`super::offers`]), and no key presses one.

use selkies_ui::state::{AGENT_QUESTION, AGENTS_NOTICE, PageNotice};
use serde_json::Value;

use super::FrontController;
use crate::keep::cut;

/// How many agents are named, and with how many bytes each.
const NAMED: usize = 3;
const LONGEST: usize = 60;

impl FrontController {
    /// Says who is at work, and what one of them asks.
    pub(super) fn hear_agents(&mut self, message: &Value) -> bool {
        let asks = self.hear_question(message.get("question"));
        self.hear_who_works(message) || asks
    }

    /// Shows the question there is, or takes the one before away.
    fn hear_question(&mut self, question: Option<&Value>) -> bool {
        let word = |key: &str| question?.get(key)?.as_str();
        let asked = word("id").zip(word("name")).zip(word("text"));
        let Some(((id, name), text)) = asked else {
            self.agent_asks.clear();
            return self.take_notice(AGENT_QUESTION);
        };
        if id == self.agent_asks {
            return false;
        }
        let (title, yes) = match word("kind") {
            Some("help") => ("pelorus.agentAsksHelp", "pelorus.agentDone"),
            _ => ("pelorus.agentAsks", "pelorus.agentYes"),
        };
        id.clone_into(&mut self.agent_asks);
        let t = self.ui.state.translator();
        let notice = PageNotice {
            id: AGENT_QUESTION.to_owned(),
            message: t.t_fmt(title, &[("name", cut(name, LONGEST))]),
            quote: text.to_owned(),
            note: t.t("pelorus.agentWrote").to_owned(),
            action: t.t(yes).to_owned(),
            other: t.t("pelorus.agentNo").to_owned(),
            ..PageNotice::default()
        };
        self.put_notice(notice);
        true
    }

    /// Puts a notice up, in the place of the one before it.
    fn put_notice(&mut self, notice: PageNotice) {
        let notices = &mut self.ui.state.page_notices;
        match notices.iter_mut().find(|held| held.id == notice.id) {
            Some(standing) => *standing = notice,
            None => notices.push(notice),
        }
        self.ui.mark_dirty();
    }

    /// Takes a notice away, and returns whether it was there.
    fn take_notice(&mut self, id: &str) -> bool {
        let notices = &mut self.ui.state.page_notices;
        let before = notices.len();
        notices.retain(|notice| notice.id != id);
        let changed = notices.len() != before;
        if changed {
            self.ui.mark_dirty();
        }
        changed
    }

    /// Answers the question there is, which stays until the server says that it is answered.
    pub(super) fn answer_agent(&self, yes: bool) {
        if !self.agent_asks.is_empty() {
            let answer = if yes { "yes" } else { "no" };
            self.send_control(format!("agent,{answer},{}", self.agent_asks));
        }
    }

    /// Says who is at work, for as long as anyone is or is held back from it.
    fn hear_who_works(&mut self, message: &Value) -> bool {
        let word = message.get("state").and_then(Value::as_str);
        let names = message.get("names").and_then(Value::as_array);
        let names = names.into_iter().flatten().filter_map(Value::as_str);
        let mut names: Vec<_> = names.map(|name| cut(name, LONGEST)).collect();
        if names.len() > NAMED {
            names.truncate(NAMED);
            names.push("…");
        }
        let names = names.join(", ");
        let t = self.ui.state.translator();
        let named = |key: &str| t.t_fmt(key, &[("names", &names)]);
        let (words, held) = match word {
            Some("working") => (named("pelorus.agentAtWork"), false),
            Some("waiting") => (named("pelorus.agentWaiting"), false),
            Some("paused") => (t.t("pelorus.agentsPaused").to_owned(), true),
            Some("stopped") => (t.t("pelorus.agentsStopped").to_owned(), true),
            _ => return self.take_notice(AGENTS_NOTICE),
        };
        let does = if held {
            "pelorus.agentsGoOn"
        } else {
            "pelorus.agentPause"
        };
        let notice = PageNotice {
            id: AGENTS_NOTICE.to_owned(),
            message: words,
            action: t.t(does).to_owned(),
            other: match word {
                Some("stopped") => String::new(),
                _ => t.t("pelorus.stop").to_owned(),
            },
            ..PageNotice::default()
        };
        self.agents_held = held;
        self.put_notice(notice);
        true
    }

    /// Asks of the agents what the notice's first button says, or its `other` one.
    pub(super) fn control_agents(&self, other: bool) {
        let asked = match (other, self.agents_held) {
            (true, _) => "stop",
            (false, true) => "resume",
            (false, false) => "pause",
        };
        self.send_control(format!("agent,{asked}"));
    }

    /// Takes the notices of them away, as the session is over.
    pub(super) fn end_agents(&mut self) {
        self.agent_asks.clear();
        self.take_notice(AGENTS_NOTICE);
        self.take_notice(AGENT_QUESTION);
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::input::{KeyCode, Modifiers, UiInput};
    use serde_json::json;

    use crate::front::SessionCommand;
    use crate::front::UiCommand;
    use crate::front::heard::tests::Desk;

    #[test]
    fn whoever_is_at_the_desktop_holds_the_agents_back() {
        let mut desk = Desk::new("agents");
        let hear = |desk: &mut Desk, state: &str, names: &[&str]| {
            let told = json!({"type": "agents", "state": state, "names": names});
            desk.front.handle_control_text(&told.to_string())
        };
        let notice = |desk: &Desk| {
            let notices = &desk.front.ui.state.page_notices;
            assert!(notices.len() < 2);
            let shown = notices.first();
            shown.map(|one| (one.message.clone(), one.action.clone(), one.other.clone()))
        };
        let asked = |desk: &mut Desk, command: UiCommand| {
            desk.front.execute_ui_command(command);
            let told = std::iter::from_fn(|| desk.told.try_recv().ok());
            let sent = told.filter_map(|command| match command {
                SessionCommand::SendControl(verb) => Some(verb),
                _ => None,
            });
            sent.collect::<Vec<_>>()
        };
        let press = || UiCommand::UsePageNotice("agents".to_owned());
        let stop = || UiCommand::OtherPageNotice("agents".to_owned());
        assert!(!hear(&mut desk, "none", &[]), "nobody was at work");
        assert!(hear(&mut desk, "working", &["Helper", "A/B"]));
        let (words, action, other) = notice(&desk).expect("a notice");
        assert_eq!(words, "An agent is at work: Helper, A/B");
        assert_eq!((action.as_str(), other.as_str()), ("Pause", "Stop"));
        assert_eq!(asked(&mut desk, press()), ["agent,pause"]);
        assert!(notice(&desk).is_some(), "it stays until the server says so");
        assert!(hear(&mut desk, "paused", &["Helper"]));
        assert_eq!(asked(&mut desk, press()), ["agent,resume"]);
        assert_eq!(asked(&mut desk, stop()), ["agent,stop"]);
        assert!(hear(&mut desk, "stopped", &[]));
        let (_, action, other) = notice(&desk).expect("a notice");
        assert_eq!((action.as_str(), other.as_str()), ("Let them go on", ""));
        assert!(hear(&mut desk, "waiting", &["a", "b", "c", "d"]));
        let (words, ..) = notice(&desk).expect("a notice");
        assert!(words.ends_with(": a, b, c, …"), "{words}");
        assert!(hear(&mut desk, "none", &[]));
        assert_eq!(notice(&desk), None);
    }

    #[test]
    fn a_question_of_an_agent_is_answered_by_its_buttons_alone() {
        let mut desk = Desk::new("agent-question");
        let hear = |desk: &mut Desk, question: serde_json::Value| {
            let told = json!({"type": "agents", "state": "working", "names": ["Helper"], "question": question});
            desk.front.handle_control_text(&told.to_string());
        };
        let question = |desk: &Desk| {
            let notices = &desk.front.ui.state.page_notices;
            notices
                .iter()
                .find(|one| one.id == "agent-question")
                .cloned()
        };
        let sent = |desk: &mut Desk| {
            let told = std::iter::from_fn(|| desk.told.try_recv().ok());
            let sent = told.filter_map(|command| match command {
                SessionCommand::SendControl(verb) if verb.starts_with("agent,") => Some(verb),
                _ => None,
            });
            sent.collect::<Vec<_>>()
        };
        let yes = || UiCommand::UsePageNotice("agent-question".to_owned());
        let no = || UiCommand::OtherPageNotice("agent-question".to_owned());
        let asked = json!({"id": "7f", "name": "Helper", "kind": "confirm", "text": "Delete it?"});
        hear(&mut desk, asked.clone());
        let shown = question(&desk).expect("a notice");
        assert_eq!(shown.quote, "Delete it?");
        assert!(shown.message.contains("Helper") && !shown.message.contains("Delete"));
        assert!(!shown.closable);
        for key in [KeyCode::Enter, KeyCode::Space] {
            let mods = Modifiers::default();
            desk.front.handle_ui_input(&UiInput::KeyPress { key, mods });
        }
        assert!(sent(&mut desk).is_empty(), "no key answers it");
        desk.front.execute_ui_command(yes());
        assert_eq!(sent(&mut desk), ["agent,yes,7f"]);
        hear(&mut desk, asked);
        assert!(question(&desk).is_some(), "until the server says so");
        hear(
            &mut desk,
            json!({"id": "80", "name": "Helper", "kind": "help", "text": "Sign in"}),
        );
        assert_eq!(question(&desk).expect("the next").action, "Done");
        desk.front.execute_ui_command(no());
        assert_eq!(sent(&mut desk), ["agent,no,80"]);
        hear(&mut desk, json!(null));
        assert_eq!(question(&desk), None);
        desk.front.execute_ui_command(yes());
        assert!(sent(&mut desk).is_empty(), "there is nothing to answer");
        assert_eq!(
            desk.front.ui.state.page_notices.len(),
            1,
            "who is at work stays"
        );
    }
}
