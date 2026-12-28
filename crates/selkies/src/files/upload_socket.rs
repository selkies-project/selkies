/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `GET /api/upload`: a client file over a WebSocket of its own, which the page sends on credit.
//!
//! A `POST` ([`crate::files::upload`]) leaves how much of its body is on the way to the sender's
//! kernel, which this host bounds only through its receive window, and that goes no further than
//! `net.core.rmem_max`: a path that carries more in a round trip is not filled. Here the page has
//! out no more than this end told it to ([`Credit`]), whatever lies between them, so an upload
//! fills its path without standing a queue in it, and what else the client sends is not late for
//! it. One socket carries whole files, one after the other. Slices over HTTP cannot do the same: a
//! slice counts as out until it is answered, so the path stays full only with slices far smaller
//! than what is out, and their headers and a browser's six connections cost more than the queue
//! they would save.
//!
//! This end speaks first and whenever the credit moves: `{"limit", "message", "pace",
//! "arrived"}`, the bytes the page may have sent on this socket, how many to put in each message,
//! how many to send in a second (0 for as many as it can), and how many are here. The page opens
//! a file with a text message, `{"path", "size", "at"}`: the destination relative to the
//! file-manager root, the file's bytes, and the page's clock in milliseconds.
//! On a path that loses packets, where no proxy hides that, the limit goes to
//! [`Credit::UNLIMITED`] with no pace, once and for the rest of the socket, and the messages after
//! it only say what has arrived.
//! Binary messages follow at once, each the page's clock as it is sent, a little-endian double,
//! then the next bytes of the file. The page sends all it may, since bytes it kept back would be
//! waited for. `{"delivering": bytes, "waits"}` says, now and then, that the file is all here and on its way
//! to whom it is for, or `waits` for others before it ([`super::delivery`]). `{"done": bytes}` says the file is in place and the socket free for the next one,
//! and `{"error", "status"}` that the upload was refused or failed, with what the `POST` would
//! have answered, before the socket closes.
//!
//! The staging, the rename into place, the confinement, and the audit record are the `POST`'s.
//! A page that finds no socket here (an older server, a proxy that upgrades nothing) posts.
//!
//! A page can go without a word, its phone off the network, and this end sends nothing while it
//! waits for bytes, so nothing would tell. A page not heard for [`QUIET`] is pinged, which its
//! browser answers however busy or slow the page is, and one that neither answers nor sends for
//! [`ANSWER`] more is gone, and its unfinished file with it.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;
use tokio_websockets::{Message, WebSocketStream};

use super::credit::Credit;
use super::delivery::{self, Delivery};
use super::pacing::{Segments, monotonic, segments};
use super::upload::{
    Target, Unsettled, finished, open_staging, proxied, record_failure, settle, staging_leaf_name,
    takes,
};
use super::{FilesState, RequestAuth};
use crate::http::auth::Grant;
use crate::http::listen::ConnInfo;
use crate::ws::upgrade::{UpgradeRejection, WebSocketUpgrade};

/// The page's clock ahead of each message's bytes.
const STAMP: usize = 8;

/// How long the page may say nothing before it is asked whether it is there.
const QUIET: Duration = Duration::from_secs(20);
/// How long it has to be heard after that, or to take a message in. An uplink that still carries
/// anything carries something by then.
const ANSWER: Duration = Duration::from_secs(40);

/// How long the last message and the close wait on the page.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The page's opening message.
#[derive(Deserialize)]
struct Opening {
    path: String,
    size: u64,
    at: f64,
}

/// A failure's status and message, or `None` where the page is gone and nothing answers it.
type Failure = Option<(StatusCode, String)>;

