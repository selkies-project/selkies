/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session as the application holds it, whichever transport carries it at the moment.
//!
//! [`Carrier`] follows the streaming mode the server is in, as a page does, and [`TransportChoice`]
//! is what its user wants instead. Where the mode is WebTransport and the network lets no UDP
//! through, it streams over the WebSocket, and tries a session beside it from time to time; a session
//! that falls silent has another connection opened beside it, and whichever speaks first is kept. A
//! move from one to the other keeps the picture and the sound of the old connection until the new
//! one's begin, and holds the input meanwhile, so that no key overtakes another. A connection that
//! ended is opened again with what the application had set, until it is closed or the server says that
//! there is no coming back. The waits before that grow, for a server that is away; but one that goes
//! over to another mode ends its connections first and is there again within a tenth of a second or
//! two, so a server that still answers over HTTP is asked for its mode meanwhile, and the client
//! follows it the moment that is another.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use log::{debug, info};
use parking_lot::{Mutex, RwLock};
use selkies_ui::contract::{ConnectionStatus, TelemetrySnapshot, TransportKind};
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::http::SelkiesHttpClient;
use crate::input::encoder;
use crate::link::Link;
use crate::room;
use crate::rtc;
use crate::transport::{BoxFuture, NativeTransport, TransportCapabilities};
use crate::types::{
    ClientConfig, ClientCoreError, InUse, Result, TransportChoice, TransportEvent, Unreached, Wire,
};
use crate::ws::WsTransport;
use crate::ws::session::{Ending, build_initial_settings};
use crate::wt::{self, Outcome};

/// The events and the commands that may wait.
const EVENTS: usize = 1024;
const COMMANDS: usize = 512;
/// How long the server has to say its mode, and a connection to open.
const STATUS: Duration = Duration::from_secs(3);
const OPENING: Duration = Duration::from_secs(12);
/// How long a connection that ended is left before the next, growing up to the longest wait. The
/// server refuses one that comes back within half a second.
const AGAIN: Duration = Duration::from_millis(600);
const AGAIN_MAX: Duration = Duration::from_secs(5);
/// The code the server closes one with that came back too soon.
const TOO_SOON: u16 = 4029;
/// How often a server that answers is asked, after a connection ended, whether it has gone over to
/// another mode, or is asked for a connection in the one it went to; and for how long.
const TURN: Duration = Duration::from_millis(75);
const TURNING: Duration = Duration::from_secs(3);
/// A connection that held this long was a good one: the waits begin anew.
const HELD: Duration = Duration::from_secs(10);
/// How long after a fallback a session is tried beside the WebSocket, twice as long after each trial
/// up to the longest wait. Only a session that held for [`TRIAL_HELD`] starts the waits over, so a
/// network that keeps cutting them moves the client less and less often.
const TRIAL: Duration = Duration::from_secs(10);
const TRIAL_MAX: Duration = Duration::from_secs(600);
const TRIAL_HELD: Duration = Duration::from_secs(300);
/// How long the connection gone over from may take to say it has read everything, and how long its
/// stream may run on beside the next one's.
const DRAIN: Duration = Duration::from_secs(1);
const LEAVING: Duration = Duration::from_secs(3);
/// How long what was sent before a close may take to go, and the close itself.
const CLOSING: Duration = Duration::from_secs(3);
/// How long a connection opening beside one that ended may take to be gone over to.
const HANDING: Duration = Duration::from_secs(5);
/// How long after one beside it has spoken an end by the server is taken for that one's doing.
const OURS: Duration = Duration::from_secs(10);
/// How soon a connection is asked for again beside a silent session.
const BESIDE_AGAIN: Duration = Duration::from_millis(500);
/// How many tries in a row WebRTC may find no path, after a session that had one, before that is
/// said.
const BLOCKED: u32 = 2;
/// The frames whose acknowledgment still belongs to the connection in use.
const FRAMES: usize = 256;
/// The verbs that set something, by what stands before their first comma: the last of each is said
/// again on a new connection.
const LASTING: [&str; 7] = ["s", "vb", "ab", "_arg_fps", "_rc", "_crf", "p"];
/// The setting that names which of those beside it the user picked just now. A new connection is told
/// the settings without it: what was picked once is no pick again.
pub const PICKED: &str = "picked";

enum Command {
    Control(String),
    Settings(Map<String, Value>),
    Ack(u16, f32),
    Microphone(Bytes),
    Webcam(u8, u8, Bytes),
    Choose(TransportChoice, oneshot::Sender<Result<()>>),
    Drained(Duration, oneshot::Sender<bool>),
    Close(oneshot::Sender<()>),
}

/// What the reader of a connection tells of it, by the connection's number.
enum Told {
    Mode(u64, String),
    /// The display's owner is gone, and this client is to own it.
    Owner(u64),
    Ended(u64),
}

/// What the readers of the connections share.
struct Feed {
    events: mpsc::Sender<TransportEvent>,
    told: mpsc::UnboundedSender<Told>,
    /// Whether the display's owner is gone and nobody has heard of it yet: once is enough.
    ownerless: AtomicBool,
    /// The connection in use, whose every other word is the session's.
    current: AtomicU64,
    /// The connection whose picture and sound are the session's.
    streaming: Mutex<u64>,
    /// The last frames of the connection in use.
    frames: Mutex<VecDeque<u16>>,
}

impl Feed {
    /// Hand on what connection `number` brings until it ends; of one gone over from, the picture and
    /// the sound alone, until the next one's picture begins.
    async fn read(self: Arc<Self>, number: u64, session: Arc<dyn NativeTransport>) {
        // The mode it said last.
        let mut last: Option<String> = None;
        while let Some(event) = session.recv_event().await {
            match &event {
                TransportEvent::VideoFrame(_)
                | TransportEvent::JpegStripe(_)
                | TransportEvent::StillUpdate(_)
                | TransportEvent::AudioPacket(_) => self.media(number, event),
                // The carrier's own to say: a connection killed for the next one is no session's end.
                TransportEvent::ConnectionChanged(_) | TransportEvent::Notice(_) => {}
                // Of one gone over from, that it was superseded is no news.
                _ if self.current.load(Ordering::Acquire) != number => {}
                TransportEvent::ServerSettings(settings) => {
                    let mode = settings.get("mode").and_then(|mode| mode.get("value"));
                    if let Some(mode) = mode.and_then(Value::as_str)
                        && last.as_deref() != Some(mode)
                    {
                        last = Some(mode.to_owned());
                        let _ = self.told.send(Told::Mode(number, mode.to_owned()));
                    }
                    let _ = self.events.send(event).await;
                }
                TransportEvent::ControlText(text) if text.starts_with("DISPLAY_OWNER ") => {
                    if !self.ownerless.swap(true, Ordering::AcqRel) {
                        let _ = self.told.send(Told::Owner(number));
                    }
                }
                _ => {
                    let _ = self.events.send(event).await;
                }
            }
        }
        let _ = self.told.send(Told::Ended(number));
    }

