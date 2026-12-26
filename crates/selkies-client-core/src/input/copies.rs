/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The way of this device's copies to the session: the newest alone, and no more at a time than the
//! path takes in at once, since the keys and the pointer go the same way.

use std::sync::Arc;
use std::time::{Duration, Instant};

use selkies_ui::contract::ConnectionStatus;
use tokio::sync::watch;

use super::clipboard::{ClipboardEncoder, ClipboardPayload, Verbs};
use crate::transport::NativeTransport;

/// What may be on the way to the server unread, at first, at least, and at most.
const WINDOW: usize = 64 * 1024;
const WINDOW_MIN: usize = 32 * 1024;
const WINDOW_MAX: usize = 1024 * 1024;
/// A window read sooner than the first is doubled, one read later than the second halved.
const QUICK: Duration = Duration::from_millis(100);
const SLOW: Duration = Duration::from_millis(200);
/// How long the server has to read a window.
const PATIENCE: Duration = Duration::from_secs(20);
/// What a copy the server did not read waits before the next try, and how many it gets.
const AGAIN: Duration = Duration::from_secs(2);
const TRIES: usize = 10;
/// How often a lost connection is looked for.
const LOOK: Duration = Duration::from_millis(100);

/// A copy on its way up.
#[derive(Clone, Debug)]
pub struct Outgoing {
    /// Its number, by which its end is told.
    pub number: u64,
    /// The copy.
    pub copy: ClipboardPayload,
}

/// How the sending of a copy ended.
#[derive(Debug, PartialEq, Eq)]
enum Sent {
    /// The server has read all of it.
    Whole,
    /// A newer copy is there.
    Outdated,
    /// The connection went away under it.
    Cut,
}

/// Sends what `copies` holds each time it changes, until nobody is left to change it, and has `told`
/// of the end of each: that the server has read it whole, or why it has not. Of one a newer took the
/// place of nothing is told.
///
/// What the server has not read yet is kept to a window, which grows while it is read quickly: a key
/// typed meanwhile waits behind that much and no more. A newer copy ends one still going up, and one
/// the connection was lost under begins again on the next, however long that takes.
pub async fn send_copies(
    transport: Arc<dyn NativeTransport>,
    mut copies: watch::Receiver<Option<Outgoing>>,
    told: impl Fn(u64, Result<(), String>) + Send,
) {
    let mut encoder = ClipboardEncoder::default();
    while copies.changed().await.is_ok() {
        let Some(Outgoing { number, copy }) = copies.borrow_and_update().clone() else {
            continue;
        };
        if let Some(ended) = go(transport.as_ref(), &mut encoder, &copy, &copies).await {
            told(number, ended);
        }
    }
}

/// Sends one copy, again where the connection is lost under it; `None` once a newer is there.
async fn go(
    transport: &dyn NativeTransport,
    encoder: &mut ClipboardEncoder,
    copy: &ClipboardPayload,
    copies: &watch::Receiver<Option<Outgoing>>,
) -> Option<Result<(), String>> {
    let outdated = || copies.has_changed().unwrap_or(true);
    for _ in 0..TRIES {
        while transport.status() != ConnectionStatus::Connected {
            if outdated() {
                return None;
            }
            tokio::time::sleep(LOOK).await;
        }
        let verbs = match encoder.verbs(copy) {
            Ok(verbs) => verbs,
            Err(e) => return Some(Err(e.to_string())),
        };
        match send(transport, verbs, copies).await {
            Sent::Whole => return Some(Ok(())),
            Sent::Outdated => return None,
            Sent::Cut => {}
        }
        tokio::time::sleep(AGAIN).await;
        if outdated() {
            return None;
        }
    }
    Some(Err("the server did not read it".to_owned()))
}

