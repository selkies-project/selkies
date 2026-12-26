/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which printed documents of a session come to this device, and when its user is asked.
//!
//! A session tells of a document and holds it until somebody takes it, so nothing is fetched before
//! this device's user said yes: to the documents a question named, to one picked among the session's
//! files, where all that wait are listed, or to all that this server prints. A word about more than one
//! covers so many documents and bytes ([`MOST_DOCUMENTS`], [`MOST_BYTES`]) and then the user is asked
//! again, so that a server that prints without end fills no disk and opens no more viewers than that.
//! Those that wait are bounded as well, and come one at a time, each no larger than it was announced.
//! What is let go here is still in the session, which tells of it again on its next connection. The
//! server gives it to the first who asks, so one that another client has by then is no failure.
//!
//! A question stands until it is answered or its session ends. After a no there is none for a while
//! ([`HOLDS`]), and then only if more was printed. A user who does not want documents to come by
//! themselves at all is told once in a session that some wait.
//!
//! Each document gets a number as it is told of, and a question goes by the number of the last it
//! names: an answer to it reaches those up to there that still wait, and none that came later. The
//! numbers go on from one session to the next, so that no notice left from the last one names a
//! document of this. An answer given just as the question changed under the pointer counts for
//! nothing ([`READ`]).

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use selkies_client_core::ClientCoreError;
use selkies_client_core::http::{SelkiesHttpClient, Source};
use serde_json::Value;
use tokio::task::AbortHandle;

use crate::keep::{cut, downloads, local_name};
use crate::taken::{size_label, some_names, take_counted};

/// How many documents are taken after one word of the user's.
const MOST_DOCUMENTS: u32 = 30;
/// How many bytes the documents have in all that are taken after one word of the user's.
const MOST_BYTES: u64 = 1 << 30;
/// The most bytes of a document whose size the server did not say.
const MOST_UNTOLD: u64 = 256 << 20;
/// How many documents wait here.
const MOST_WAITING: usize = 100;
/// The longest name of a document before its ending, which a long one would be cut off with.
const LONGEST_STEM: usize = 190;
/// The longest name a document in a spool can have, in bytes.
const LONGEST_NAME: usize = 255;
/// How long a question stands before the next, where the server prints more than waits here.
const STANDS: Duration = Duration::from_secs(20);
/// How long a no holds for its server.
const HOLDS: Duration = Duration::from_secs(10 * 60);
/// How long a question is there before an answer can be one to it.
const READ: Duration = Duration::from_millis(500);
/// The fewest bytes that are to come in each [`SLOW`], below which a document only keeps the others
/// waiting: 16 KiB a second.
const FEWEST: u64 = 16 * 1024 * SLOW.as_secs();
const SLOW: Duration = Duration::from_secs(5 * 60);

/// A document in the session's spool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    /// Its name there, by which it is asked for.
    name: String,
    /// How many bytes the server says it has.
    size: Option<u64>,
}

impl Document {
    /// The most bytes it may have here.
    fn most(&self) -> u64 {
        self.size.unwrap_or(MOST_UNTOLD)
    }
}

/// What this device's user has said of the documents of this server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// None comes: the server does not let them.
    Never,
    /// They wait until one is picked, and nobody is asked.
    Waits,
    /// The user is asked.
    Asks,
    /// They come by themselves.
    Always,
}

/// What the user is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// What the answer names it by.
    pub id: u64,
    /// The first names, safe to show, and how much there is.
    pub about: String,
}

/// What is to be done next.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing, until something is told of, answered, or done.
    Rest,
    /// The user is to be told that documents wait.
    Tell,
    /// A document is to be taken.
    Take {
        document: Document,
        /// It comes by the word that stands for its server, and not by an answer about itself.
        unasked: bool,
    },
}

/// What an answer came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answered {
    /// Nothing it was about waits any more.
    Nothing,
    /// The question had only just changed.
    TooSoon,
    /// It was taken in.
    Heard,
}