    fn media(&self, number: u64, event: TransportEvent) {
        let mut streaming = self.streaming.lock();
        let picture = match &event {
            TransportEvent::VideoFrame(frame) => Some(frame.frame_id),
            TransportEvent::JpegStripe(stripe) => Some(stripe.frame_id),
            _ => None,
        };
        if picture.is_some() && *streaming < number {
            *streaming = number;
            self.frames.lock().clear();
        }
        if *streaming != number {
            return;
        }
        if let Some(frame) = picture {
            let mut frames = self.frames.lock();
            if frames.back() != Some(&frame) {
                if frames.len() == FRAMES {
                    frames.pop_front();
                }
                frames.push_back(frame);
            }
        }
        if self.events.try_send(event).is_err() {
            debug!("the session's events wait; a media event is let go");
        }
    }
}

/// A connection that is open.
struct Open {
    session: Arc<dyn NativeTransport>,
    /// Itself again where it is the WebSockets session, which alone moves between links.
    sockets: Option<Arc<WsTransport>>,
    wire: Wire,
    outcome: Outcome,
}

/// The connection in use.
struct Current {
    open: Open,
    number: u64,
    since: Instant,
    silent: Option<watch::Receiver<bool>>,
    /// Until when the one beside it is waited for, once this one ended.
    ended: Option<tokio::time::Instant>,
}

/// What is opened beside the connection in use.
enum Beside {
    /// A session whose path has shown that it holds, or none.
    Trial(Option<wt::Session>),
    Opened(Option<Open>),
}

/// What the application has set, which a new connection does not know.
struct Lasting {
    settings: Map<String, Value>,
    verbs: BTreeMap<&'static str, String>,
    /// Each of `VIDEO`, `AUDIO` and `MICROPHONE` that was stopped or started last.
    pipelines: BTreeMap<String, bool>,
}

impl Lasting {
    fn note(&mut self, config: &mut ClientConfig, text: &str) {
        let (verb, rest) = text.split_once(',').unwrap_or((text, ""));
        if verb == "r"
            && let Some((width, height)) = rest.split(',').next().and_then(|r| r.split_once('x'))
            && let (Ok(width), Ok(height)) = (width.parse(), height.parse())
        {
            (config.initial_width, config.initial_height) = (width, height);
        } else if let Some(lasting) = LASTING.iter().find(|lasting| **lasting == verb) {
            self.verbs.insert(lasting, text.to_owned());
        } else if let Some(name) = text.strip_prefix("START_") {
            self.pipelines.insert(name.to_owned(), true);
        } else if let Some(name) = text.strip_prefix("STOP_") {
            self.pipelines.insert(name.to_owned(), false);
        }
    }

    /// Say it all to a connection just opened, which has asked for picture and sound already.
    async fn say(&self, session: &dyn NativeTransport) {
        if !self.settings.is_empty() {
            let _ = session.send_settings(self.settings.clone()).await;
        }
        self.say_verbs(session).await;
    }

    /// All the settings there are, those a session begins with among them.
    fn all_settings(&self, config: &ClientConfig) -> Map<String, Value> {
        let mut settings = build_initial_settings(config);
        settings.extend(self.settings.clone());
        settings
    }

    async fn say_verbs(&self, session: &dyn NativeTransport) {
        let stops = self
            .pipelines
            .iter()
            .filter_map(|(name, on)| match (name.as_str(), on) {
                ("VIDEO" | "AUDIO", true) => None,
                (_, true) => Some(format!("START_{name}")),
                (_, false) => Some(format!("STOP_{name}")),
            });
        for text in self.verbs.values().cloned().chain(stops) {
            let _ = session.send_control(text).await;
        }
    }
}

/// What opening a connection takes, for the tasks that open one beside the other.
#[derive(Clone)]
struct Opener {
    config: ClientConfig,
    http: Option<SelkiesHttpClient>,
    /// When one opened beside the connection in use spoke to the server last, which ends the one in
    /// use for it.
    begun: Arc<Mutex<Option<Instant>>>,
}

impl Opener {
    fn has_begun(&self) -> bool {
        self.begun.lock().is_some_and(|at| at.elapsed() < OURS)
    }

    /// The session over a WebSocket that is open.
    async fn speak(&self, link: Link, outcome: Outcome) -> Result<Open> {
        *self.begun.lock() = Some(Instant::now());
        let sockets = Arc::new(WsTransport::over(link, &self.config).await?);
        Ok(Open {
            session: Arc::clone(&sockets) as Arc<dyn NativeTransport>,
            sockets: Some(sockets),
            wire: Wire::WebSocket,
            outcome,
        })
    }

    async fn over(&self, session: wt::Session) -> Result<Open> {
        *self.begun.lock() = Some(Instant::now());
        let link = session.begin().await;
        let link = link.map_err(|e| ClientCoreError::Transport(e.to_string()))?;
        let sockets = Arc::new(WsTransport::over(link, &self.config).await?);
        Ok(Open {
            session: Arc::clone(&sockets) as Arc<dyn NativeTransport>,
            sockets: Some(sockets),
            wire: Wire::WebTransport,
            outcome: Outcome::Opened,
        })
    }

    /// A WebTransport session where the server has one and the network carries it, and why not.
    async fn session(&self) -> (Option<Open>, Outcome) {
        let Some(http) = &self.http else {
            return (None, Outcome::None);
        };
        let (session, outcome) = wt::open(http, &self.config.endpoint, false).await;
        let Some(session) = session else {
            return (None, outcome);
        };
        match self.over(session).await {
            Ok(open) => (Some(open), outcome),
            Err(_) => (None, Outcome::Blocked),
        }
    }

    /// The session over WebRTC, which has the time of its own for its relays.
    async fn rtc(&self) -> Result<Open> {
        let link = rtc::link(&self.config, self.http.as_ref()).await?;
        let sockets = Arc::new(WsTransport::over(link, &self.config).await?);
        Ok(Open {
            session: Arc::clone(&sockets) as Arc<dyn NativeTransport>,
            sockets: Some(sockets),
            wire: Wire::WebRtc,
            outcome: Outcome::None,
        })
    }

    /// The WebSockets session on whichever link carries it, a WebTransport session if `asks`.
    async fn sockets(&self, asks: bool) -> Result<Open> {
        let mut outcome = Outcome::None;
        if asks {
            match self.session().await {
                (Some(open), _) => return Ok(open),
                (None, why) => outcome = why,
            }
        }
        let link = WsTransport::link(&self.config).await?;
        // The server is reached now: the network came back between the two, and may carry a session.
        if outcome == Outcome::Unreached
            && let Some(http) = &self.http
        {
            let (session, why) = wt::open(http, &self.config.endpoint, false).await;
            if let Some(session) = session {
                return self.over(session).await;
            }
            outcome = why;
        }
        self.speak(link, outcome).await
    }
}