async fn send(
    transport: &dyn NativeTransport,
    verbs: Verbs,
    copies: &watch::Receiver<Option<Outgoing>>,
) -> Sent {
    let (mut window, mut unread) = (WINDOW, 0);
    for verb in verbs {
        if unread >= window {
            let asked = Instant::now();
            if !transport.drained(PATIENCE).await {
                return Sent::Cut;
            }
            let took = asked.elapsed();
            if took < QUICK {
                window = (2 * window).min(WINDOW_MAX);
            } else if took > SLOW {
                window = (window / 2).max(WINDOW_MIN);
            }
            unread = 0;
        }
        if copies.has_changed().unwrap_or(true) {
            return Sent::Outdated;
        }
        unread += verb.len();
        if transport.send_control(verb).await.is_err() {
            return Sent::Cut;
        }
    }
    if transport.drained(PATIENCE).await {
        Sent::Whole
    } else {
        Sent::Cut
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use bytes::Bytes;
    use selkies_ui::contract::TelemetrySnapshot;
    use serde_json::{Map, Value};

    use super::*;
    use crate::transport::{BoxFuture, TransportCapabilities};
    use crate::types::{Result, TransportEvent};

    fn first(copy: ClipboardPayload) -> Option<Outgoing> {
        Some(Outgoing { number: 1, copy })
    }

    /// A server that reads what it is sent, and is gone for the first few windows.
    #[derive(Default)]
    struct Read {
        verbs: Mutex<Vec<String>>,
        gone_for: Mutex<usize>,
        /// It is away until then.
        away: Mutex<Option<tokio::time::Instant>>,
    }

    impl NativeTransport for Read {
        fn capabilities(&self) -> TransportCapabilities {
            unreachable!("nobody asks")
        }
        fn status(&self) -> ConnectionStatus {
            let back = *self.away.lock().expect("held");
            if back.is_some_and(|back| tokio::time::Instant::now() < back) {
                return ConnectionStatus::Reconnecting;
            }
            ConnectionStatus::Connected
        }
        fn telemetry(&self) -> TelemetrySnapshot {
            TelemetrySnapshot::default()
        }
        fn recv_event(&self) -> BoxFuture<'_, Option<TransportEvent>> {
            Box::pin(async { None })
        }
        fn send_control(&self, text: String) -> BoxFuture<'_, Result<()>> {
            self.verbs.lock().expect("held").push(text);
            Box::pin(async { Ok(()) })
        }
        fn send_settings(&self, _: Map<String, Value>) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn send_frame_ack(&self, _: u16, _: f32) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn send_mic_opus(&self, _: Bytes) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn send_webcam_frame(&self, _: u8, _: u8, _: Bytes) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn drained(&self, _: Duration) -> BoxFuture<'_, bool> {
            let mut gone = self.gone_for.lock().expect("held");
            let there = *gone == 0;
            *gone = gone.saturating_sub(1);
            Box::pin(async move { there })
        }
        fn close(&self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_copy_the_connection_was_lost_under_begins_again() {
        let server = Arc::new(Read::default());
        *server.gone_for.lock().expect("held") = 1;
        let (copied, copies) = watch::channel(None);
        let task = tokio::spawn(send_copies(Arc::clone(&server) as _, copies, |_, ended| {
            assert_eq!(ended, Ok(()));
        }));
        copied.send_replace(first(ClipboardPayload::png(vec![0; 100_000])));
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(copied);
        task.await.expect("ended");
        let verbs = server.verbs.lock().expect("held");
        let starts: Vec<usize> = (0..verbs.len())
            .filter(|at| verbs[*at].starts_with("cbs,"))
            .collect();
        assert_eq!(starts.len(), 2);
        // The first try ended at its window, the second went through.
        assert!(starts[1] < 8, "{starts:?}");
        assert_eq!(verbs.len() - starts[1], 9);
        assert!(verbs.last().is_some_and(|verb| verb.starts_with("cbe,")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_copy_waits_out_a_connection_that_is_away_for_minutes() {
        let server = Arc::new(Read::default());
        let back = tokio::time::Instant::now() + Duration::from_secs(600);
        *server.away.lock().expect("held") = Some(back);
        let (copied, copies) = watch::channel(None);
        let (tells, mut told) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(send_copies(
            Arc::clone(&server) as _,
            copies,
            move |n, e| {
                let _ = tells.send((n, e));
            },
        ));
        copied.send_replace(first(ClipboardPayload::text("one".into())));
        tokio::time::sleep(Duration::from_secs(500)).await;
        assert!(told.try_recv().is_err());
        assert!(server.verbs.lock().expect("held").is_empty());
        assert_eq!(told.recv().await, Some((1, Ok(()))));
        assert_eq!(server.verbs.lock().expect("held").len(), 1);

        // One the server does not read for as long is given up, and said to be.
        *server.gone_for.lock().expect("held") = usize::MAX;
        copied.send_replace(first(ClipboardPayload::text("two".into())));
        assert!(matches!(told.recv().await, Some((1, Err(_)))));
        let large = ClipboardPayload::png(vec![0; super::super::CLIPBOARD_MAX_BYTES + 1]);
        copied.send_replace(first(large));
        assert!(matches!(told.recv().await, Some((1, Err(why))) if why.contains("limit")));
    }
}