#[derive(Debug)]
struct Waiting {
    number: u64,
    document: Document,
    /// Whether it did not get here before, so that the next try is the user's to begin.
    failed: bool,
    /// Whether the user picked it by itself.
    picked: bool,
}

/// The printed documents of a session.
#[derive(Debug)]
pub struct Printing {
    waiting: VecDeque<Waiting>,
    /// The one on its way, and the task that takes it.
    taking: Option<(Document, Option<AbortHandle>)>,
    /// The number given last.
    last: u64,
    /// The number up to which the user said yes.
    let_in: u64,
    /// The number up to which the user said no.
    refused: u64,
    /// What may still be taken after the user's last word.
    documents_left: u32,
    bytes_left: u64,
    /// The question that stands, and since when.
    asked: Option<(u64, Instant)>,
    /// Whether the user was told that documents wait.
    told: bool,
    /// Whether more was told of than there is room for, which is logged once.
    over: bool,
    /// The address of the session's server, and until when a no holds for which.
    server: String,
    held: BTreeMap<String, Instant>,
}

impl Default for Printing {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
            taking: None,
            last: 0,
            let_in: 0,
            refused: 0,
            documents_left: MOST_DOCUMENTS,
            bytes_left: MOST_BYTES,
            asked: None,
            told: false,
            over: false,
            server: String::new(),
            held: BTreeMap::new(),
        }
    }
}

impl Printing {
    /// Ends what is on its way and forgets the session's documents, for those of a session with
    /// `server`, or of none.
    pub fn begin(&mut self, server: &str) {
        if let Some((_, Some(task))) = self.taking.take() {
            task.abort();
        }
        *self = Self {
            last: self.last,
            server: server.to_owned(),
            held: std::mem::take(&mut self.held),
            ..Self::default()
        };
    }

    /// Takes in what a server's message says was printed.
    ///
    /// # Errors
    ///
    /// Where the document is too large to be taken, with what to tell the user of it.
    pub fn hear(&mut self, message: &Value) -> Result<(), String> {
        let name = message.get("name").and_then(Value::as_str);
        let name = name.unwrap_or_default();
        if name.is_empty() || name.len() > LONGEST_NAME {
            return Ok(());
        }
        let known = |document: &Document| document.name == name;
        if self.taking.as_ref().is_some_and(|(taken, _)| known(taken))
            || self.waiting.iter().any(|waiting| known(&waiting.document))
        {
            return Ok(());
        }
        let document = Document {
            name: name.to_owned(),
            size: message.get("size_bytes").and_then(Value::as_u64),
        };
        if document.most() > MOST_BYTES {
            let (name, size) = (some_names([name].into_iter()), size_label(document.most()));
            return Err(format!("{name}: {size} > {}", size_label(MOST_BYTES)));
        }
        self.wait(document, false);
        Ok(())
    }

    fn wait(&mut self, document: Document, failed: bool) {
        if self.waiting.len() >= MOST_WAITING {
            self.waiting.pop_front();
            if !std::mem::replace(&mut self.over, true) {
                log::warn!(
                    target: "files",
                    "more than {MOST_WAITING} printed documents wait: the oldest stay in the session"
                );
            }
        }
        self.last += 1;
        self.waiting.push_back(Waiting {
            number: self.last,
            document,
            failed,
            picked: false,
        });
    }