/// How the client fares with WebTransport on this network.
#[derive(Debug)]
struct Luck {
    opened: bool,
    failed: u32,
    wait: Duration,
}

impl Luck {
    /// Whether a session is asked for, rather than tried beside the WebSocket later: not once an offer
    /// came to nothing for a client that never had one, or twice in a row for one that had.
    fn asks(&self) -> bool {
        self.failed < if self.opened { 2 } else { 1 }
    }

    fn note(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Opened => self.opened = true,
            Outcome::Blocked => self.failed += 1,
            Outcome::None | Outcome::Unreached => {}
        }
    }

    /// A session ended that had held for `held`.
    fn left(&mut self, held: Duration, cut: bool) {
        if held >= HELD {
            self.failed = 0;
        } else if cut {
            self.failed += 1;
        }
        if held >= TRIAL_HELD {
            self.wait = TRIAL;
        }
    }
}

/// How the supervision went on.
enum Next {
    Go,
    /// The connection in use ended.
    Lost,
    Closed(Option<oneshot::Sender<()>>),
}

struct Supervisor {
    opener: Opener,
    feed: Arc<Feed>,
    shared: Arc<Shared>,
    commands: mpsc::Receiver<Command>,
    told: mpsc::UnboundedReceiver<Told>,
    /// Ends it whatever it waits for.
    end: watch::Receiver<bool>,
    current: Current,
    /// The mode the server is in.
    mode: String,
    choice: TransportChoice,
    luck: Luck,
    lasting: Lasting,
    beside: Option<JoinHandle<Beside>>,
    trial: Option<tokio::time::Instant>,
    /// The connection gone over from, and when it ends.
    leaving: Option<(Arc<dyn NativeTransport>, tokio::time::Instant)>,
    again: Duration,
}

/// What the handle reads without asking the supervisor.
struct Shared {
    status: RwLock<ConnectionStatus>,
    session: RwLock<Arc<dyn NativeTransport>>,
    wire: RwLock<Wire>,
}

/// The transport the application holds.
pub struct Carrier {
    shared: Arc<Shared>,
    commands: mpsc::Sender<Command>,
    /// Ends the supervision where the server holds up what it is at ([`Supervisor::run`]).
    end: watch::Sender<bool>,
    events: AsyncMutex<mpsc::Receiver<TransportEvent>>,
}