/// The handler (module docs).
pub async fn handle_upload_socket(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    Extension(auth): Extension<RequestAuth>,
    conn: Option<Extension<ConnInfo>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, UpgradeRejection>,
) -> Response {
    let token = auth
        .session_tokens
        .into_iter()
        .find(|token| controls(&state, token));
    // The descriptor is the connection's, which the WebSocket holds for as long as it is served.
    let fd = conn.and_then(|Extension(conn)| conn.fd);
    let read = move || fd.and_then(segments);
    let proxied = proxied(&headers);
    match upgrade {
        Ok(upgrade) => upgrade
            .max_message_size(STAMP + Credit::MESSAGE_MAX)
            .on_upgrade(move |socket| serve(state, Line::new(socket, proxied, read), token)),
        Err(rejection) => rejection.into_response(),
    }
}

/// The page's end of a socket, and when it was last heard.
struct Line<S> {
    socket: WebSocketStream<S>,
    /// Whether a proxy passes it on.
    proxied: bool,
    /// Reads its connection's segments, where the kernel counts them.
    segments: Box<dyn Fn() -> Option<Segments> + Send + Sync>,
    heard: Instant,
    /// When it was pinged, where it has not been heard since.
    asked: Option<Instant>,
}

impl<S> Line<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(
        socket: WebSocketStream<S>,
        proxied: bool,
        segments: impl Fn() -> Option<Segments> + Send + Sync + 'static,
    ) -> Line<S> {
        Line {
            socket,
            proxied,
            segments: Box::new(segments),
            heard: Instant::now(),
            asked: None,
        }
    }

    /// The page's next message, `Ok(None)` once `wake` has passed without one, or an error where
    /// the page has left or is gone (module docs).
    async fn next(&mut self, wake: Option<Duration>) -> Result<Option<Message>, Failure> {
        let wake = wake.map(|wake| Instant::now() + wake);
        loop {
            let due = self
                .asked
                .map_or(self.heard + QUIET, |asked| asked + ANSWER);
            let until = wake.map_or(due, |wake| wake.min(due));
            tokio::select! {
                biased;
                message = self.socket.next() => {
                    self.heard = Instant::now();
                    self.asked = None;
                    return match message {
                        Some(Ok(message)) if !message.is_close() => Ok(Some(message)),
                        _ => Err(None),
                    };
                }
                () = tokio::time::sleep_until(until) => {}
            }
            if Instant::now() < due {
                return Ok(None);
            }
            if self.asked.is_some() {
                return Err(None);
            }
            self.say(Message::ping(Bytes::new())).await?;
            self.asked = Some(Instant::now());
        }
    }

    /// Send the page `message`: an error where it has left, or takes nothing in.
    async fn say(&mut self, message: Message) -> Result<(), Failure> {
        match tokio::time::timeout(ANSWER, self.socket.send(message)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(None),
        }
    }
}

/// Whether `token` is a controller's session token now.
fn controls(state: &FilesState, token: &str) -> bool {
    state
        .hooks()
        .controls
        .is_some_and(|controls| controls(token))
}

