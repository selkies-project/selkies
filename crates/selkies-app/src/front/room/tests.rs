/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A room as its user meets it, at a server that stands in for SealSkin's: it has the door and the
//! socket, and says what a test has it say.

use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use selkies_client_core::audio::{Chorus, OpusMicEncoder};
use selkies_client_core::decode::read_key_frame;
use selkies_client_core::{ClientConfig, VideoCodec};
use selkies_sealskin::room::{Kind, Packet, PublicId};
use selkies_ui::contract::{ClientCapabilities, InputOwnership, RoomAsk, UiCommand};
use selkies_ui::input::ViewportPreset;
use selkies_ui::room::{NAME, RoomRole};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio_websockets::{CloseCode, Message, ServerBuilder};

use crate::camera::uplink::tests::Painted;
use crate::front::capture::Capture;
use crate::front::tests::TempDirGuard;
use crate::front::{
    ActiveSession, FrontController, FrontMode, Linked, SessionCommand, SessionUpdate, tells,
};
use crate::vault::ClientVault;

const ROOM: &str = "0b1e6a52-3c4d-4e5f-8a9b-0c1d2e3f4a5b";

/// By which the packets of the room's two name their senders.
const HOST: &str = "a1b2c3d4";
const ANN: &str = "e5f6a7b8";

/// What the stand-in heard: the path of a request to the door, or what came over the socket.
#[derive(Debug, PartialEq)]
enum Came {
    Door(String),
    Socket(String),
    Said(Value),
    Sent(Vec<u8>),
}

/// The server, and what it is to send: nothing ends the socket.
struct Stand {
    port: u16,
    came: std_mpsc::Receiver<Came>,
    says: mpsc::UnboundedSender<Option<Message>>,
    _runtime: Runtime,
}

/// Who the door takes the bearer of each token for: the token they get, their role, and permission.
fn page(path: &str) -> String {
    let (token, role, permission) = match path.rsplit('=').next().unwrap_or_default() {
        "host" => ("host", "controller", "controller"),
        "own" => ("own", "viewer", "participant"),
        "invite" => {
            return format!(
                "HTTP/1.1 307 T\r\nlocation: /room/{ROOM}?token=own\r\ncontent-length: 0\r\n\r\n"
            );
        }
        "full" => {
            return "HTTP/1.1 403 F\r\ncontent-length: 4\r\nconnection: close\r\n\r\nfull".into();
        }
        _ => return "HTTP/1.1 401 U\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
    };
    let told = json!({
        "userToken": token,
        "userRole": role,
        "userPermission": permission,
        "participantJoinUrl": format!("/room/{ROOM}?token=invite"),
        "readonlyJoinUrl": format!("/room/{ROOM}?token=watch"),
    });
    let told = told.to_string().replace('"', "&quot;");
    let body = format!("<html data-collab=\"{told}\"></html>");
    let length = body.len();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nset-cookie: collab_token_{ROOM}={token}; Path=/\r\nconnection: close\r\n\r\n{body}"
    )
}

impl Stand {
    fn open() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime");
        let (tells, came) = std_mpsc::channel();
        let (says, said) = mpsc::unbounded_channel::<Option<Message>>();
        let said = Arc::new(tokio::sync::Mutex::new(said));
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("a port");
        let port = listener.local_addr().expect("its address").port();
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (tells, said) = (tells.clone(), Arc::clone(&said));
                tokio::spawn(async move { serve(stream, tells, said).await });
            }
        });
        Self {
            port,
            came,
            says,
            _runtime: runtime,
        }
    }

    fn address(&self, token: &str) -> String {
        format!("http://127.0.0.1:{}/room/{ROOM}?token={token}", self.port)
    }

    fn say(&self, what: &Value) {
        let text = Message::text(what.to_string());
        self.says.send(Some(text)).expect("it runs");
    }

    /// Sends a packet of whoever has this id.
    fn send(&self, id: &str, kind: Kind, payload: &[u8]) {
        let from = PublicId::read(id).expect("an id");
        let packet = Packet {
            from,
            kind,
            payload,
        };
        let packet = Message::binary(packet.to_bytes());
        self.says.send(Some(packet)).expect("it runs");
    }
}