    /// What is to be done next, where the user's word is `word`. A question that comes to stand is
    /// told by [`Self::question`].
    pub fn step(&mut self, word: Word, now: Instant) -> Step {
        if word == Word::Never {
            self.waiting.clear();
        }
        if self.taking.is_some() {
            return Step::Rest;
        }
        if let Some(at) = self.waiting.iter().position(|waiting| waiting.picked) {
            return self.take(at, false);
        }
        let Some(next) = self.waiting.front() else {
            self.asked = None;
            return Step::Rest;
        };
        let answered = next.number <= self.let_in;
        let let_in = answered || (word == Word::Always && !next.failed);
        if let_in && self.documents_left > 0 && next.document.most() <= self.bytes_left {
            self.documents_left -= 1;
            return self.take(0, !answered);
        }
        if word == Word::Waits {
            self.asked = None;
            let told = std::mem::replace(&mut self.told, true);
            return if told { Step::Rest } else { Step::Tell };
        }
        self.held.retain(|_, until| now < *until);
        let full = self.over && self.waiting.len() >= MOST_WAITING;
        let stands = self
            .asked
            .is_some_and(|(id, since)| id == self.last || (full && now < since + STANDS));
        if !stands && self.last > self.refused && !self.held.contains_key(&self.server) {
            self.asked = Some((self.last, now));
        }
        Step::Rest
    }

    fn take(&mut self, at: usize, unasked: bool) -> Step {
        let Some(Waiting { document, .. }) = self.waiting.remove(at) else {
            return Step::Rest;
        };
        self.taking = Some((document.clone(), None));
        Step::Take { document, unasked }
    }

    /// Keeps the task that takes the document, by which it is ended.
    pub fn begun(&mut self, by: AbortHandle) {
        if let Some((_, task)) = &mut self.taking {
            *task = Some(by);
        }
    }

    /// The question that waits for an answer.
    pub fn question(&self) -> Option<Question> {
        let (id, _) = self.asked?;
        let named = || {
            let up_to = self.waiting.iter().take_while(move |w| w.number <= id);
            up_to.map(|waiting| &waiting.document)
        };
        let count = named().count();
        let names = some_names(named().map(|document| document.name.as_str()));
        let size = size_label(named().filter_map(|document| document.size).sum());
        let more = if named().all(|document| document.size.is_some()) {
            ""
        } else {
            "> "
        };
        let count_too = if count > 1 {
            format!("{count}, ")
        } else {
            String::new()
        };
        (count > 0).then(|| Question {
            id,
            about: format!("{names} ({count_too}{more}{size})"),
        })
    }

    /// The documents that wait, each with its number, its name as it is safe to show, and its size.
    pub fn waiting(&self) -> impl Iterator<Item = (u64, String, Option<u64>)> {
        self.waiting.iter().map(|waiting| {
            let Document { name, size } = &waiting.document;
            (waiting.number, document_name(name), *size)
        })
    }

    /// Has the document of a number taken next, by itself.
    pub fn pick(&mut self, number: u64) {
        let mut waiting = self.waiting.iter_mut();
        if let Some(waiting) = waiting.find(|waiting| waiting.number == number) {
            waiting.picked = true;
        }
    }

    /// Takes in the user's answer to the question `id`: whether the documents it named are taken, or
    /// go on waiting, with no other question for a while.
    pub fn answer(&mut self, id: u64, yes: bool, now: Instant) -> Answered {
        let id = id.min(self.last);
        if self.waiting.front().is_none_or(|first| first.number > id) {
            return Answered::Nothing;
        }
        if self.asked.is_some_and(|(_, since)| now < since + READ) {
            return Answered::TooSoon;
        }
        if self.asked.is_some_and(|(asked, _)| asked <= id) {
            self.asked = None;
        }
        if yes {
            self.let_in = self.let_in.max(id);
            self.documents_left = MOST_DOCUMENTS;
            self.bytes_left = MOST_BYTES;
        } else {
            self.refused = self.refused.max(id);
            self.held.insert(self.server.clone(), now + HOLDS);
        }
        Answered::Heard
    }

    /// Takes in how the document that was being taken ended: with how many bytes here, or, where it
    /// failed, back among those that wait.
    pub fn done(&mut self, came: Option<u64>) {
        let Some((document, _)) = self.taking.take() else {
            return;
        };
        match came {
            Some(came) => self.bytes_left = self.bytes_left.saturating_sub(came),
            None => self.wait(document, true),
        }
    }
}

