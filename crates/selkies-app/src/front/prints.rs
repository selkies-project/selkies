/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the controller does with the session's printed documents, by the rule of
//! [`printing`](crate::printing).
//!
//! The question about them is a notice with an open button and a mark that closes it, which is the no.
//! All that wait are listed among the session's files as well, at the top folder, where each is taken
//! by itself. A document that is here is handed to the system's viewer. What is said of documents is
//! one notice of each kind, however many there are.

use std::path::{Path, PathBuf};
use std::time::Instant;

use selkies_ui::state::{FileEntry, PageNotice, ToastLevel};
use serde_json::{Value, json};

use super::{FrontController, SessionUpdate};
use crate::consent;
use crate::printing::{self, Answered, NotTaken, Question, Step, Word};
use crate::standing::{self, Server};
use crate::viewer::open_document;

/// What is said of the documents and files of a session, each kind in one notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Said {
    PrintKept,
    PrintWaits,
    PrintRefused,
    PrintFailed,
    PrintNotOpened,
    CopyRefused,
}

impl Said {
    /// How grave it is, and the string it is said with.
    fn words(self) -> (ToastLevel, &'static str) {
        match self {
            Self::PrintKept => (ToastLevel::Success, ""),
            Self::PrintWaits => (ToastLevel::Info, "client.printsWait"),
            Self::PrintRefused | Self::CopyRefused => (ToastLevel::Warn, "client.failed"),
            Self::PrintFailed => (ToastLevel::Error, "client.failed"),
            Self::PrintNotOpened => (ToastLevel::Warn, "client.printNotOpened"),
        }
    }
}

/// What the question's notice is known by, before the question's number.
const NOTICE: &str = "print:";
/// What a document that waits is known by among the session's files, before its number: no path of a
/// file there begins so.
const FILE: &str = "//print/";