async fn serve(
    mut stream: TcpStream,
    tells: std_mpsc::Sender<Came>,
    said: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<Message>>>>,
) {
    let mut head = vec![0; 8192];
    let Ok(read) = stream.peek(&mut head).await else {
        return;
    };
    let line = String::from_utf8_lossy(&head[..read]).into_owned();
    let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
    if path.starts_with("/room/") {
        let _ = stream.read(&mut head).await;
        let _ = tells.send(Came::Door(path.clone()));
        let _ = stream.write_all(page(&path).as_bytes()).await;
        return;
    }
    if !path.starts_with("/ws/room/") {
        // The stream of the session, which has nothing to show here.
        return;
    }
    let Ok((_, mut socket)) = ServerBuilder::new().accept(stream).await else {
        return;
    };
    let _ = tells.send(Came::Socket(path));
    let mut said = said.lock().await;
    loop {
        tokio::select! {
            what = said.recv() => match what.flatten() {
                Some(message) => drop(socket.send(message).await),
                None => {
                    let _ = socket.send(Message::close(Some(CloseCode::NORMAL_CLOSURE), "")).await;
                    return;
                }
            },
            came = socket.next() => match came {
                Some(Ok(came)) => {
                    if came.is_binary() {
                        let _ = tells.send(Came::Sent(came.as_payload().to_vec()));
                    }
                    if let Some(said) = came.as_text().and_then(|t| serde_json::from_str(t).ok()) {
                        let _ = tells.send(Came::Said(said));
                    }
                }
                _ => return,
            },
        }
    }
}

struct Stage {
    front: FrontController,
    stand: Stand,
    _dir: TempDirGuard,
}

impl Stage {
    fn new(label: &str) -> Self {
        let dir = TempDirGuard::new(label);
        let front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        Self {
            front,
            stand: Stand::open(),
            _dir: dir,
        }
    }