/// Why a document is not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotTaken {
    /// Another server answered than the one whose documents come unasked.
    AnotherServer,
    /// Something else, to be told as it is.
    Failed(String),
}

impl NotTaken {
    /// What an error of a request says, which was made of the server alone that is let in, or of
    /// whichever answers.
    pub fn of(error: &ClientCoreError, alone: bool) -> Self {
        match error {
            ClientCoreError::Tls(_) | ClientCoreError::Untrusted(_) if alone => Self::AnotherServer,
            error => Self::Failed(error.to_string()),
        }
    }
}

/// Takes a printed document; returns the file it is in and how many bytes it has, or none where
/// somebody else has the document. Where the downloads take no file, it is kept in `other`.
///
/// # Errors
///
/// Where the document is not whole, larger than was said, or slower than [`FEWEST`] allows.
pub async fn take_printed(
    http: &SelkiesHttpClient,
    document: &Document,
    other: PathBuf,
) -> Result<Option<(PathBuf, u64)>, ClientCoreError> {
    let source = Source::Printed(&document.name);
    let name = document_name(&document.name);
    let (folders, came) = (vec![downloads(), other], AtomicU64::new(0));
    let size = document.size.unwrap_or(0);
    let taken = take_counted(http, source, name, folders, size, document.most(), &came);
    let taken = tokio::select! {
        taken = taken => taken,
        () = crawls(&came) => {
            let why = format!("{:?}: too slow", document.name);
            Err(ClientCoreError::Http(why))
        }
    };
    match taken {
        Err(ClientCoreError::NotFound(why)) => {
            log::info!(target: "files", "a printed document was taken already: {why}");
            Ok(None)
        }
        taken => taken.map(Some),
    }
}

/// Waits until too little was added to `came` in too long a time.
async fn crawls(came: &AtomicU64) {
    let mut before = came.load(Ordering::Relaxed);
    loop {
        tokio::time::sleep(SLOW).await;
        let now = came.load(Ordering::Relaxed);
        if now - before < FEWEST {
            return;
        }
        before = now;
    }
}