/// Serve the uploads of one socket until one fails or the page leaves. Where the gate passed it
/// by a session `token`, each upload asks for that again: a token can be revoked while the
/// socket stays open.
async fn serve<S>(state: Arc<FilesState>, mut line: Line<S>, token: Option<String>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut credit = if line.proxied {
        Credit::proxied(monotonic())
    } else {
        Credit::new(monotonic())
    };
    if grant(&mut line, &mut credit).await.is_err() {
        return;
    }
    while let Ok(message) = line.next(None).await {
        let Some(message) = message.filter(|m| !m.is_pong() && !m.is_ping()) else {
            continue;
        };
        let opening = message
            .as_text()
            .and_then(|text| serde_json::from_str::<Opening>(text).ok());
        let Some(opening) = opening else {
            break;
        };
        credit.begin(opening.at / 1e3, monotonic());
        let received = if token.as_ref().is_none_or(|token| controls(&state, token)) {
            receive(&state, &mut line, &mut credit, &opening).await
        } else {
            Err(Some((StatusCode::UNAUTHORIZED, "Unauthorized".to_string())))
        };
        let received = match received {
            Ok(None) => Ok(()),
            // What becomes of it is recorded where it ends, with or without the page.
            Ok(Some(delivery)) => match handed_over(&mut line, delivery).await {
                Ok(ended) => ended.map_err(|refusal| (StatusCode::BAD_GATEWAY, refusal)),
                Err(_) => return,
            },
            Err(failure) => {
                let failure =
                    failure.unwrap_or((StatusCode::BAD_REQUEST, "connection lost".to_string()));
                record_failure(&state, &opening.path, &failure.1);
                Err(failure)
            }
        };
        let answer = match received {
            Ok(()) => json!({"done": opening.size}),
            Err((status, message)) => {
                let error = json!({"error": message, "status": status.as_u16()});
                let error = line.socket.send(Message::text(error.to_string()));
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, error).await;
                break;
            }
        };
        if line.say(Message::text(answer.to_string())).await.is_err() {
            return;
        }
    }
    // A page that is gone or answers no close frame does not hold the task.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, line.socket.close()).await;
}

/// Tell the page its credit where that moves; otherwise when to ask again.
async fn grant<S>(line: &mut Line<S>, credit: &mut Credit) -> Result<Option<f64>, Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let limit = match credit.grant(monotonic()) {
        Ok(limit) => limit,
        Err(again) => return Ok(again),
    };
    let told = json!({
        "limit": limit,
        "message": credit.message(),
        "pace": credit.page_pace().unwrap_or(0.0).round(),
        "arrived": credit.arrived(),
    });
    line.say(Message::text(told.to_string())).await?;
    Ok(Some(monotonic() + Credit::ASK_S))
}

/// How `delivery` ends; the page is told that it goes on meanwhile.
async fn handed_over<S>(
    line: &mut Line<S>,
    mut delivery: Delivery,
) -> Result<Result<(), String>, Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut wait = delivery::SOON;
    loop {
        if let Some(ended) = delivery.within(wait).await {
            // The page had nothing to say meanwhile.
            line.heard = Instant::now();
            return Ok(ended);
        }
        let goes_on = json!({"delivering": delivery.bytes, "waits": delivery.waits()});
        line.say(Message::text(goes_on.to_string())).await?;
        wait = delivery::ASK;
    }
}

/// Take the file `opening` names into place, and start its delivery where it is for somebody else.
async fn receive<S>(
    state: &Arc<FilesState>,
    line: &mut Line<S>,
    credit: &mut Credit,
    opening: &Opening,
) -> Result<Option<Delivery>, Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let internal = |message| Some((StatusCode::INTERNAL_SERVER_ERROR, message));
    let enabled = state.config.uploads && !state.config.file_manager_path.is_empty();
    let target = Target::of(&state.root, enabled, &opening.path)
        .map_err(|(status, message)| Some((status, message.to_string())))?;
    takes(state, &state.root).map_err(Some)?;
    let dir_fd = target.open(&state.root).await.map_err(Some)?;
    #[cfg(target_os = "linux")]
    state.swept.beside(&target.dest, &dir_fd);
    let staging = staging_leaf_name();
    let _unsettled = Unsettled {
        state,
        dir_fd: &dir_fd,
        leaf: &staging,
        chunked: None,
    };
    let mut file = open_staging(&dir_fd, &staging, false)
        .await
        .map_err(internal)?;
    stream_messages(state, line, credit, opening.size, &mut file).await?;
    file.flush().await.map_err(|e| internal(e.to_string()))?;
    settle(&dir_fd, &staging, &target.leaf)
        .await
        .map_err(internal)?;
    log::info!(
        target: "server",
        "WebSocket upload finished: {} ({} bytes)",
        target.dest.display(),
        opening.size
    );
    Ok(finished(state, &state.root, &target.name, opening.size))
}