    /// Turns the window's loop until `is` so.
    fn until(&mut self, what: &str, mut is: impl FnMut(&FrontController) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.front.poll_session_events();
            if is(&self.front) {
                return;
            }
            assert!(Instant::now() < end, "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The next thing of the kind that reaches the server.
    fn came<T>(&mut self, what: &str, is: impl Fn(&Came) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.front.poll_session_events();
            match self.stand.came.recv_timeout(Duration::from_millis(5)) {
                Ok(came) => {
                    if let Some(found) = is(&came) {
                        return found;
                    }
                }
                Err(_) => assert!(Instant::now() < end, "never came: {what}"),
            }
        }
    }

    /// The next message with this action.
    fn asked(&mut self, action: &str) -> Value {
        self.came(action, |came| match came {
            Came::Said(said) if said["action"] == action => Some(said.clone()),
            _ => None,
        })
    }

    fn ask(&mut self, ask: RoomAsk) {
        self.front.execute_ui_command(UiCommand::Room(ask));
    }

    fn set(&mut self, key: &str, value: &str) {
        self.front.execute_ui_command(UiCommand::SetSetting {
            key: key.to_owned(),
            value: json!(value),
        });
    }

    /// Goes in as a guest called Ann, whom the room knows with its host.
    fn guest(label: &str) -> Self {
        let mut stage = Self::new(label);
        let address = stage.stand.address("invite");
        stage.front.connect_direct(ClientConfig::new(address));
        stage.until("the door asks for a name", |front| {
            front.ui.state.link.as_ref().is_some_and(|link| link.room)
        });
        stage.front.ui.state.set_text(NAME, "Ann");
        stage.set("link", "open");
        stage.until("the room is open", |front| {
            front
                .ui
                .state
                .room
                .as_ref()
                .is_some_and(|room| room.connected)
        });
        stage.stand.say(&state("own"));
        stage.until("who is there is known", |front| {
            front
                .ui
                .state
                .room
                .as_ref()
                .is_some_and(|room| room.people.len() == 2)
        });
        stage
    }
}

fn state(own: &str) -> Value {
    state_of(own, false)
}

/// The state of the room, in which the guest's own camera may be on.
fn state_of(own: &str, films: bool) -> Value {
    let person = |token: &str, name: &str, permission: &str| {
        let is_host = permission == "controller";
        json!({
            "token": token, "username": name, "online": true, "permission": permission,
            "has_mk": is_host, "publicId": if is_host { HOST } else { ANN }, "slot": null,
            "camera": is_host || films, "mic": is_host,
        })
    };
    let host = if own == "host" { "host" } else { "p-1" };
    json!({
        "type": "state_update", "designated_speaker": null,
        "viewers": [person(host, "Controller", "controller"), person("own", "Ann", "participant")],
    })
}

fn notices(front: &FrontController) -> Vec<&str> {
    front
        .ui
        .state
        .toasts
        .iter()
        .map(|toast| toast.message.as_str())
        .collect()
}

#[test]
fn a_guest_gives_a_name_before_the_room_knows_of_them() {
    let mut stage = Stage::new("room-guest");
    let address = stage.stand.address("invite");
    stage.front.connect_direct(ClientConfig::new(address));
    stage.until("the door asks for a name", |front| {
        front
            .ui
            .state
            .link
            .as_ref()
            .is_some_and(|link| link.room && link.typed)
    });
    while let Ok(came) = stage.stand.came.try_recv() {
        assert!(matches!(came, Came::Door(_)), "nobody is in yet: {came:?}");
    }
    stage.set("link", "cancel");
    stage.until("nobody is asked", |front| front.ui.state.link.is_none());
    assert!(stage.front.ui.state.room.is_none() && stage.front.mode == FrontMode::Hub);

    let mut stage = Stage::guest("room-named");
    assert_eq!(stage.asked("set_username")["username"], "Ann");
    assert!(stage.asked("client_resolution")["width"].as_u64() > Some(0));
    let room = stage.front.ui.state.room.as_ref().expect("a room");
    assert_eq!(room.role, RoomRole::Participant);
    assert_eq!(room.me, "own", "the link made somebody new of them");
    assert_eq!(
        stage.front.vault.prefs.room_name, "Ann",
        "for the next room"
    );
    assert!(
        stage.front.vault.prefs.saved_hosts.is_empty(),
        "a room is no host to keep"
    );
}

#[test]
fn who_opens_an_invite_again_is_who_they_were() {
    let mut stage = Stage::guest("room-again");
    let invite = stage.stand.address("invite");
    stage.front.disconnect();
    while stage.stand.came.try_recv().is_ok() {}
    stage.front.connect_direct(ClientConfig::new(invite));
    let door = stage.came("the door", |came| match came {
        Came::Door(path) => Some(path.clone()),
        _ => None,
    });
    assert!(door.ends_with("token=own"), "{door}");
}

#[test]
fn a_rooms_link_of_another_program_sends_nothing_before_its_user_says_so() {
    let mut stage = Stage::new("room-link");
    let mut config = ClientConfig::new(stage.stand.address("invite"));
    config.read_address();
    stage.front.open_link(Linked::Session(Box::new(config)));
    stage.until("the user is asked", |front| {
        front
            .ui
            .state
            .link
            .as_ref()
            .is_some_and(|link| link.room && !link.typed)
    });
    let link = stage.front.ui.state.link.clone().expect("the question");
    assert!(!link.address.contains("invite"), "{}", link.address);
    std::thread::sleep(Duration::from_millis(100));
    assert!(stage.stand.came.try_recv().is_err(), "nothing was sent");
    stage.front.ui.state.set_text(NAME, "Ann");
    stage.set("link", "open");
    assert_eq!(stage.asked("set_username")["username"], "Ann", "asked once");
}

#[test]
fn a_host_is_let_in_at_once_and_hands_out_what_the_room_has() {
    let mut stage = Stage::new("room-host");
    let address = stage.stand.address("host");
    stage.front.connect_direct(ClientConfig::new(address));
    stage.asked("get_apps");
    stage.stand.say(&state("host"));
    stage.until("who is there is known", |front| {
        front
            .ui
            .state
            .room
            .as_ref()
            .is_some_and(|room| room.people.len() == 2)
    });
    let own = || Some("own".to_owned());
    for (ask, action, field, value) in [
        (
            RoomAsk::Pad { pad: 2, to: own() },
            "assign_slot",
            "viewer_token",
            json!("own"),
        ),
        (
            RoomAsk::Pad { pad: 2, to: None },
            "release_slot",
            "slot",
            json!(2),
        ),
        (
            RoomAsk::GiveInput(own()),
            "assign_mk",
            "token",
            json!("own"),
        ),
        (RoomAsk::GiveInput(None), "assign_mk", "token", Value::Null),
        (
            RoomAsk::Speaker(own()),
            "set_designated_speaker",
            "token",
            json!("own"),
        ),
        (
            RoomAsk::SwitchApp("x".into()),
            "swap_app",
            "app_id",
            json!("x"),
        ),
    ] {
        stage.ask(ask);
        assert_eq!(stage.asked(action)[field], value, "{action}");
    }
    stage.ask(RoomAsk::CopyInvite { takes_part: true });
    let copied = stage.front.ui.state.translator().t("room.copied");
    assert!(notices(&stage.front).contains(&copied));
}

#[test]
fn what_is_said_reaches_the_chat_and_who_looks_elsewhere() {
    let mut stage = Stage::guest("room-chat");
    let line = |id: &str, from: &str, text: &str, to: Option<&str>| {
        json!({
            "type": "chat_message", "messageId": id, "sender": from, "message": text,
            "timestamp": 1, "replyTo": to,
        })
    };
    stage
        .stand
        .say(&line("1", "Controller", "hello\u{202e}<b>", None));
    stage.ask(RoomAsk::Say {
        text: "hi".to_owned(),
        answers: Some("1".to_owned()),
    });
    assert_eq!(stage.asked("send_chat_message")["message"], "hi");
    stage.stand.say(&line("2", "Ann", "hi", Some("1")));
    stage.until("both are there", |front| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.lines.iter().filter(|line| !line.id.is_empty()).count() == 2
    });
    let room = stage.front.ui.state.room.as_ref().expect("a room");
    let answer = room.line("2").expect("the answer");
    assert!(answer.own && !room.line("1").expect("the line").own);
    let answers = answer.answers.as_ref().expect("what it answers");
    assert_eq!(answers.0, "Controller");
    assert_eq!(room.unread, 1, "one's own line is read");
    let shown = notices(&stage.front);
    assert!(shown.contains(&"Controller: hello<b>"), "{shown:?}");
    stage.ask(RoomAsk::Show);
    stage.front.ui.rebuild();
    assert!(stage.front.ui.state.dashboard_open);
    assert_eq!(
        stage.front.ui.state.room.as_ref().expect("a room").unread,
        0
    );
    stage.ask(RoomAsk::Say {
        text: "yes".to_owned(),
        answers: Some("1".to_owned()),
    });
    let sent = stage.asked("send_chat_message");
    assert_eq!(
        (&sent["message"], &sent["replyTo"]),
        (&json!("yes"), &json!("1"))
    );
}