/// The name a document is kept under, which says that it is a PDF whatever the server calls it: the
/// system's opener goes by the name.
fn document_name(name: &str) -> String {
    let name = local_name(name);
    let end = name.len().saturating_sub(4);
    let called = name
        .get(end..)
        .is_some_and(|end| end.eq_ignore_ascii_case(".pdf"));
    let stem = if called { &name[..end] } else { name.as_str() };
    format!("{}.pdf", cut(stem, LONGEST_STEM))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tell(printing: &mut Printing, name: &str, size: u64) -> Result<(), String> {
        printing.hear(&json!({"type": "print_document", "name": name, "size_bytes": size}))
    }

    /// The question that comes to stand.
    fn asked(printing: &mut Printing, word: Word, now: Instant) -> Question {
        assert_eq!(printing.step(word, now), Step::Rest);
        printing.question().expect("a question")
    }

    fn taken(step: Step) -> String {
        match step {
            Step::Take { document, .. } => document.name,
            other => panic!("not taken: {other:?}"),
        }
    }

    #[test]
    fn nothing_is_taken_before_the_user_says_so_and_then_one_at_a_time() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        tell(&mut printing, "a.pdf", 1_500).expect("told");
        let first = asked(&mut printing, Word::Asks, now);
        assert_eq!(first.about, "a.pdf (1.5 KB)");
        // Told of again, it is the same document.
        tell(&mut printing, "a.pdf", 1_500).expect("told");
        assert_eq!(asked(&mut printing, Word::Asks, now), first);
        tell(&mut printing, "b.pdf", 500).expect("told");
        let both = asked(&mut printing, Word::Asks, now);
        assert_eq!(both.about, "a.pdf, b.pdf (2, 2.0 KB)");
        // Hours later it still stands. An answer to the first names one of them and takes that one.
        let now = now + Duration::from_secs(9_999);
        assert_eq!(asked(&mut printing, Word::Asks, now), both);
        assert_eq!(printing.answer(first.id, true, now), Answered::Heard);
        assert_eq!(taken(printing.step(Word::Asks, now)), "a.pdf");
        assert_eq!(printing.step(Word::Asks, now), Step::Rest);
        tell(&mut printing, "a.pdf", 1_500).expect("told");
        printing.done(Some(1_500));
        let left = asked(&mut printing, Word::Asks, now);
        assert_eq!((left.id, left.about.as_str()), (both.id, "b.pdf (500 B)"));
        assert_eq!(printing.answer(first.id, true, now), Answered::Nothing);
    }

    #[test]
    fn an_answer_just_as_the_question_changed_counts_for_nothing() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        tell(&mut printing, "a.pdf", 9).expect("told");
        asked(&mut printing, Word::Asks, now);
        let later = now + READ * 2;
        tell(&mut printing, "b.pdf", 9).expect("told");
        let both = asked(&mut printing, Word::Asks, later);
        for yes in [true, false] {
            let at = later + READ / 2;
            assert_eq!(printing.answer(both.id, yes, at), Answered::TooSoon);
            assert_eq!(printing.step(Word::Asks, at), Step::Rest);
            assert_eq!(printing.question(), Some(both.clone()), "it stands");
        }
        let at = later + READ;
        assert_eq!(printing.answer(both.id, true, at), Answered::Heard);
        assert_eq!(taken(printing.step(Word::Asks, at)), "a.pdf");
    }

    #[test]
    fn a_no_holds_ten_minutes_for_its_server_and_what_comes_meanwhile_waits() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        printing.begin("https://one");
        tell(&mut printing, "a.pdf", 9).expect("told");
        let first = asked(&mut printing, Word::Asks, now);
        let now = now + READ;
        assert_eq!(printing.answer(first.id, false, now), Answered::Heard);
        for name in ["b.pdf", "c.pdf"] {
            tell(&mut printing, name, 9).expect("told");
            assert_eq!(printing.step(Word::Asks, now + HOLDS / 2), Step::Rest);
            assert_eq!(printing.question(), None);
        }
        // Another session with the same server is held as well, and one with another is not.
        printing.begin("https://one");
        tell(&mut printing, "d.pdf", 9).expect("told");
        printing.step(Word::Asks, now + HOLDS / 2);
        assert_eq!(printing.question(), None);
        printing.begin("https://two");
        tell(&mut printing, "d.pdf", 9).expect("told");
        asked(&mut printing, Word::Asks, now + HOLDS / 2);
        printing.begin("https://one");
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            tell(&mut printing, name, 9).expect("told");
        }
        let next = asked(&mut printing, Word::Asks, now + HOLDS);
        assert_eq!(next.about, "a.pdf, b.pdf, c.pdf (3, 27 B)");
        // After a no the same documents are not asked about again, and one more is reason to.
        let now = now + HOLDS + READ;
        assert_eq!(printing.answer(next.id, false, now), Answered::Heard);
        let now = now + HOLDS;
        printing.step(Word::Asks, now);
        assert_eq!(printing.question(), None);
        tell(&mut printing, "e.pdf", 9).expect("told");
        assert!(asked(&mut printing, Word::Asks, now).about.contains("(4, "));
    }

    #[test]
    fn who_wants_none_by_themselves_is_told_once_and_picks_them() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            tell(&mut printing, name, 9).expect("told");
        }
        asked(&mut printing, Word::Asks, now);
        assert_eq!(printing.step(Word::Waits, now), Step::Tell);
        assert_eq!(printing.step(Word::Waits, now), Step::Rest);
        assert_eq!(printing.question(), None);
        let waiting: Vec<_> = printing.waiting().collect();
        let (number, ..) = waiting[1];
        assert_eq!(waiting[1], (number, "b.pdf".to_owned(), Some(9)));
        printing.pick(number);
        assert_eq!(taken(printing.step(Word::Waits, now)), "b.pdf");
        printing.done(Some(9));
        printing.pick(number);
        assert_eq!(printing.step(Word::Waits, now), Step::Rest);
        assert_eq!(printing.waiting().count(), 2);
        // A no does not keep one from being picked either.
        let question = asked(&mut printing, Word::Asks, now);
        printing.answer(question.id, false, now + READ);
        printing.pick(number + 1);
        assert_eq!(taken(printing.step(Word::Asks, now + READ)), "c.pdf");
    }

    #[test]
    fn documents_come_by_themselves_where_the_user_said_always_and_the_server_lets_them() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        for name in ["a.pdf", "b.pdf"] {
            tell(&mut printing, name, 9).expect("told");
        }
        let Step::Take { document, unasked } = printing.step(Word::Always, now) else {
            panic!("not taken");
        };
        assert_eq!((document.name.as_str(), unasked), ("a.pdf", true));
        printing.done(Some(9));
        assert_eq!(printing.step(Word::Never, now), Step::Rest);
        assert_eq!(printing.waiting().count(), 0);
    }

    #[test]
    fn a_server_that_prints_a_thousand_documents_gets_few_through() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        let mut asks = std::collections::BTreeSet::new();
        for n in 0..1_000 {
            tell(&mut printing, &format!("{n}.pdf"), 9).expect("told");
            printing.step(Word::Asks, now);
            asks.extend(printing.asked.map(|(id, _)| id));
        }
        assert_eq!(
            (printing.waiting.len(), asks.len()),
            (MOST_WAITING, MOST_WAITING)
        );
        let later = now + STANDS;
        tell(&mut printing, "last.pdf", 9).expect("told");
        let question = asked(&mut printing, Word::Asks, later);
        assert!(
            question.about.ends_with("… (100, 900 B)"),
            "{}",
            question.about
        );

        // One word lets so many in, however many come, and the user is asked again.
        let later = later + READ;
        for word in [Word::Asks, Word::Always] {
            let question = printing.question().expect("a question");
            let answered = printing.answer(question.id, true, later + READ);
            assert_eq!(answered, Answered::Heard);
            let (mut came, mut n) = (0, 0);
            while let Step::Take { .. } = printing.step(word, later) {
                printing.done(Some(9));
                came += 1;
                for _ in 0..3 {
                    n += 1;
                    tell(&mut printing, &format!("{word:?}-{n}.pdf"), 9).expect("told");
                }
            }
            // A yes to what a question named ends with that as well.
            assert!(came > 0 && came <= MOST_DOCUMENTS, "{came}");
            assert!(word == Word::Asks || came == MOST_DOCUMENTS, "{came}");
        }
    }

    #[test]
    fn what_is_too_large_is_not_taken_and_what_is_large_in_all_is_asked_about() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        let why = tell(&mut printing, "all.pdf", 10 << 30).expect_err("too large");
        assert_eq!(why, "all.pdf: 10.7 GB > 1.1 GB");
        assert_eq!(printing.waiting().count(), 0);
        // What was announced is the most that comes, and so much where nothing was.
        tell(&mut printing, "a.pdf", 1).expect("told");
        printing
            .hear(&json!({"type": "print_document", "name": "b.pdf"}))
            .expect("told");
        for most in [1, MOST_UNTOLD] {
            let Step::Take { document, .. } = printing.step(Word::Always, now) else {
                panic!("not taken");
            };
            assert_eq!(document.most(), most);
            printing.done(Some(MOST_BYTES / 4));
        }
        tell(&mut printing, "c.pdf", MOST_BYTES / 2 + 1).expect("told");
        let question = asked(&mut printing, Word::Always, now);
        assert_eq!(
            printing.answer(question.id, true, now + READ),
            Answered::Heard
        );
        assert_eq!(taken(printing.step(Word::Always, now)), "c.pdf");
    }

    #[test]
    fn a_document_that_did_not_get_here_waits_for_another_try() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        tell(&mut printing, "a.pdf", 9).expect("told");
        assert_eq!(taken(printing.step(Word::Always, now)), "a.pdf");
        printing.done(None);
        let question = asked(&mut printing, Word::Always, now);
        printing.answer(question.id, true, now + READ);
        assert_eq!(taken(printing.step(Word::Always, now)), "a.pdf");
    }

    #[tokio::test]
    async fn a_session_that_ends_ends_what_it_was_giving_and_what_it_asked() {
        let (mut printing, now) = (Printing::default(), Instant::now());
        tell(&mut printing, "a.pdf", 9).expect("told");
        let old = asked(&mut printing, Word::Asks, now);
        tell(&mut printing, "b.pdf", 9).expect("told");
        printing.answer(old.id, true, now + READ);
        assert_eq!(taken(printing.step(Word::Asks, now)), "a.pdf");
        let taking = tokio::spawn(std::future::pending::<()>());
        printing.begun(taking.abort_handle());
        printing.begin("https://another");
        assert!(taking.await.expect_err("ended").is_cancelled());
        // A notice of the last session names nothing of this one.
        tell(&mut printing, "c.pdf", 9).expect("told");
        let new = asked(&mut printing, Word::Asks, now);
        let now = now + READ;
        assert_eq!(printing.answer(old.id, true, now), Answered::Nothing);
        assert_eq!(printing.answer(new.id, true, now), Answered::Heard);
        assert_eq!(taken(printing.step(Word::Asks, now)), "c.pdf");
        tell(&mut printing, &"n".repeat(256), 9).expect("told");
        assert_eq!(printing.waiting().count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_document_that_only_trickles_in_is_given_up() {
        let came = AtomicU64::new(0);
        let begun = tokio::time::Instant::now();
        // As much as is enough for a quarter of an hour, and then a byte less.
        let comes = async {
            for much in [FEWEST, FEWEST * 9, FEWEST, FEWEST - 1] {
                tokio::time::sleep(SLOW / 2).await;
                came.fetch_add(much, Ordering::Relaxed);
                tokio::time::sleep(SLOW / 2).await;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = comes => {}
            () = crawls(&came) => {}
        }
        assert_eq!(begun.elapsed().as_secs(), (SLOW * 4).as_secs());
    }

    #[tokio::test]
    async fn a_document_larger_than_it_was_said_to_be_is_not_kept() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("a port");
        let address = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await;
                let answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n%PDF-1.7 and more";
                let _ = stream.write_all(answer).await;
            }
        });
        let config = selkies_client_core::ClientConfig::new(format!("http://{address}"));
        let http = SelkiesHttpClient::new(&config).expect("a client");
        let folder = std::env::temp_dir().join(format!("selkies-printing-{}", std::process::id()));
        let document = |size| Document {
            name: "a bill.pdf".to_owned(),
            size: Some(size),
        };
        let why = take_printed(&http, &document(8), folder.clone()).await;
        let why = why.expect_err("larger");
        assert!(why.to_string().contains("more than the 8 bytes"), "{why}");
        let taken = take_printed(&http, &document(17), folder).await;
        let (path, came) = taken.expect("whole").expect("there");
        assert_eq!((came, std::fs::read(&path).expect("read").len()), (17, 17));
        std::fs::remove_file(path).expect("removed");
    }

    #[test]
    fn a_document_is_called_a_pdf_whatever_its_server_calls_it() {
        assert_eq!(document_name("run.desktop"), "run.desktop.pdf");
        assert_eq!(document_name("Bill.PDF"), "Bill.pdf");
        assert_eq!(document_name("../con.pdf"), "_con.pdf");
        assert_eq!(document_name(".."), "download.pdf");
        let long = document_name(&format!("{}.pdf", "청구서".repeat(99)));
        assert_eq!(local_name(&long), long);
        assert!(long.ends_with("서.pdf"), "{long}");
    }
}