/// Write the `size` bytes the page sends into `file`, telling it its credit as that moves.
async fn stream_messages<S>(
    state: &FilesState,
    line: &mut Line<S>,
    credit: &mut Credit,
    size: u64,
    file: &mut tokio::fs::File,
) -> Result<(), Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let invalid = |message: &str| Some((StatusCode::BAD_REQUEST, message.to_string()));
    let cap = state.transfer_cap.active().then_some(&state.transfer_cap);
    let end = credit.arrived().saturating_add(size);
    while credit.arrived() < end {
        let again =
            if credit.released() || credit.limit() < end.saturating_add(Credit::FIRST as u64) {
                grant(line, credit).await?
            } else {
                None
            };
        let wait = again.map(|at| Duration::from_secs_f64((at - monotonic()).max(0.0)));
        let Some(message) = line.next(wait).await? else {
            continue;
        };
        let now = monotonic();
        if !message.is_binary() {
            continue;
        }
        let Some((stamp, bytes)) = message.as_payload().split_first_chunk::<STAMP>() else {
            return Err(invalid("malformed upload message"));
        };
        let stamp = f64::from_le_bytes(*stamp) / 1e3;
        if bytes.is_empty() || !stamp.is_finite() {
            return Err(invalid("malformed upload message"));
        }
        if credit.arrived() + bytes.len() as u64 > end {
            return Err(invalid("body exceeds declared size"));
        }
        credit.arrive(bytes.len(), stamp, now);
        if credit.looks(now)
            && let Some(segments) = (line.segments)()
            && credit.losses(segments)
        {
            log::info!(
                target: "server",
                "WebSocket upload let go after {} bytes: {} of {} segments came out of order",
                credit.arrived(),
                segments.disordered,
                segments.arrived
            );
        }
        if let Some(cap) = cap {
            cap.pace(bytes.len()).await;
        }
        file.write_all(bytes)
            .await
            .map_err(|e| invalid(&e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! A page's end of the socket, its frames written by hand.

    use super::super::testing::{Recorder, scratch, state};
    use super::*;
    use serde_json::Value as Json;
    use std::path::Path;
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio_websockets::ServerBuilder;

    /// Write one frame, masked by zeros as a client's may be.
    async fn frame(page: &mut (impl AsyncWrite + Unpin), opcode: u8, payload: &[u8]) {
        let mut out = vec![0x80 | opcode];
        match u8::try_from(payload.len()) {
            Ok(short) if short < 126 => out.push(0x80 | short),
            _ => {
                out.push(0x80 | 126);
                out.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
            }
        }
        out.extend([0; 4]);
        out.extend(payload);
        page.write_all(&out).await.unwrap();
    }

    async fn open(page: &mut DuplexStream, path: &str, size: usize) {
        let opening = json!({"path": path, "size": size, "at": 5.0}).to_string();
        frame(page, 1, opening.as_bytes()).await;
    }

    async fn bytes(page: &mut DuplexStream, payload: &[u8]) {
        let mut message = 5.0f64.to_le_bytes().to_vec();
        message.extend(payload);
        frame(page, 2, &message).await;
    }

    /// The next text message, all of which here are short.
    async fn told(page: &mut DuplexStream) -> Json {
        let mut head = [0u8; 2];
        page.read_exact(&mut head).await.unwrap();
        assert!(head[0] == 0x81 && head[1] < 126, "a short text: {head:?}");
        let mut text = vec![0; usize::from(head[1])];
        page.read_exact(&mut text).await.unwrap();
        serde_json::from_slice(&text).unwrap()
    }

    /// The next message that is no credit.
    async fn answered(page: &mut DuplexStream) -> Json {
        loop {
            let message = told(page).await;
            if message["limit"].is_null() {
                return message;
            }
        }
    }

    /// A server with uploads into `root`, and the page's end of a socket it serves.
    fn served(root: &Path) -> (DuplexStream, tokio::task::JoinHandle<()>) {
        let state = state(root, Arc::new(Recorder::default()));
        let (page, far) = tokio::io::duplex(1 << 20);
        let line = Line::new(ServerBuilder::new().serve(far), false, || None);
        let serving = tokio::spawn(serve(state, line, None));
        (page, serving)
    }

    fn files(root: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(root).unwrap();
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_file_sent_on_credit_lands_whole() {
        let root = scratch("selkies-upload-socket");
        let (mut page, serving) = served(&root);
        let file: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut limit = 0;
        let mut each = 0;
        // The second file starts on what is left of the first one's credit.
        for (name, before) in [("sub/file.bin", 0), ("sub/next.bin", file.len())] {
            open(&mut page, name, file.len()).await;
            let mut sent = 0;
            loop {
                while sent < file.len() && before + sent < limit {
                    let end = (sent + each).min(file.len()).min(limit - before);
                    bytes(&mut page, &file[sent..end]).await;
                    sent = end;
                }
                let message = told(&mut page).await;
                if let Some(done) = message["done"].as_u64() {
                    assert_eq!((done as usize, sent), (file.len(), file.len()));
                    break;
                }
                limit = message["limit"].as_u64().unwrap() as usize;
                each = message["message"].as_u64().unwrap() as usize;
            }
        }
        drop(page);
        serving.await.unwrap();
        assert_eq!(std::fs::read(root.join("sub/file.bin")).unwrap(), file);
        assert_eq!(std::fs::read(root.join("sub/next.bin")).unwrap(), file);
        assert_eq!(files(&root.join("sub")), ["file.bin", "next.bin"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Takes every upload a minute after it came, but for the one it refuses.
    struct Slow;

    impl crate::files::Recipient for Slow {
        fn ready(&self) -> Result<(), String> {
            Ok(())
        }

        fn deliver<'a>(
            &'a self,
            name: &'a str,
            begun: tokio::sync::oneshot::Sender<()>,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                // Its turn comes between two of the page's reports.
                tokio::time::sleep(Duration::from_secs(30)).await;
                let _ = begun.send(());
                tokio::time::sleep(Duration::from_secs(30)).await;
                (name != "no.bin").then_some(()).ok_or("full".to_string())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_on_its_way_to_a_guest_is_said_to_be_until_it_is_there() {
        let root = scratch("selkies-upload-socket-guest");
        let state = state(&root, Arc::new(Recorder::default()));
        state.set_hooks(crate::files::Hooks {
            recipient: Some(Arc::new(Slow)),
            ..Default::default()
        });
        let (mut page, far) = tokio::io::duplex(1 << 20);
        let line = Line::new(ServerBuilder::new().serve(far), false, || None);
        let serving = tokio::spawn(serve(state, line, None));
        for (name, last) in [("yes.bin", json!({"done": 4})), ("no.bin", json!("full"))] {
            open(&mut page, name, 4).await;
            bytes(&mut page, b"data").await;
            let begun = Instant::now();
            for (waits, at) in [(true, 2), (true, 22), (false, 30), (false, 50)] {
                let told = answered(&mut page).await;
                assert_eq!(told, json!({"delivering": 4, "waits": waits}));
                assert_eq!(begun.elapsed().as_secs(), at);
            }
            let answer = answered(&mut page).await;
            assert!(answer == last || answer["error"] == last, "{answer}");
            assert!(begun.elapsed() >= Duration::from_secs(60));
        }
        serving.abort();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Two files over a path whose segments are read as `segments` tells: the limits the page was
    /// told for each.
    async fn limits(segments: fn(u32) -> Segments) -> [Vec<u64>; 2] {
        use std::sync::atomic::{AtomicU32, Ordering};
        let root = scratch("selkies-upload-socket-lossy");
        let state = state(&root, Arc::new(Recorder::default()));
        let (mut page, far) = tokio::io::duplex(1 << 20);
        let read = AtomicU32::new(0);
        let line = Line::new(ServerBuilder::new().serve(far), false, move || {
            Some(segments(read.fetch_add(1, Ordering::Relaxed) + 1))
        });
        let serving = tokio::spawn(serve(state, line, None));
        let mut told_for = [Vec::new(), Vec::new()];
        let (mut limit, mut each, mut out) = (0, 0, 0);
        for told_now in &mut told_for {
            let size = 400_000;
            open(&mut page, "lossy.bin", size).await;
            let mut sent = 0;
            loop {
                // One message at a time, 6 ms apart, so that each is read as a round.
                if sent < size && out < limit {
                    tokio::time::sleep(Duration::from_millis(6)).await;
                    let part = each.min(size - sent).min(limit - out);
                    bytes(&mut page, &vec![7; part]).await;
                    sent += part;
                    out += part;
                }
                let next = tokio::time::timeout(Duration::from_millis(1), told(&mut page));
                let Ok(message) = next.await else { continue };
                if !message["done"].is_null() {
                    break;
                }
                limit = message["limit"].as_u64().unwrap() as usize;
                each = message["message"].as_u64().unwrap() as usize;
                assert!(limit as u64 != Credit::UNLIMITED || message["pace"] == 0.0);
                told_now.push(limit as u64);
            }
            assert_eq!(std::fs::read(root.join("lossy.bin")).unwrap().len(), size);
        }
        drop(page);
        serving.await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        told_for
    }

    #[tokio::test]
    async fn a_page_on_a_path_that_loses_packets_is_let_go_for_good() {
        let [first, second] = limits(|n| Segments {
            arrived: 20 * n,
            disordered: 15 * (n / 5),
        })
        .await;
        let lifted = first.iter().position(|&l| l == Credit::UNLIMITED).unwrap();
        assert!(lifted > 0, "it starts on credit");
        assert!(first[lifted..].iter().all(|&l| l == Credit::UNLIMITED));
        assert!(second.iter().all(|&l| l == Credit::UNLIMITED));

        let [first, second] = limits(|n| Segments {
            arrived: 400 * n,
            disordered: n.min(4),
        })
        .await;
        let held = |limits: &[u64]| !limits.is_empty() && !limits.contains(&Credit::UNLIMITED);
        assert!(held(&first) && held(&second), "a path that only jitters");
    }

    #[tokio::test]
    async fn a_page_that_leaves_or_overruns_leaves_nothing() {
        let root = scratch("selkies-upload-socket-lost");
        let (mut page, serving) = served(&root);
        open(&mut page, "lost.bin", 100_000).await;
        told(&mut page).await;
        bytes(&mut page, &[1; 1400]).await;
        drop(page);
        serving.await.unwrap();
        assert!(files(&root).is_empty(), "{:?}", files(&root));

        let (mut page, serving) = served(&root);
        open(&mut page, "over.bin", 1000).await;
        told(&mut page).await;
        bytes(&mut page, &[1; 1400]).await;
        let refused = answered(&mut page).await;
        assert_eq!(refused["error"], "body exceeds declared size");
        assert_eq!(refused["status"], 400);
        drop(page);
        serving.await.unwrap();
        assert!(files(&root).is_empty(), "{:?}", files(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The connection stays up and says nothing, as one does whose phone has lost its network.
    #[tokio::test(start_paused = true)]
    async fn a_page_that_vanishes_is_let_go_and_its_file_with_it() {
        let root = scratch("selkies-upload-socket-vanished");
        for mid_file in [true, false] {
            let (mut page, serving) = served(&root);
            if mid_file {
                open(&mut page, "gone.bin", 100_000).await;
                told(&mut page).await;
                bytes(&mut page, &[1; 1400]).await;
            }
            let since = Instant::now();
            serving.await.unwrap();
            let took = since.elapsed();
            assert!(took >= QUIET + ANSWER, "{mid_file}: {took:?}");
            assert!(
                took <= QUIET + ANSWER + 3 * CLOSE_TIMEOUT,
                "{mid_file}: {took:?}"
            );
            assert!(files(&root).is_empty(), "{:?}", files(&root));
            drop(page);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Ten minutes for 14 messages: a page whose uplink carries next to nothing, and one that
    /// is stopped for longer than that but whose browser answers.
    #[tokio::test(start_paused = true)]
    async fn a_slow_page_and_one_that_only_answers_are_waited_for() {
        let root = scratch("selkies-upload-socket-slow");
        let payload: Vec<u8> = (0..14 * 1400u32).map(|i| (i % 251) as u8).collect();
        for answers in [false, true] {
            let (page, serving) = served(&root);
            let (mut reader, mut writer) = tokio::io::split(page);
            let (pings, mut pinged) = tokio::sync::mpsc::unbounded_channel();
            // What the server sends: a ping is passed on, and the rest read away.
            let reading = tokio::spawn(async move {
                let mut head = [0u8; 2];
                while reader.read_exact(&mut head).await.is_ok() {
                    let mut payload = vec![0; usize::from(head[1])];
                    reader.read_exact(&mut payload).await.unwrap();
                    if head[0] == 0x89 {
                        let _ = pings.send(());
                    } else if payload.starts_with(b"{\"done\"") {
                        return true;
                    }
                }
                false
            });
            let opening = json!({"path": "slow.bin", "size": payload.len(), "at": 5.0});
            frame(&mut writer, 1, opening.to_string().as_bytes()).await;
            for part in payload.chunks(1400) {
                let next = Instant::now() + if answers { 5 * ANSWER } else { ANSWER };
                loop {
                    tokio::select! {
                        () = tokio::time::sleep_until(next) => break,
                        Some(()) = pinged.recv(), if answers => frame(&mut writer, 10, b"").await,
                    }
                }
                let mut message = 5.0f64.to_le_bytes().to_vec();
                message.extend(part);
                frame(&mut writer, 2, &message).await;
            }
            assert!(reading.await.unwrap(), "answers {answers}: not taken");
            assert_eq!(std::fs::read(root.join("slow.bin")).unwrap(), payload);
            drop(writer);
            serving.await.unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_path_out_of_the_root_is_refused() {
        let root = scratch("selkies-upload-socket-out");
        for path in ["../out.bin", "", "a/../../out.bin"] {
            let (mut page, serving) = served(&root);
            open(&mut page, path, 1000).await;
            let refused = answered(&mut page).await;
            assert_eq!(
                (&refused["error"], &refused["status"]),
                (&json!("invalid upload path"), &json!(400)),
                "{path}"
            );
            serving.await.unwrap();
        }
        assert!(files(&root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_token_revoked_between_two_files_ends_the_socket() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = scratch("selkies-upload-socket-revoked");
        let state = state(&root, Arc::new(Recorder::default()));
        let valid = Arc::new(AtomicBool::new(true));
        let asked = valid.clone();
        state.set_hooks(super::super::Hooks {
            controls: Some(Arc::new(move |token| {
                token == "t" && asked.load(Ordering::Relaxed)
            })),
            ..super::super::Hooks::default()
        });
        let (mut page, far) = tokio::io::duplex(1 << 20);
        let token = Some("t".to_string());
        let serving = tokio::spawn(serve(
            state,
            Line::new(ServerBuilder::new().serve(far), false, || None),
            token,
        ));
        open(&mut page, "first.bin", 1000).await;
        bytes(&mut page, &[1; 1000]).await;
        assert_eq!(answered(&mut page).await["done"], 1000);
        valid.store(false, Ordering::Relaxed);
        open(&mut page, "second.bin", 1000).await;
        assert_eq!(answered(&mut page).await["status"], 401);
        drop(page);
        serving.await.unwrap();
        assert_eq!(files(&root), ["first.bin"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