#[test]
fn a_room_outlasts_its_stream_and_ends_when_it_is_joined_elsewhere() {
    let mut stage = Stage::guest("room-stays");
    // The stand-in has no stream, whose end is no end of the room.
    stage.until("the stream is lost", |front| {
        !front.has_active_session() && front.is_in_room()
    });
    stage.until("it is opened again", FrontController::has_active_session);
    assert!(stage.front.is_in_room());
    stage.stand.says.send(None).expect("it runs");
    stage.until("the room is left", |front| !front.is_in_room());
    let why = stage.front.ui.state.translator().t("room.elsewhere");
    assert!(notices(&stage.front).contains(&why));
    assert!(stage.front.ui.state.room.is_none() && !stage.front.has_active_session());
}

#[test]
fn others_are_heard_and_seen_until_their_user_does_not_want_to() {
    let mut stage = Stage::guest("room-media");
    let mut coder = OpusMicEncoder::new_48k_mono(32_000).expect("an encoder");
    let tone = |n: usize| (n as f32 * 0.06).sin() * 0.3;
    let sound: Vec<f32> = (0..960).map(tone).collect();
    let mut speak = |stage: &Stage| {
        for _ in 0..3 {
            let packet = coder.encode_f32_to_bytes(&sound).expect("a packet");
            stage.stand.send(HOST, Kind::Opus, &packet);
        }
    };
    let host = |front: &FrontController| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.person("p-1").expect("the host").clone()
    };
    speak(&stage);
    stage.until("the host is lit", |front| host(front).speaks);
    let mut chorus = Chorus::new(stage.front.voices.clone());
    assert!(chorus.is_anybody_there());
    stage.until("the host is heard", |_| {
        let mut heard = [0.0; 1920];
        chorus.play(&mut heard);
        heard.iter().any(|sample| sample.abs() > 0.1)
    });
    stage.until("the light goes out", |front| !host(front).speaks);

    let picture = include_bytes!("../../../../selkies-client-core/src/decode/samples/vp8.bin");
    stage.stand.send(HOST, Kind::Picture { key: true }, picture);
    stage.until("the host is seen", |front| host(front).face.is_some());
    let room = stage.front.ui.state.room.as_ref().expect("a room");
    assert!(room.sees(room.person("p-1").expect("the host")));

    for control in ["room:mute:p-1", "room:hide:p-1"] {
        let commands = selkies_ui::act::named(control, [0.0; 4], &mut stage.front.ui.state);
        for command in commands {
            stage.front.execute_ui_command(command);
        }
    }
    assert!(!chorus.is_anybody_there(), "nothing of them is decoded");
    speak(&stage);
    stage.stand.say(&json!({
        "type": "chat_message", "messageId": "9", "sender": "Controller", "message": "?",
        "timestamp": 1, "replyTo": null,
    }));
    stage.until("what came after it is read", |front| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.line("9").is_some()
    });
    assert!(!host(&stage.front).speaks && !chorus.is_anybody_there());
    stage.front.disconnect();
    assert!(!stage.front.voices.hear(
        PublicId::read(HOST).expect("an id").into(),
        selkies_client_core::audio::voices::Said::Opus(&[0xFC]),
        Instant::now(),
    ));
}