/// A name for this client by which the server knows it when it comes back, and tells it from another.
fn client_id() -> String {
    let mut bytes = [0u8; 16];
    // Without randomness it is a stranger to itself, which costs it a display it shares.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The next end of a wait that may not be there.
async fn at(when: Option<tokio::time::Instant>) {
    match when {
        Some(when) => tokio::time::sleep_until(when).await,
        None => std::future::pending().await,
    }
}

/// Whether silence of the path begins or ends; for ever where nobody would say so.
async fn silence(silent: &mut Option<watch::Receiver<bool>>) -> bool {
    if let Some(told) = silent
        && told.changed().await.is_ok()
    {
        return *told.borrow_and_update();
    }
    std::future::pending().await
}

async fn opened(beside: &mut Option<JoinHandle<Beside>>) -> Beside {
    match beside {
        Some(task) => task.await.unwrap_or(Beside::Opened(None)),
        None => std::future::pending().await,
    }
}

/// The server's mode, `None` from one that says none; an error where its certificate is one its user
/// has not trusted, which the session's connection would only meet again.
async fn server_mode(http: Option<&SelkiesHttpClient>) -> Result<Option<String>> {
    let Some(http) = http else {
        return Ok(None);
    };
    match tokio::time::timeout(STATUS, http.status()).await {
        Ok(Ok(status)) => Ok(Some(status.current_mode).filter(|mode| !mode.is_empty())),
        Ok(Err(untrusted @ ClientCoreError::Untrusted(_))) => Err(untrusted),
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

/// The mode the server goes over to from `mode` before `until`; `None` where it does not, or does not
/// answer, which is no such change but an outage.
async fn turned(http: Option<&SelkiesHttpClient>, mode: &str, until: Instant) -> Option<String> {
    let http = http?;
    while Instant::now() < until {
        // It names none while the one is over and the next has not begun.
        let said = http.status().await.ok()?.current_mode;
        if !said.is_empty() && said != mode {
            return Some(said);
        }
        tokio::time::sleep(TURN).await;
    }
    None
}

/// Has the server go over to `mode`, for every client.
async fn switch(http: Option<&SelkiesHttpClient>, mode: &str) -> Result<()> {
    let http =
        http.ok_or_else(|| ClientCoreError::Unsupported("no HTTP to the server".to_owned()))?;
    let switching = tokio::time::timeout(OPENING, http.switch_mode(mode)).await;
    let late = |_| ClientCoreError::Http("the server did not switch in time".to_owned());
    switching.map_err(late)?
}

/// Whether this client may have the server go over to WebSockets, which is then for every client:
/// one that only watches may not, nor any where the server keeps its mode.
async fn may_leave(opener: &Opener) -> bool {
    let Some(http) = opener.http.as_ref() else {
        return false;
    };
    let status = tokio::time::timeout(STATUS, http.status()).await;
    let allows = matches!(status, Ok(Ok(status)) if status.enable_dual_mode);
    allows && !opener.config.watches()
}

/// Open a connection in `mode`.
async fn open(opener: &Opener, mode: &str, asks: bool) -> Result<Open> {
    if mode == "webrtc" {
        return match opener.rtc().await {
            Err(ClientCoreError::Blocked { .. }) => Err(ClientCoreError::Blocked {
                leave: may_leave(opener).await,
            }),
            opened => opened,
        };
    }
    let opening = tokio::time::timeout(OPENING, opener.sockets(asks && mode == "webtransport"));
    let late = |_| ClientCoreError::Unreached {
        why: Unreached::NoAnswer,
        detail: "the server did not answer in time".to_owned(),
    };
    opening.await.map_err(late)?
}

impl Carrier {
    /// Connect as `config` says, in the mode the server is in.
    pub async fn connect(mut config: ClientConfig) -> Result<Carrier> {
        config.read_address();
        if config.client_id.is_empty() {
            config.client_id = client_id();
        }
        let http = SelkiesHttpClient::new(&config).ok();
        // A server that says none, or one behind a proxy that hides it, is asked for a WebSocket.
        let mode = server_mode(http.as_ref()).await?;
        let mut mode = mode.unwrap_or_else(|| "websockets".to_owned());
        if std::mem::take(&mut config.leave_webrtc) && mode == "webrtc" {
            "websockets".clone_into(&mut mode);
            switch(http.as_ref(), &mode).await?;
        }
        let choice = config.transport_choice;
        let opener = Opener {
            config,
            http,
            begun: Arc::default(),
        };
        let asks = choice != TransportChoice::WebSockets;
        let first = open(&opener, &mode, asks).await?;
        let mut luck = Luck {
            opened: false,
            failed: 0,
            wait: TRIAL,
        };
        luck.note(first.outcome);

        let (events_tx, events) = mpsc::channel(EVENTS);
        let (commands, commands_rx) = mpsc::channel(COMMANDS);
        let (told_tx, told) = mpsc::unbounded_channel();
        let (end, ends) = watch::channel(false);
        let feed = Arc::new(Feed {
            events: events_tx,
            told: told_tx,
            ownerless: AtomicBool::new(false),
            current: AtomicU64::new(1),
            streaming: Mutex::new(1),
            frames: Mutex::default(),
        });
        let shared = Arc::new(Shared {
            status: RwLock::new(ConnectionStatus::Connected),
            session: RwLock::new(Arc::clone(&first.session)),
            wire: RwLock::new(first.wire),
        });
        let supervisor = Supervisor {
            opener,
            feed: Arc::clone(&feed),
            shared: Arc::clone(&shared),
            commands: commands_rx,
            told,
            end: ends,
            current: Current {
                silent: first.sockets.as_ref().and_then(|s| s.silent()),
                open: first,
                number: 1,
                since: Instant::now(),
                ended: None,
            },
            mode,
            choice,
            luck,
            lasting: Lasting {
                settings: Map::new(),
                verbs: BTreeMap::new(),
                pipelines: BTreeMap::new(),
            },
            beside: None,
            trial: None,
            leaving: None,
            again: AGAIN,
        };
        tokio::spawn(supervisor.run());
        Ok(Carrier {
            shared,
            commands,
            end,
            events: AsyncMutex::new(events),
        })
    }

    /// What carries the session now.
    pub fn wire(&self) -> Wire {
        *self.shared.wire.read()
    }

    async fn command(&self, command: Command) -> Result<()> {
        let sent = self.commands.send(command).await;
        sent.map_err(|_| ClientCoreError::Transport("the session is closed".to_owned()))
    }
}

impl Supervisor {
    async fn say(&self, event: TransportEvent) {
        let _ = self.feed.events.send(event).await;
    }

    async fn status(&self, status: ConnectionStatus) {
        *self.shared.status.write() = status;
        self.say(TransportEvent::ConnectionChanged(status)).await;
    }

    /// Whether a WebTransport session is wanted.
    fn wants_session(&self) -> bool {
        self.mode == "webtransport" && self.choice != TransportChoice::WebSockets
    }

    /// Say what carries the session, and why not what the server's mode is.
    async fn say_wire(&self) {
        let wire = self.current.open.wire;
        *self.shared.wire.write() = wire;
        // Nothing is missing yet where one is just being opened.
        let missing = self.wants_session() && wire == Wire::WebSocket && self.beside.is_none();
        let reason = missing.then(|| {
            if self.luck.failed > 0 || self.current.open.outcome == Outcome::Unreached {
                "network"
            } else if wt::can_ask(&self.opener.config.endpoint) {
                "none"
            } else {
                "address"
            }
        });
        let in_use = InUse {
            wire,
            mode: self.mode.clone(),
            choice: self.choice,
            reason: reason.map(str::to_owned),
        };
        self.say(TransportEvent::InUse(in_use)).await;
    }

    fn read(&self) {
        let session = Arc::clone(&self.current.open.session);
        tokio::spawn(Arc::clone(&self.feed).read(self.current.number, session));
    }

    /// Supervise until the session is over or the application leaves it. Whatever is waited for, the
    /// room a server that does not read leaves for a message among it, ends with the carrier.
    async fn run(mut self) {
        let mut end = self.end.clone();
        let closed = tokio::select! {
            closed = self.supervise() => closed,
            _ = end.changed() => None,
        };
        self.drop_beside();
        if let Some((left, _)) = self.leaving.take() {
            let _ = left.close().await;
        }
        let _ = self.current.open.session.close().await;
        if let Some(told) = closed {
            *self.shared.status.write() = ConnectionStatus::Disconnected;
            let _ = told.send(());
        }
    }

    /// Go on until the end, and return who is to hear of it.
    async fn supervise(&mut self) -> Option<oneshot::Sender<()>> {
        self.read();
        self.status(ConnectionStatus::Connected).await;
        self.say_wire().await;
        self.plan_trial();
        loop {
            match self.step().await {
                Next::Go => {}
                Next::Lost => {
                    if let Some(closed) = self.reconnect().await {
                        return closed;
                    }
                }
                Next::Closed(told) => return told,
            }
        }
    }

    async fn step(&mut self) -> Next {
        tokio::select! {
            biased;
            Some(told) = self.told.recv() => match told {
                Told::Ended(number) if number == self.current.number => self.ended().await,
                Told::Mode(number, mode) if number == self.current.number => {
                    if mode != self.mode {
                        self.mode = mode;
                        self.luck.failed = 0;
                        self.follow().await;
                    }
                }
                Told::Owner(number) => {
                    self.feed.ownerless.store(false, Ordering::Release);
                    if number == self.current.number {
                        self.claim().await;
                    }
                }
                Told::Ended(_) | Told::Mode(..) => {}
            },
            command = self.commands.recv() => match command {
                None => return Next::Closed(None),
                Some(Command::Close(told)) => return Next::Closed(Some(told)),
                Some(command) => self.command(command).await,
            },
            silent = silence(&mut self.current.silent) => {
                // A peer connection has no other beside it: it is opened anew.
                if self.current.open.wire == Wire::WebRtc {
                    if silent {
                        info!("The WebRTC session went silent; opening it again.");
                        return Next::Lost;
                    }
                    return Next::Go;
                }
                // The server has gone over to the one beside it already.
                if self.beside.is_some() && self.opener.has_begun() {
                    return Next::Go;
                }
                self.drop_beside();
                if silent {
                    let wire = self.current.open.wire;
                    info!("The {wire:?} session went silent; opening another connection beside it.");
                    self.replace(self.wants_session() && self.luck.asks(), true);
                    self.status(ConnectionStatus::Reconnecting).await;
                } else {
                    self.status(ConnectionStatus::Connected).await;
                }
            }
            beside = opened(&mut self.beside) => {
                self.beside = None;
                match beside {
                    Beside::Trial(Some(session)) => self.take(session).await,
                    Beside::Opened(Some(open)) => self.go_over(open).await,
                    Beside::Trial(None) => self.plan_trial(),
                    Beside::Opened(None) => {
                        // Asked for a session at once, and it came to nothing.
                        self.luck.failed = self.luck.failed.max(1);
                        self.say_wire().await;
                        self.plan_trial();
                    }
                }
            }
            () = at(self.trial) => {
                self.trial = None;
                self.luck.wait = (2 * self.luck.wait).min(TRIAL_MAX);
                let opener = self.opener.clone();
                self.beside = Some(tokio::spawn(async move {
                    let Some(http) = &opener.http else {
                        return Beside::Trial(None);
                    };
                    Beside::Trial(wt::open(http, &opener.config.endpoint, true).await.0)
                }));
            }
            () = at(self.leaving.as_ref().map(|(_, until)| *until)) => {
                self.end_leaving();
            }
            () = at(self.current.ended) => self.drop_beside(),
        }
        if self.current.ended.is_some() && self.beside.is_none() {
            return Next::Lost;
        }
        Next::Go
    }

    /// How the connection in use ended. That the server ended it for the one beside it says nothing of
    /// the session.
    fn ending(&self) -> Ending {
        let sockets = self.current.open.sockets.as_ref();
        let ending = sockets.map_or(Ending::Broken, |sockets| sockets.ending());
        if self.opener.has_begun() && ending.for_good().is_some() {
            return Ending::Broken;
        }
        ending
    }

    /// The connection in use ended: one beside it, open or opening, is the session's next, unless the
    /// session itself is over.
    async fn ended(&mut self) {
        self.current.ended = Some(tokio::time::Instant::now() + HANDING);
        self.current.silent = None;
        if self.ending().for_good().is_some() {
            self.drop_beside();
        }
        let opening = self.beside.as_ref().is_some_and(|b| !b.is_finished());
        if opening && *self.shared.status.read() != ConnectionStatus::Reconnecting {
            self.status(ConnectionStatus::Reconnecting).await;
        }
    }

    /// Close the connection gone over from: the one in use has the picture and the sound now.
    fn end_leaving(&mut self) {
        let mut streaming = self.feed.streaming.lock();
        *streaming = (*streaming).max(self.current.number);
        if let Some((left, _)) = self.leaving.take() {
            tokio::spawn(async move { left.close().await });
        }
    }

    fn drop_beside(&mut self) {
        self.trial = None;
        if let Some(beside) = self.beside.take() {
            beside.abort();
        }
    }

    /// Open a connection beside the one in use, a session first if `asks`; else, or where none
    /// opened, a WebSocket if `insists`, over and over.
    fn replace(&mut self, asks: bool, insists: bool) {
        self.drop_beside();
        let opener = self.opener.clone();
        self.beside = Some(tokio::spawn(async move {
            if !insists {
                return Beside::Opened(opener.session().await.0);
            }
            loop {
                if let Ok(Ok(open)) = tokio::time::timeout(OPENING, opener.sockets(asks)).await {
                    return Beside::Opened(Some(open));
                }
                tokio::time::sleep(BESIDE_AGAIN).await;
            }
        }));
    }

    /// Plan the trial of a session beside the WebSocket the client fell back to: the network may carry
    /// UDP by then. Clients that lost it together do not come back together.
    fn plan_trial(&mut self) {
        let current = &self.current.open;
        let waits = self.trial.is_none() && self.beside.is_none();
        if !waits || current.wire != Wire::WebSocket || !self.wants_session() {
            return;
        }
        if current.outcome == Outcome::None && self.luck.failed == 0 {
            return;
        }
        let mut byte = [0];
        let _ = aws_lc_rs::rand::fill(&mut byte);
        let wait = self.luck.wait + self.luck.wait * u32::from(byte[0]) / 1024;
        self.trial = Some(tokio::time::Instant::now() + wait);
    }

    /// Go to the link the server's mode and the user's choice name.
    async fn follow(&mut self) {
        self.drop_beside();
        match (self.current.open.wire, self.wants_session()) {
            (Wire::WebSocket, true) => self.replace(true, false),
            (Wire::WebTransport, false) => self.replace(false, true),
            _ => {}
        }
        self.say_wire().await;
    }

    /// Take a trial whose path held, once the WebSocket has read all that was sent before: what the
    /// application sends meanwhile waits, and goes to the session.
    async fn take(&mut self, session: wt::Session) {
        if let Some(sockets) = self.current.open.sockets.clone() {
            sockets.drained(DRAIN).await;
        }
        match self.opener.over(session).await {
            Ok(open) => self.go_over(open).await,
            Err(e) => {
                debug!("the session tried did not begin: {e}");
                self.plan_trial();
            }
        }
    }

    /// Go over to `open`, the picture and the sound of the connection in use running on until its own
    /// begin.
    async fn go_over(&mut self, open: Open) {
        info!("Going over to {:?}.", open.wire);
        self.end_leaving();
        let held = self.current.since.elapsed();
        let silent = self.current.silent.as_ref().is_some_and(|s| *s.borrow());
        if self.current.open.wire == Wire::WebTransport {
            self.luck.left(held, true);
        } else {
            self.luck.failed = 0;
        }
        self.luck.note(open.outcome);
        // The network keeps the client off a session, however long the last one had held.
        if open.wire == Wire::WebSocket && self.wants_session() {
            self.luck.failed = self.luck.failed.max(1);
        }
        self.take_up(open).await;
        // It has no picture to bring, and what it still holds is not to reach the server any more.
        if silent {
            self.end_leaving();
        }
        if *self.shared.status.read() != ConnectionStatus::Connected {
            self.status(ConnectionStatus::Connected).await;
        }
        self.say_wire().await;
        self.plan_trial();
    }

    /// Take over the display this client controlled beside its owner. The server waits for the
    /// settings, and gives the display up without them; the size goes too, since the settings of a
    /// client that is there already lay nothing out.
    async fn claim(&self) {
        info!("This client owns the display now.");
        let session = self.current.open.session.as_ref();
        let config = &self.opener.config;
        let _ = session
            .send_settings(self.lasting.all_settings(config))
            .await;
        self.lasting.say_verbs(session).await;
        let size = encoder::resize(config.initial_width, config.initial_height);
        let _ = session.send_control(size).await;
    }

    /// Make `open` the connection in use, the last one ending by and by.
    async fn take_up(&mut self, open: Open) {
        let next = Current {
            silent: open.sockets.as_ref().and_then(|s| s.silent()),
            open,
            number: self.current.number + 1,
            since: Instant::now(),
            ended: None,
        };
        self.lasting.say(next.open.session.as_ref()).await;
        self.opener.begun = Arc::default();
        *self.shared.session.write() = Arc::clone(&next.open.session);
        self.feed.current.store(next.number, Ordering::Release);
        let last = std::mem::replace(&mut self.current, next);
        let until = tokio::time::Instant::now() + LEAVING;
        self.leaving = Some((last.open.session, until));
        // What it has room for is not known yet, whatever the last one had. Told here and by nothing
        // else, as only a connection that is another one finds it out anew.
        let begins = format!("WEBCAM_BITRATE {}", room::START);
        self.say(TransportEvent::ControlText(begins)).await;
        self.read();
    }

    /// Open the session anew after its connection ended; the end of the carrier where the server said
    /// that there is no coming back, or the application closed it meanwhile.
    async fn reconnect(&mut self) -> Option<Option<oneshot::Sender<()>>> {
        let ending = self.ending();
        self.drop_beside();
        self.end_leaving();
        if let Some(why) = ending.for_good() {
            if !why.is_empty() {
                self.say(TransportEvent::Notice(why)).await;
            }
            self.status(ConnectionStatus::Failed).await;
            return Some(None);
        }
        let held = self.current.since.elapsed();
        if self.current.open.wire == Wire::WebTransport {
            self.luck.left(held, matches!(ending, Ending::Broken));
        }
        let too_soon = matches!(ending, Ending::Closed { code: TOO_SOON, .. });
        if held >= HELD || too_soon {
            self.again = AGAIN;
        }
        let turning = Instant::now() + TURNING;
        let mut at_once = false;
        let mut blocked = 0;
        if *self.shared.status.read() != ConnectionStatus::Reconnecting {
            self.status(ConnectionStatus::Reconnecting).await;
        }
        'again: loop {
            let wait = if at_once && Instant::now() < turning {
                TURN
            } else {
                let wait = self.again;
                self.again = (2 * self.again).min(AGAIN_MAX);
                wait
            };
            let (opener, mode) = (self.opener.clone(), self.mode.clone());
            let wants = self.choice != TransportChoice::WebSockets;
            let asks = wants && self.luck.asks();
            let opening = async move {
                let http = opener.http.as_ref();
                let next = tokio::select! {
                    Some(next) = turned(http, &mode, turning) => Some(next),
                    () = tokio::time::sleep(wait) => None,
                };
                if let Some(mode) = next {
                    return (open(&opener, &mode, wants).await, mode);
                }
                match server_mode(http).await {
                    Ok(said) => {
                        let mode = said.unwrap_or(mode);
                        (open(&opener, &mode, asks).await, mode)
                    }
                    Err(e) => (Err(e), mode),
                }
            };
            tokio::pin!(opening);
            let (opened, mode) = loop {
                tokio::select! {
                    opened = &mut opening => break opened,
                    command = self.commands.recv() => match command {
                        None => return Some(None),
                        Some(Command::Close(told)) => return Some(Some(told)),
                        // Another way to the server is taken at once.
                        Some(Command::Choose(choice, told)) => {
                            let _ = told.send(self.choose(choice).await);
                            // There is nothing to open one beside.
                            self.drop_beside();
                            self.again = AGAIN;
                            continue 'again;
                        }
                        // What was typed at a session that is gone is not for the next one.
                        Some(command) => self.note(&command),
                    },
                }
            };
            if mode != self.mode {
                self.mode = mode;
                self.luck.failed = 0;
                self.again = AGAIN;
                at_once = true;
            }
            match opened {
                Ok(open) => {
                    self.luck.note(open.outcome);
                    self.take_up(open).await;
                    self.end_leaving();
                    self.status(ConnectionStatus::Connected).await;
                    self.say_wire().await;
                    self.plan_trial();
                    return None;
                }
                Err(ClientCoreError::Untrusted(certificate)) => {
                    self.say(TransportEvent::UntrustedCertificate(certificate))
                        .await;
                    self.status(ConnectionStatus::Failed).await;
                    return Some(None);
                }
                Err(e @ (ClientCoreError::Auth(_) | ClientCoreError::Tls(_))) => {
                    self.say(TransportEvent::Refused(Arc::new(e))).await;
                    self.status(ConnectionStatus::Failed).await;
                    return Some(None);
                }
                Err(ClientCoreError::Blocked { leave }) => {
                    blocked += 1;
                    if blocked == BLOCKED {
                        self.say(TransportEvent::Blocked { leave }).await;
                    }
                }
                Err(e) => debug!("not connected again yet: {e}"),
            }
        }
    }

    /// Remember what a command sets.
    fn note(&mut self, command: &Command) {
        match command {
            Command::Control(text) => self.lasting.note(&mut self.opener.config, text),
            Command::Settings(settings) => {
                let lasting = settings.iter().filter(|(key, _)| *key != PICKED);
                let lasting = lasting.map(|(key, value)| (key.clone(), value.clone()));
                self.lasting.settings.extend(lasting);
            }
            _ => {}
        }
    }

    async fn command(&mut self, command: Command) {
        self.note(&command);
        let session = Arc::clone(&self.current.open.session);
        let sent = match command {
            Command::Control(text) => session.send_control(text).await,
            Command::Settings(settings) => session.send_settings(settings).await,
            Command::Ack(frame, decode_ms) => {
                // A frame of the connection gone over from is nothing this one counts.
                if *self.feed.streaming.lock() != self.current.number
                    || !self.feed.frames.lock().contains(&frame)
                {
                    return;
                }
                session.send_frame_ack(frame, decode_ms).await
            }
            Command::Microphone(packet) => session.send_mic_opus(packet).await,
            Command::Webcam(codec, flags, payload) => {
                session.send_webcam_frame(codec, flags, payload).await
            }
            Command::Choose(choice, told) => {
                let chosen = self.choose(choice).await;
                let _ = told.send(chosen);
                return;
            }
            Command::Drained(most, told) => {
                // The answer is not waited for here: what comes behind it goes on meanwhile.
                tokio::spawn(async move { told.send(session.drained(most).await) });
                return;
            }
            Command::Close(_) => return,
        };
        if let Err(e) = sent {
            debug!("not sent: {e}");
        }
    }

    /// Take the user's choice. The WebSocket is this client's own to choose in either mode of the
    /// WebSockets session; anything else the server is asked to switch to, for every client.
    async fn choose(&mut self, choice: TransportChoice) -> Result<()> {
        let mode = match choice {
            TransportChoice::Automatic => None,
            TransportChoice::WebSockets => (self.mode == "webrtc").then_some("websockets"),
            TransportChoice::WebTransport => Some("webtransport"),
            TransportChoice::WebRtc => Some("webrtc"),
        };
        if let Some(mode) = mode.filter(|mode| *mode != self.mode) {
            switch(self.opener.http.as_ref(), mode).await?;
        }
        self.choice = choice;
        self.opener.config.transport_choice = choice;
        self.luck.failed = 0;
        self.follow().await;
        Ok(())
    }
}

impl NativeTransport for Carrier {
    fn capabilities(&self) -> TransportCapabilities {
        self.shared.session.read().capabilities()
    }

    fn status(&self) -> ConnectionStatus {
        *self.shared.status.read()
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        self.shared.session.read().telemetry()
    }

    fn recv_event(&self) -> BoxFuture<'_, Option<TransportEvent>> {
        Box::pin(async move { self.events.lock().await.recv().await })
    }

    fn send_control(&self, text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.command(Command::Control(text)))
    }

    fn send_settings(&self, settings: Map<String, Value>) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.command(Command::Settings(settings)))
    }

    fn send_frame_ack(&self, frame_id: u16, decode_ms: f32) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.command(Command::Ack(frame_id, decode_ms)))
    }

    fn send_mic_opus(&self, opus_packet: Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.command(Command::Microphone(opus_packet)))
    }

    fn send_webcam_frame(
        &self,
        codec_byte: u8,
        flags: u8,
        payload: Bytes,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.command(Command::Webcam(codec_byte, flags, payload)))
    }

    fn drained(&self, most: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let (told, drained) = oneshot::channel();
            let asked = self.command(Command::Drained(most, told)).await;
            asked.is_ok() && drained.await.unwrap_or(false)
        })
    }

    fn choose(&self, choice: TransportChoice) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (told, chosen) = oneshot::channel();
            self.command(Command::Choose(choice, told)).await?;
            let gone = |_| ClientCoreError::Transport("the session is closed".to_owned());
            chosen.await.map_err(gone)?
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (told, closed) = oneshot::channel();
            let closing = async {
                if self.command(Command::Close(told)).await.is_ok() {
                    let _ = closed.await;
                }
            };
            if tokio::time::timeout(CLOSING, closing).await.is_err() {
                *self.shared.status.write() = ConnectionStatus::Disconnected;
                let _ = self.end.send(true);
            }
            Ok(())
        })
    }
}

