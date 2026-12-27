/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The agents at work on the session's desktop, as the server tells its controllers of them, and what
//! the user asks of them: to pause, to go on, or to stop. The server's answer is what it tells next.

use selkies_ui::state::{AGENTS_NOTICE, PageNotice};
use serde_json::Value;

use super::FrontController;
use crate::keep::cut;

/// How many agents are named, and with how many bytes each.
const NAMED: usize = 3;
const LONGEST: usize = 60;

impl FrontController {
    /// Says who is at work, for as long as anyone is or is held back from it.
    pub(super) fn hear_agents(&mut self, message: &Value) -> bool {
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
            _ => return self.end_agents(),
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
        let notices = &mut self.ui.state.page_notices;
        match notices.iter_mut().find(|held| held.id == AGENTS_NOTICE) {
            Some(standing) => *standing = notice,
            None => notices.push(notice),
        }
        self.ui.mark_dirty();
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

    /// Takes the notice away, as nobody is at work or the session is over.
    pub(super) fn end_agents(&mut self) -> bool {
        let notices = &mut self.ui.state.page_notices;
        let before = notices.len();
        notices.retain(|notice| notice.id != AGENTS_NOTICE);
        let changed = notices.len() != before;
        if changed {
            self.ui.mark_dirty();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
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
}