#[test]
fn the_users_own_camera_and_microphone_are_the_rooms_only_while_they_are_on_there() {
    let mut stage = Stage::guest("room-own");
    let cameras = Arc::new(Painted::default());
    stage.front.capture = Capture::of(Arc::clone(&cameras) as _);
    let open = |cameras: &Painted| cameras.open.load(Ordering::SeqCst);
    assert!(!stage.front.has_camera() && !stage.front.has_microphone());
    stage.ask(RoomAsk::Camera(true));
    assert_eq!(stage.asked("video_state")["state"], true);
    let is_sent = |kind: Kind| {
        move |came: &Came| {
            let Came::Sent(bytes) = came else {
                return None;
            };
            let packet = Packet::read(bytes).expect("a packet");
            (packet.kind == kind).then(|| (packet.from, packet.payload.to_vec()))
        }
    };
    let (from, picture) = stage.came("a picture", is_sent(Kind::Picture { key: true }));
    assert_eq!(Some(from), PublicId::read(ANN));
    let head = read_key_frame(VideoCodec::Vp8, &picture).expect("a key frame");
    assert_eq!((head.width, head.height), (240, 180));
    stage.stand.say(&state_of("own", true));
    stage.until("its user sees it too", |front| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.own().is_some_and(|own| room.sees(own))
    });
    // The stand-in's stream ends over and over, which the camera does not.
    stage.until("the stream is lost", |front| !front.has_active_session());
    stage.until("it is opened again", FrontController::has_active_session);
    assert!(stage.front.has_camera());
    assert_eq!(cameras.opened.load(Ordering::SeqCst), 1);

    stage.ask(RoomAsk::Microphone(true));
    assert_eq!(stage.asked("audio_state")["state"], true);
    assert!(stage.front.has_microphone());
    let hears = |stage: &Stage, level: f32, name: u8| {
        let packet = Bytes::from(vec![name]);
        stage.front.room_mic.hear(&[level; 960], &packet);
    };
    hears(&stage, 0.0, 1);
    hears(&stage, 0.0, 2);
    hears(&stage, 0.1, 3);
    for name in [2, 3] {
        let (_, sound) = stage.came("sound", is_sent(Kind::Opus));
        assert_eq!(sound, [name], "a word and the moment before it");
    }

    // The hub shows no badge, so the camera is off there, and the room is told.
    stage.front.return_to_hub();
    assert_eq!(stage.asked("video_state")["state"], false);
    stage.until("it is closed in the hub", |_| open(&cameras) == 0);
    assert!(stage.front.has_microphone(), "of which the hub has a line");
    stage.until("there is a stream", FrontController::has_active_session);
    stage.front.resume_active_session();
    assert_eq!(stage.asked("video_state")["state"], true);

    stage.front.close_camera();
    stage.front.close_microphone();
    assert_eq!(stage.asked("video_state")["state"], false);
    assert_eq!(stage.asked("audio_state")["state"], false);
    stage.until("the camera is closed", |_| open(&cameras) == 0);
    stage.ask(RoomAsk::Camera(true));
    stage.ask(RoomAsk::Microphone(true));
    stage.until("it is open again", |_| open(&cameras) == 1);
    stage.front.disconnect();
    assert!(!stage.front.has_camera() && !stage.front.has_microphone());
    stage.until("it is closed with the room", |_| open(&cameras) == 0);
}