/// A file as a notice shows it: its name first, as what is too long for the notice is cut off.
pub(super) fn placed(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let folder = path.parent().unwrap_or(path);
    // One the system put where its user said has its name alone.
    if folder.as_os_str().is_empty() {
        return name.into_owned();
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    if crate::kept_phone::is_kept(path) {
        return format!("{name} ({})", crate::kept_phone::FOLDER);
    }
    format!("{name} ({})", folder.display())
}

impl FrontController {
    /// Says something of a kind, in the place of what was last said of it, with how often it was where
    /// that notice still shows.
    pub(super) fn say_once(&mut self, kind: Said, about: &str) {
        let (level, key) = kind.words();
        let last = self.said.get(&kind).copied();
        let toasts = &mut self.ui.state.toasts;
        let shows = last.filter(|(id, _)| toasts.iter().any(|toast| toast.id == *id));
        let times = shows.map_or(1, |(_, times)| times + 1);
        toasts.retain(|toast| shows.is_none_or(|(id, _)| toast.id != id));
        let about = if times > 1 {
            format!("{about} ({times})")
        } else {
            about.to_owned()
        };
        if key.is_empty() {
            self.ui.state.push_toast(level, about, 5_000);
        } else {
            self.notice(level, key, &about);
        }
        if let Some(toast) = self.ui.state.toasts.last() {
            self.said.insert(kind, (toast.id, times));
        }
        self.ui.mark_dirty();
    }

    /// The server of this session, where a word of the user's can stand for it.
    pub(super) fn server(&self) -> Option<Server> {
        Server::of(&self.session.as_ref()?.config)
    }

    /// Whether the user can be offered to let in all that this server prints: it is one that no other
    /// can pass for, and documents come by themselves at all.
    #[must_use]
    pub fn may_print_always(&self) -> bool {
        consent::PRINTS.granted(&self.ui.state.settings) && self.server().is_some()
    }

    /// Whether what this server prints comes and opens by itself, by its user's word.
    #[must_use]
    pub fn prints_always(&self) -> bool {
        self.server()
            .is_some_and(|server| self.vault.takes_prints_of(&server))
    }

    /// The printed documents the user is asked about, until they are answered for.
    #[must_use]
    pub fn print_question(&self) -> Option<Question> {
        self.printing.question()
    }

    /// Takes the next printed document, or asks about those that wait, and shows what is asked and what
    /// waits. Returns whether something else shows than before.
    pub(super) fn print_next(&mut self) -> bool {
        let settings = &self.ui.state.settings;
        let word = match (
            consent::PRINTS.allowed(settings),
            consent::PRINTS.wanted(settings),
        ) {
            (false, _) => Word::Never,
            (true, false) => Word::Waits,
            (true, true) if self.prints_always() => Word::Always,
            (true, true) => Word::Asks,
        };
        match self.printing.step(word, Instant::now()) {
            Step::Rest => {}
            Step::Tell => self.say_once(Said::PrintWaits, ""),
            Step::Take { document, unasked } => {
                let other = self.vault.data_dir().join("printed");
                let server = self.server().filter(|_| unasked);
                let task = self.with_http_of(server.as_ref(), |http| async move {
                    let taken = printing::take_printed(&http, &document, other).await;
                    let taken = taken.map_err(|e| NotTaken::of(&e, unasked));
                    Some(SessionUpdate::PrintTaken(taken))
                });
                match task {
                    Some(task) => self.printing.begun(task),
                    None => self.printing.done(None),
                }
            }
        }
        let listed = self.list_prints();
        self.show_question() || listed
    }

    /// Shows the question that stands, and takes one away that does not; returns whether that is
    /// something else than before.
    fn show_question(&mut self) -> bool {
        let words = self.ui.state.translator();
        let always = if self.may_print_always() {
            words.t("client.printsAlways")
        } else {
            ""
        };
        let notice = self.printing.question().map(|question| PageNotice {
            id: format!("{NOTICE}{}", question.id),
            level: ToastLevel::Info,
            message: format!("{}: {}", words.t("sections.printing.title"), question.about),
            action: words.t("sections.printing.openButton").to_owned(),
            always: always.to_owned(),
            closable: true,
            ..PageNotice::default()
        });
        let notices = &mut self.ui.state.page_notices;
        let before = notices.iter().find(|notice| notice.id.starts_with(NOTICE));
        if before == notice.as_ref() {
            return false;
        }
        notices.retain(|notice| !notice.id.starts_with(NOTICE));
        notices.extend(notice);
        self.ui.mark_dirty();
        true
    }

    /// Lists the documents that wait among the session's files, where its top folder is shown; returns
    /// whether they are others than before.
    pub(super) fn list_prints(&mut self) -> bool {
        let kind = self.ui.state.translator().t("sections.printing.title");
        let kind = kind.to_owned();
        let files = &mut self.ui.state.files;
        let top = files.cwd.trim_matches('/').is_empty();
        let waiting = self.printing.waiting().filter(|_| top);
        let waiting: Vec<FileEntry> = waiting
            .map(|(number, name, size)| FileEntry {
                name,
                path: format!("{FILE}{number}"),
                is_dir: false,
                size,
                mtime: kind.clone(),
            })
            .collect();
        let is_print = |entry: &&FileEntry| entry.path.starts_with(FILE);
        if files.entries.iter().filter(is_print).eq(waiting.iter()) {
            return false;
        }
        files.entries.retain(|entry| !is_print(&entry));
        files.entries.extend(waiting);
        self.ui.mark_dirty();
        true
    }

    /// Takes the document a path among the session's files stands for; returns whether it does.
    pub(super) fn pick_print(&mut self, path: &str) -> bool {
        let Some(number) = path.strip_prefix(FILE) else {
            return false;
        };
        if let Ok(number) = number.parse() {
            self.printing.pick(number);
            self.print_next();
        }
        true
    }

    /// Ends what the session was giving, with its question.
    pub(super) fn end_prints(&mut self) {
        self.printing.begin("");
        self.list_prints();
        self.show_question();
    }

    /// Takes in a button of a notice, where it is the question's.
    pub(super) fn answer_print_notice(&mut self, notice: &str, answer: &str) {
        let id = notice.strip_prefix(NOTICE);
        if let Some(id) = id.and_then(|id| id.parse::<u64>().ok()) {
            self.answer_prints(&json!({"id": id, "answer": answer}));
        }
    }

    /// Takes in the user's answer about printed documents, `open`, `always`, or `later`.
    pub(super) fn answer_prints(&mut self, value: &Value) {
        let id = value.get("id").and_then(Value::as_u64);
        let answer = value.get("answer").and_then(Value::as_str);
        let (Some(id), Some(answer @ ("open" | "always" | "later"))) = (id, answer) else {
            return;
        };
        let answered = self.printing.answer(id, answer != "later", Instant::now());
        // An answer to a question of another session is no word about this one's server.
        if answered == Answered::Heard && answer == "always" {
            self.set_prints_always(true);
        }
        self.print_next();
    }

    /// Lets in all that this server prints, once it has shown that it is the one the word is kept for,
    /// or has the user asked again.
    pub(super) fn set_prints_always(&mut self, always: bool) {
        let Some(session) = &self.session else { return };
        if !always {
            if let Some(address) = standing::address_of(&session.config.endpoint) {
                self.ask_about_prints_of(&address);
            }
        } else if let Some(server) = self.server() {
            self.with_http_of(Some(&server.clone()), |http| async move {
                let shown = http.status().await.map(|_| server);
                let shown = shown.map_err(|e| NotTaken::of(&e, true));
                Some(SessionUpdate::LetPrint(shown))
            });
        }
    }

    /// Has the user asked again about what the server at `address` prints.
    pub(super) fn ask_about_prints_of(&mut self, address: &str) {
        if let Err(err) = self.vault.ask_about_prints_of(address) {
            self.say_once(Said::PrintFailed, &err.to_string());
        }
    }

    /// Keeps the word for a server that has shown that it is the one it is for.
    pub(super) fn let_print(&mut self, shown: Result<Server, NotTaken>) {
        let kept = shown.and_then(|server| {
            let kept = self.vault.take_prints_of(server);
            kept.map_err(|err| NotTaken::Failed(err.to_string()))
        });
        if let Err(why) = kept {
            self.say_not_taken(&why);
        }
        self.print_next();
    }

    /// Takes in how the document on its way ended, and has it opened where it is here.
    pub(super) fn take_in_print(&mut self, taken: Result<Option<(PathBuf, u64)>, NotTaken>) {
        let came = taken.as_ref().ok();
        let came = came.map(|taken| taken.as_ref().map_or(0, |(_, came)| *came));
        self.printing.done(came);
        match taken {
            Ok(Some((path, _))) => {
                self.say_once(Said::PrintKept, &placed(&path));
                self.view(path);
            }
            Ok(None) => {}
            Err(why) => self.say_not_taken(&why),
        }
        self.print_next();
    }

    /// Says that a document that is here was not opened.
    pub(super) fn say_not_opened(&mut self, path: &Path) {
        self.say_once(Said::PrintNotOpened, &placed(path));
    }

    fn say_not_taken(&mut self, why: &NotTaken) {
        match why {
            NotTaken::Failed(why) => self.say_once(Said::PrintFailed, why),
            NotTaken::AnotherServer => {
                let words = self.ui.state.translator().t("client.printOtherServer");
                self.say_once(Said::PrintFailed, words);
            }
        }
    }

    /// Hands a document to the system's viewer, on a thread that nothing waits for as the program ends.
    fn view(&self, path: PathBuf) {
        let Some(session) = &self.session else { return };
        let tx = session.update_tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = open_document(&path) {
                log::warn!(target: "files", "{} was not opened: {e}", path.display());
                let _ = tx.blocking_send(SessionUpdate::NotOpened(path));
            }
        });
    }
}