/// The transport kind the interface shows for `wire`.
pub fn kind(wire: Wire) -> TransportKind {
    match wire {
        Wire::WebSocket | Wire::WebTransport => TransportKind::WebSockets,
        Wire::WebRtc => TransportKind::WebRtc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_connection_is_told_what_was_set_last() {
        let mut config = ClientConfig::new("http://localhost");
        let mut lasting = Lasting {
            settings: Map::new(),
            verbs: BTreeMap::new(),
            pipelines: BTreeMap::new(),
        };
        for text in [
            "vb,4000",
            "r,1280x720",
            "vb,8000",
            "kd,65,0",
            "r,nonsense",
            "m,1,2,0,0",
        ] {
            lasting.note(&mut config, text);
        }
        for text in ["STOP_AUDIO", "START_VIDEO", "START_MICROPHONE"] {
            lasting.note(&mut config, text);
        }
        assert_eq!((config.initial_width, config.initial_height), (1280, 720));
        assert_eq!(
            lasting.verbs.values().collect::<Vec<_>>(),
            ["vb,8000"],
            "no keys"
        );
        let on: Vec<_> = lasting
            .pipelines
            .iter()
            .map(|(name, on)| (name.as_str(), *on))
            .collect();
        assert_eq!(
            on,
            [("AUDIO", false), ("MICROPHONE", true), ("VIDEO", true)]
        );
    }

    #[test]
    fn a_display_is_claimed_with_every_setting() {
        let mut config = ClientConfig::new("http://localhost");
        config.framerate = Some(30);
        let mut lasting = Lasting {
            settings: Map::new(),
            verbs: BTreeMap::new(),
            pipelines: BTreeMap::new(),
        };
        lasting.note(&mut config, "r,1206x2622");
        lasting
            .settings
            .insert("framerate".to_owned(), Value::from(60));
        let settings = lasting.all_settings(&config);
        assert_eq!(settings.get("displayId"), Some(&Value::from("primary")));
        assert_eq!(settings.get("initialClientWidth"), Some(&Value::from(1206)));
        assert_eq!(
            settings.get("framerate"),
            Some(&Value::from(60)),
            "what was picked since goes before what the session began with"
        );
    }

    #[test]
    fn a_network_without_udp_is_asked_once_and_then_only_tried() {
        let mut luck = Luck {
            opened: false,
            failed: 0,
            wait: TRIAL_MAX,
        };
        assert!(luck.asks());
        luck.note(Outcome::Unreached);
        assert!(luck.asks(), "the server was away, not the network's UDP");
        luck.note(Outcome::Blocked);
        assert!(!luck.asks());
        luck.note(Outcome::Opened);
        assert!(luck.asks(), "one that had a session has another try");
        luck.left(Duration::from_secs(1), true);
        assert!(!luck.asks(), "cut at once");
        luck.left(HELD, true);
        assert!(luck.asks() && luck.wait == TRIAL_MAX);
        luck.left(TRIAL_HELD, true);
        assert_eq!(luck.wait, TRIAL);
    }

    #[tokio::test]
    async fn a_server_that_reads_nothing_keeps_nobody_who_leaves() {
        use futures_util::SinkExt as _;
        use tokio_websockets::{Message, ServerBuilder};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            // It is asked for its mode first, and says none.
            drop(listener.accept().await.unwrap());
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut socket) = ServerBuilder::new().accept(stream).await.unwrap();
            for _ in 0..2_000 {
                socket.send(Message::text("DISPLAY_OWNER ")).await.unwrap();
            }
            while socket.send(Message::text("still here")).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let config = ClientConfig::new(format!("http://{address}"));
        let carrier = Carrier::connect(config).await.unwrap();
        let more_than_fits = async {
            loop {
                let _ = carrier.send_control("k".repeat(1 << 16)).await;
            }
        };
        let filled = tokio::time::timeout(Duration::from_secs(2), more_than_fits).await;
        assert!(filled.is_err());
        let left = tokio::time::timeout(Duration::from_secs(6), carrier.close()).await;
        assert!(left.is_ok(), "whoever leaves is let go");
        let gone = tokio::time::timeout(Duration::from_secs(4), serving).await;
        gone.expect("the connection ends as well").unwrap();
    }

    /// A server that says `modes` one after another, the last for ever.
    async fn says(modes: &'static [&'static str]) -> (String, JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn(async move {
            let mut modes = modes.iter().peekable();
            let mut last = "null";
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if stream.read_exact(&mut byte).await.is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                last = modes.next().unwrap_or(&last);
                let body = format!(r#"{{"current_mode":{last}}}"#);
                let length = body.len();
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close";
                let answer = format!("{head}\r\nContent-Length: {length}\r\n\r\n{body}");
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (at, serving)
    }

    #[tokio::test]
    async fn a_server_that_changes_its_mode_is_followed_and_one_that_is_away_is_let_be() {
        // Long enough that a busy machine is not taken for asking again
        const LONG: Duration = Duration::from_secs(10);
        let turn = async |at: &str, wait: Duration| {
            let http = SelkiesHttpClient::new(&ClientConfig::new(at)).ok();
            turned(http.as_ref(), "webrtc", Instant::now() + wait).await
        };
        let (at, serving) = says(&[r#""webrtc""#, "null", r#""webtransport""#]).await;
        assert_eq!(turn(&at, LONG).await.as_deref(), Some("webtransport"));
        serving.abort();
        let _ = serving.await;
        let begun = Instant::now();
        assert_eq!(turn(&at, LONG).await, None);
        assert!(begun.elapsed() < LONG, "asked once: nobody answers");

        let (at, serving) = says(&[r#""webrtc""#]).await;
        assert_eq!(
            turn(&at, 8 * TURN).await,
            None,
            "the connection alone was lost"
        );
        serving.abort();
    }

    /// A connection to a server that answers nothing, and that server's end of it.
    async fn connected() -> (Open, Peer) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ClientConfig::new(format!("http://{}", listener.local_addr().unwrap()));
        let accepting = async {
            let (stream, _) = listener.accept().await.unwrap();
            let server = tokio_websockets::ServerBuilder::new();
            server.accept(stream).await.unwrap().1
        };
        let opener = Opener {
            config,
            http: None,
            begun: Arc::default(),
        };
        let (open, peer) = tokio::join!(opener.sockets(false), accepting);
        (open.unwrap(), peer)
    }

    type Peer = tokio_websockets::WebSocketStream<tokio::net::TcpStream>;

    /// What the application holds of a supervisor: what it says to it, and what it hears.
    type Held = (mpsc::Sender<Command>, mpsc::Receiver<TransportEvent>);

    fn supervising(open: Open) -> (Supervisor, Held) {
        let (commands_tx, commands) = mpsc::channel(1);
        let (events_tx, events) = mpsc::channel(EVENTS);
        let (told_tx, told) = mpsc::unbounded_channel();
        let supervisor = Supervisor {
            feed: Arc::new(Feed {
                events: events_tx,
                told: told_tx,
                ownerless: AtomicBool::new(false),
                current: AtomicU64::new(1),
                streaming: Mutex::new(1),
                frames: Mutex::default(),
            }),
            shared: Arc::new(Shared {
                status: RwLock::new(ConnectionStatus::Connected),
                session: RwLock::new(Arc::clone(&open.session)),
                wire: RwLock::new(open.wire),
            }),
            opener: Opener {
                config: ClientConfig::new("http://127.0.0.1:1"),
                http: None,
                begun: Arc::default(),
            },
            commands,
            told,
            end: watch::channel(false).1,
            current: Current {
                silent: None,
                open,
                number: 1,
                since: Instant::now(),
                ended: None,
            },
            mode: "websockets".to_owned(),
            choice: TransportChoice::Automatic,
            luck: Luck {
                opened: false,
                failed: 0,
                wait: TRIAL,
            },
            lasting: Lasting {
                settings: Map::new(),
                verbs: BTreeMap::new(),
                pipelines: BTreeMap::new(),
            },
            beside: None,
            trial: None,
            leaving: None,
            again: AGAIN,
        };
        (supervisor, (commands_tx, events))
    }

    /// Kill the connection in use, and wait until its end is there to be read.
    async fn killed(supervisor: &mut Supervisor, peer: &mut Peer) {
        use futures_util::SinkExt as _;
        supervisor.read();
        let kill = tokio_websockets::Message::text("KILL a new primary client connected");
        peer.send(kill).await.unwrap();
        while supervisor.told.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn an_end_with_another_connection_beside_it_hands_over_to_that_one() {
        for ready in [true, false] {
            let (open, mut peer) = connected().await;
            let (mut supervisor, (_commands, mut events)) = supervising(open);
            let (next, _next_peer) = connected().await;
            let session = Arc::clone(&next.session);
            // The server ends the one in use as soon as the next one speaks.
            *supervisor.opener.begun.lock() = Some(Instant::now());
            supervisor.beside = Some(tokio::spawn(async move {
                if !ready {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Beside::Opened(Some(next))
            }));
            killed(&mut supervisor, &mut peer).await;
            while ready && !supervisor.beside.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
            // Its end, and the next one.
            for _ in 0..2 {
                assert!(matches!(supervisor.step().await, Next::Go));
            }
            assert_eq!(supervisor.current.number, 2);
            assert!(Arc::ptr_eq(&supervisor.current.open.session, &session));
            let status = *supervisor.shared.status.read();
            assert_eq!(status, ConnectionStatus::Connected);
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(event, TransportEvent::Notice(_)), "no news");
                let changed = matches!(event, TransportEvent::ConnectionChanged(_));
                assert!(!changed || !ready, "nothing was lost");
            }
        }
    }

    #[tokio::test]
    async fn a_server_that_is_reached_again_is_asked_for_a_session_again() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ClientConfig::new(format!("http://{}", listener.local_addr().unwrap()));
        let serving = tokio::spawn(async move {
            // The network is away for the first question, and there from then on.
            drop(listener.accept().await.unwrap());
            let (stream, _) = listener.accept().await.unwrap();
            let server = tokio_websockets::ServerBuilder::new();
            let (_, socket) = server.accept(stream).await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = vec![0; 4096];
            let read = stream.read(&mut asked).await.unwrap();
            let none = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
            stream.write_all(none.as_bytes()).await.unwrap();
            asked.truncate(read);
            (String::from_utf8(asked).unwrap(), socket)
        });
        let opener = Opener {
            http: SelkiesHttpClient::new(&config).ok(),
            config,
            begun: Arc::default(),
        };
        let open = tokio::time::timeout(OPENING, opener.sockets(true)).await;
        let open = open.expect("in time").unwrap();
        assert_eq!(open.wire, Wire::WebSocket);
        assert!(open.outcome == Outcome::None, "as it said the second time");
        let (asked, _socket) = serving.await.unwrap();
        assert!(asked.contains("/api/webtransport"), "{asked}");
    }

    #[tokio::test]
    async fn an_end_is_the_sessions_where_nothing_beside_it_takes_over() {
        // Killed for somebody else, long after a trial that failed, with one beside it that the server
        // knows nothing of.
        let (open, mut peer) = connected().await;
        let (mut supervisor, (_commands, mut events)) = supervising(open);
        *supervisor.opener.begun.lock() = Instant::now().checked_sub(OURS);
        supervisor.beside = Some(tokio::spawn(std::future::pending()));
        killed(&mut supervisor, &mut peer).await;
        assert!(matches!(supervisor.step().await, Next::Lost));
        assert!(matches!(supervisor.reconnect().await, Some(None)));
        let status = *supervisor.shared.status.read();
        assert_eq!(status, ConnectionStatus::Failed);
        let notices = std::iter::from_fn(|| events.try_recv().ok());
        let notices = notices.filter(|e| matches!(e, TransportEvent::Notice(_)));
        assert_eq!(notices.count(), 1, "said once");

        // Killed for the one beside it, which came to nothing: it is opened again.
        let (open, mut peer) = connected().await;
        let (mut supervisor, _held) = supervising(open);
        *supervisor.opener.begun.lock() = Some(Instant::now());
        supervisor.beside = Some(tokio::spawn(async { Beside::Opened(None) }));
        killed(&mut supervisor, &mut peer).await;
        // Its end, and then that nothing opened.
        assert!(matches!(supervisor.step().await, Next::Go));
        assert!(matches!(supervisor.step().await, Next::Lost));
        assert_eq!(supervisor.ending(), Ending::Broken);
    }
}