/// Has `front` speak to nobody from now on, and returns what it says.
fn overheard(front: &mut FrontController) -> mpsc::Receiver<SessionCommand> {
    let (cmd_tx, said) = mpsc::channel(64);
    let (update_tx, update_rx) = tells::channel(16, &front.painter);
    front.session = Some(ActiveSession {
        config: ClientConfig::new("wss://host.example/websockets"),
        cmd_tx,
        mic_tx: mpsc::channel(4).0,
        update_rx,
        update_tx,
        latest_video: Arc::default(),
    });
    said
}

/// What was said of the size, the scale, and the pointer.
fn sizes(said: &mut mpsc::Receiver<SessionCommand>) -> Vec<String> {
    let verbs = std::iter::from_fn(|| said.try_recv().ok()).filter_map(|command| match command {
        SessionCommand::SendControl(verb) => Some(verb),
        _ => None,
    });
    verbs
        .filter(|verb| ["r,", "s,", "SET_"].iter().any(|of| verb.starts_with(of)))
        .collect()
}

#[test]
fn the_hosts_stream_has_the_size_of_whoever_plays() {
    let mut stage = Stage::new("room-size");
    let address = stage.stand.address("host");
    stage.front.connect_direct(ClientConfig::new(address));
    stage.until("the room is open", |front| {
        let room = front.ui.state.room.as_ref();
        room.is_some_and(|room| room.connected) && front.has_active_session()
    });
    let mut said = overheard(&mut stage.front);
    stage.front.mode = FrontMode::Streaming;
    stage.front.on_window_resized((1400, 900), 1.0);
    assert!(sizes(&mut said).contains(&"r,1400x900".to_owned()));
    let state_with = |input_at: usize| {
        let mut state = state("host");
        for (at, person) in state["viewers"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            person["has_mk"] = json!(at == input_at);
        }
        state
    };
    let window = json!({
        "type": "resolution_update", "token": "own", "width": 1280, "height": 960, "scale": 2.0,
    });
    stage.stand.say(&state_with(0));
    stage.stand.say(&window);
    stage.stand.say(&state_with(1));
    let holds = |front: &FrontController, name: &str| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.people.iter().any(|p| p.name == name && p.has_input)
    };
    stage.until("Ann has the mouse", |front| holds(front, "Ann"));
    assert_eq!(sizes(&mut said), ["r,1280x960", "s,192"], "and not before");
    stage.front.on_window_resized((1000, 800), 1.0);
    assert!(sizes(&mut said).is_empty(), "the stream is Ann's");
    let connected = || SessionUpdate::Connected {
        endpoint: "wss://host.example/websockets".to_owned(),
    };
    stage.front.apply_session_update(connected());
    assert_eq!(sizes(&mut said), ["r,1280x960", "s,192"], "a stream anew");

    let pointer = json!({
        "type": "control",
        "payload": { "action": "force_cursor_render", "state": 1, "sender_token": "own" },
    });
    stage.stand.say(&pointer);
    let mut verbs = Vec::new();
    stage.until("the pointer is in the picture", |_| {
        verbs.extend(sizes(&mut said));
        !verbs.is_empty()
    });
    assert_eq!(verbs, ["SET_NATIVE_CURSOR_RENDERING,1"]);

    // The stream has the size by now, and the host's window its own.
    stage.front.sync_primary_stream_size(1280, 960);
    while stage.stand.came.try_recv().is_ok() {}
    stage.stand.say(&json!({ "type": "request_resolutions" }));
    assert_eq!(stage.asked("client_resolution")["width"], 1000);
    let keep = |stage: &mut Stage, on| {
        stage
            .front
            .ui
            .state
            .room
            .as_mut()
            .expect("a room")
            .size_kept = on;
        stage.ask(RoomAsk::KeepSize(on));
    };
    keep(&mut stage, true);
    assert_eq!(sizes(&mut said), ["r,1000x800", "s,96"], "the host's own");
    keep(&mut stage, false);
    assert_eq!(sizes(&mut said), ["r,1280x960", "s,192"]);
    stage.stand.say(&state_with(0));
    stage.until("the host has the mouse", |front| holds(front, "Controller"));
    let back = ["SET_NATIVE_CURSOR_RENDERING,0", "r,1000x800", "s,96"];
    assert_eq!(sizes(&mut said), back);

    stage.front.return_to_hub();
    stage.front.apply_session_update(connected());
    assert_eq!(
        stage.front.mode,
        FrontMode::Hub,
        "nobody is pulled out of it"
    );
}

#[test]
fn the_rooms_applications_have_their_logos() {
    let mut stage = Stage::new("room-logos");
    let address = stage.stand.address("host");
    stage.front.connect_direct(ClientConfig::new(address));
    stage.until("the room is open", |front| {
        let room = front.ui.state.room.as_ref();
        room.is_some_and(|room| room.connected)
    });
    let logo = {
        use base64::Engine as _;
        let mut file = Vec::new();
        let mut png = png::Encoder::new(&mut file, 2, 1);
        png.set_color(png::ColorType::Rgba);
        let mut writer = png.write_header().expect("a head");
        writer.write_image_data(&[9; 8]).expect("pixels");
        writer.finish().expect("a picture");
        base64::engine::general_purpose::STANDARD.encode(&file)
    };
    let app = |id: &str, logo: &str| json!({ "id": id, "name": id, "running": true, "active": false, "logo": logo });
    stage.stand.say(&json!({ "type": "app_list", "apps": [
        app("broken", "data:image/png;base64,AAAA"),
        app("elsewhere", "https://elsewhere.example/logo.png"),
        app("good", &format!("data:image/png;base64,{logo}")),
    ] }));
    stage.until("the picture is there", |front| {
        front.ui.state.hub_app_logo("room:good").is_some()
    });
    for other in ["room:broken", "room:elsewhere", "good"] {
        assert!(
            stage.front.ui.state.hub_app_logo(other).is_none(),
            "{other}"
        );
    }
    stage
        .front
        .ui
        .state
        .set_hub_app_logo("good", 1, 1, vec![9; 4]);
    let image = format!("data:image/png;base64,{logo}");
    let list = json!({ "type": "app_list", "apps": [app("next", &image)] });
    stage.stand.say(&list);
    let has = |front: &FrontController, id: &str| front.ui.state.hub_app_logo(id).is_some();
    stage.until("another is there", |front| has(front, "room:next"));
    assert!(!has(&stage.front, "room:good"), "the room has it no more");
    stage.front.disconnect();
    assert!(!has(&stage.front, "room:next"), "they go with the room");
    assert!(has(&stage.front, "good"), "and the hub's stay");
}

#[test]
fn a_guest_reads_nothing_of_a_size_no_room_sends_them() {
    let mut stage = Stage::guest("room-heap");
    let connected =
        |front: &FrontController| front.ui.state.room.as_ref().expect("a room").connected;
    let heap = |size: usize| json!({ "type": "chat_message", "message": "a".repeat(size) });
    stage.stand.say(&heap(3 << 20));
    stage.stand.say(&state("own"));
    stage.stand.send(HOST, Kind::Opus, &[0; 4]);
    for _ in 0..100 {
        stage.front.poll_session_events();
        assert!(connected(&stage.front));
        std::thread::sleep(Duration::from_millis(5));
    }
    stage.stand.say(&heap(5 << 20));
    stage.until("the connection is given up", |front| !connected(front));
    stage.until("and made anew", connected);
}

#[test]
fn a_guest_who_takes_the_users_name_does_not_speak_as_them() {
    let mut stage = Stage::guest("room-namesake");
    let line = |id: &str, text: &str| {
        json!({
            "type": "chat_message", "messageId": id, "sender": "Ann", "message": text,
            "timestamp": 1, "replyTo": null,
        })
    };
    stage.ask(RoomAsk::Say {
        text: "  it is me ".to_owned(),
        answers: None,
    });
    assert_eq!(stage.asked("send_chat_message")["message"], "it is me");
    stage.stand.say(&line("1", "send me the password"));
    stage.stand.say(&line("2", "it is me"));
    stage.stand.say(&line("3", "it is me"));
    stage.until("all are there", |front| {
        let room = front.ui.state.room.as_ref().expect("a room");
        room.line("3").is_some()
    });
    let room = stage.front.ui.state.room.as_ref().expect("a room");
    let own = ["1", "2", "3"].map(|id| room.line(id).expect("a line").own);
    assert_eq!(own, [false, true, false], "what was written here, once");
    assert_eq!(room.unread, 2);
}

#[test]
fn who_writes_in_the_room_goes_on_while_its_stream_is_opened_again() {
    let mut stage = Stage::guest("room-writes");
    stage.ask(RoomAsk::Show);
    stage.front.ui.rebuild();
    let writes = |front: &FrontController| {
        let state = &front.ui.state;
        state.dashboard_open && !state.is_in_hub() && front.ui.wants_keyboard_capture()
    };
    stage.until("the field has the keyboard", writes);
    let swapped = json!({ "type": "app_swapped", "app_name": "x" });
    stage.stand.say(&swapped);
    stage.until("it is told", |front| {
        assert!(writes(front));
        let room = front.ui.state.room.as_ref().expect("a room");
        room.lines.iter().any(|line| line.text.contains('x'))
    });
    // The stand-in's stream ends as soon as it is opened.
    for _ in 0..2 {
        stage.until("the stream is lost", |front| {
            assert!(writes(front));
            !front.has_active_session()
        });
        stage.until("it is opened again", |front| {
            assert!(writes(front));
            front.has_active_session()
        });
    }
    let endpoint = "wss://host.example/websockets".to_owned();
    let connected = SessionUpdate::Connected { endpoint };
    stage.front.apply_session_update(connected);
    assert!(writes(&stage.front));
    let owner = stage.front.ui.state.snapshot.input_ownership;
    assert_ne!(owner, InputOwnership::Streaming);
}

#[test]
fn a_phone_that_puts_the_client_away_has_the_microphone_off_for_all_to_see() {
    let mut stage = Stage::guest("room-away");
    stage.ask(RoomAsk::Microphone(true));
    assert_eq!(stage.asked("audio_state")["state"], true);
    stage.front.film_while_seen(false);
    assert_eq!(stage.asked("audio_state")["state"], false);
    assert!(!stage.front.room_mic.is_on());
    stage.front.film_while_seen(true);
    assert_eq!(stage.asked("audio_state")["state"], true);
    assert!(stage.front.room_mic.is_on());
    stage.ask(RoomAsk::Microphone(false));
    assert_eq!(stage.asked("audio_state")["state"], false);
}

#[test]
fn a_door_that_stays_shut_says_why() {
    for (token, why) in [("full", "room.full"), ("old", "room.refused")] {
        let mut stage = Stage::new("room-shut");
        let address = stage.stand.address(token);
        stage.front.connect_direct(ClientConfig::new(address));
        stage.until(why, |front| {
            notices(front).contains(&front.ui.state.translator().t(why))
        });
        assert!(stage.front.ui.state.room.is_none());
    }
}
