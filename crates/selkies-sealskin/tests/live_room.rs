/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A room of a real SealSkin server, which needs no container for it.
//!
//! The server is started on a state directory of its own with the record of a session that is a room,
//! as it finds one after a restart, and without Docker, so that it cannot look whether the session's
//! container still runs. `SEALSKIN_TEST_SERVER` names its executable (`cargo build -p sealskin` in its
//! own repository):
//!
//! ```text
//! SEALSKIN_TEST_SERVER=.../sealskin cargo test -p selkies-sealskin --test live_room -- --ignored
//! ```
//!
//! With `SEALSKIN_RECORD` set to a path, what the server said is written there, which is how
//! `src/room/recorded.jsonl` came to be.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::encoding::AsDer as _;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use selkies_client_core::reach::Reach;
use selkies_client_core::ws::open_beside;
use selkies_client_core::{AuthConfig, ClientConfig, TlsPolicy};
use selkies_sealskin::room::{
    Ask, DoorError, Heard, Kind, Permission, RoomHandle, RoomLink, RoomSays, RoomState, Ticket,
    enter, open,
};
use tokio::sync::mpsc;
use tokio_websockets::Message;

const ROOM: &str = "0c000000-0000-4000-8000-000000000001";
const SMALL: &str = "0c000000-0000-4000-8000-000000000002";

/// The record of a session that is a room, with `more` lines.
fn record(session: &str, more: &str) -> String {
    format!(
        "{session}:
  instance_id: none
  ip: 127.0.0.1
  port: 1
  created_at: 1700000001.0
  access_token: access
  provider_app_id: firefox
  username: admin
  app_name: Firefox
  app_logo: ''
  custom_user: user
  password: pass
  host_mount_path: null
  native: false
  is_collaboration: true
  master_token: master
  controller_token: host-token
  participant_invite_token: take-part
  readonly_invite_token: watch
  viewers: []
{more}"
    )
}

struct Server {
    child: Child,
    state: PathBuf,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.state);
    }
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    probe.local_addr().expect("its address").port()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("a folder")).expect("its folder");
    fs::write(path, text).expect("a file");
}

impl Server {
    fn start() -> Self {
        let program = std::env::var("SEALSKIN_TEST_SERVER").expect("SEALSKIN_TEST_SERVER");
        let port = free_port();
        let name = format!("selkies-live-room-{}-{port}", std::process::id());
        let state = std::env::temp_dir().join(name);
        let key = KeyPair::generate(KeySize::Rsa2048).expect("a key");
        let key = STANDARD.encode(key.as_der().expect("its bytes").as_ref());
        let lines: Vec<&str> = key
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).expect("base64"))
            .collect();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        );
        write(&state.join("config/ssl/key.pem"), &pem);
        let small = "  collaboration_rules:\n    chat: false\n    max_viewers: 1\n";
        let sessions = record(ROOM, "") + &record(SMALL, small);
        write(&state.join("config/sessions.yml"), &sessions);
        // The part of the room's page that the server fills in.
        let page = "<iframe data-src=\"{{IFRAME_SRC}}\"></iframe><!-- CLIENT_DATA -->";
        write(&state.join("ui/room/room.html"), page);
        let caddy = state.join("bin/caddy");
        write(
            &caddy,
            "#!/bin/sh\n[ \"$1\" = run ] && while kill -0 $PPID 2>/dev/null; do sleep 1; done\nexit 0\n",
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&caddy, fs::Permissions::from_mode(0o755)).expect("its mode");
        }
        let at = |path: &str| state.join(path).to_string_lossy().into_owned();
        let mut command = Command::new(program);
        command.current_dir(&state).env_clear();
        command.env("PATH", format!("{}:/usr/bin:/bin", at("bin")));
        command.env("HOME", &state).env("HOST_URL", "localhost");
        command.env("DOCKER_HOST", format!("unix://{}", at("no-docker.sock")));
        for (name, value) in [
            ("API_PORT", port.to_string()),
            ("SESSION_PORT", free_port().to_string()),
            ("PEER_PORT", free_port().to_string()),
            ("DEFAULT_PROVIDER", "docker".to_owned()),
            ("NODE_GPUS", "/dev/dri/none".to_owned()),
            ("UI_PATH", at("ui")),
            ("APP_RESOURCE_PATH", at("none.yml")),
            ("WATCH_CONFIG_FILES", "false".to_owned()),
            ("AUTO_UPDATE_APPS", "false".to_owned()),
            ("SERVER_PRIVATE_KEY_PATH", at("config/ssl/key.pem")),
            ("SESSIONS_DB_PATH", at("config/sessions.yml")),
        ] {
            command.env(format!("SEALSKIN_{name}"), value);
        }
        for (name, path) in [
            ("PROXY_KEY_PATH", "config/ssl/proxy_key.pem"),
            ("PROXY_CERT_PATH", "config/ssl/proxy_cert.pem"),
            ("CADDYFILE_PATH", "config/Caddyfile"),
            ("INSTALLED_APPS_PATH", "config/installed_apps.yml"),
            ("APP_STORES_PATH", "config/app_stores.yml"),
            ("APP_TEMPLATES_PATH", "config/app_templates"),
            ("AUTOSTART_CACHE_PATH", "config/autostart_cache"),
            ("APP_STORE_CACHE_PATH", "config/app_stores_cache"),
            ("BROWSER_POLICIES_PATH", "config/browser_policies.yml"),
            ("COLLABORATION_PROFILES_PATH", "config/profiles.yml"),
            ("PROOT_CATALOGS_PATH", "config/proot_catalogs.yml"),
            ("BAKERY_PATH", "config/bakery"),
            ("VPN_PROFILES_PATH", "config/vpn_profiles.yml"),
            ("KEYS_BASE_PATH", "config/keys"),
            ("GROUPS_BASE_PATH", "config/groups"),
            ("BRANDING_PATH", "config/branding"),
            ("DASHBOARDS_PATH", "config/dashboards"),
            ("WIDGET_SECRETS_PATH", "config/widget_secrets"),
            ("PUBLIC_SHARES_METADATA_PATH", "config/shares.yml"),
            ("SSO_KEYS_PATH", "config/sso_keys.yml"),
            ("CLUSTER_PATH", "config/cluster"),
            ("NODE_STATE_PATH", "config/node"),
            ("REGISTRY_AUTH_PATH", "config/docker.json"),
            ("NETRC_PATH", "config/.netrc"),
            ("CONTAINER_CONFIG_PATH", "config"),
            ("ROOT_KEY_PATH", "config/root_key"),
            ("STORAGE_PATH", "storage"),
            ("UPLOAD_DIR", "storage/uploads"),
            ("PROOT_APPS_PATH", "storage/proot_apps"),
            ("BROWSER_POLICY_FILES_PATH", "storage/policies"),
            ("APP_ICONS_PATH", "storage/icons"),
            ("HOME_TEMPLATES_PATH", "storage/home_templates"),
            ("PUBLIC_STORAGE_PATH", "storage/public"),
            ("SHARED_FILES_PATH", "storage/shared"),
            ("WEB_CLIENT_PATH", "web"),
        ] {
            command.env(format!("SEALSKIN_{name}"), at(path));
        }
        fs::create_dir_all(state.join("storage")).expect("its storage");
        let log = fs::File::create(state.join("log")).expect("a log");
        command.stdin(Stdio::null());
        command.stdout(log.try_clone().expect("the log"));
        command.stderr(log);
        let child = command.spawn().expect("the server");
        let mut server = Self { child, state, port };
        let until = Instant::now() + Duration::from_secs(60);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            let ended = server.child.try_wait().expect("its state");
            assert!(
                ended.is_none() && Instant::now() < until,
                "{}",
                server.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn log(&self) -> String {
        fs::read_to_string(self.state.join("log")).unwrap_or_default()
    }

    fn link(&self, session: &str, token: &str) -> RoomLink {
        let url = format!(
            "http://127.0.0.1:{}/room/{session}?token={token}",
            self.port
        );
        RoomLink::parse(&url).expect("a room")
    }

    async fn enter(&self, session: &str, token: &str) -> Result<Ticket, DoorError> {
        let link = self.link(session, token);
        enter(&link, &TlsPolicy::SystemRoots, Reach::Anywhere).await
    }
}

type Packets = Arc<Mutex<Vec<(Kind, Vec<u8>)>>>;

/// Somebody in the room.
struct Guest {
    room: RoomHandle,
    says: mpsc::Receiver<RoomSays>,
    packets: Packets,
    state: RoomState,
}

impl Guest {
    fn new(ticket: Ticket) -> Self {
        let (tx, says) = mpsc::channel(256);
        let packets = Packets::default();
        let kept = Arc::clone(&packets);
        let takes = Arc::new(move |packet: selkies_sealskin::room::Packet<'_>| {
            kept.lock().push((packet.kind, packet.payload.to_vec()));
        });
        let runtime = tokio::runtime::Handle::current();
        let room = open(&runtime, ticket, Some("Asia/Seoul".to_owned()), tx, takes);
        Self {
            room,
            says,
            packets,
            state: RoomState::default(),
        }
    }

    /// What is said until `found` finds what it looks for.
    async fn until<T>(&mut self, mut found: impl FnMut(&RoomSays) -> Option<T>) -> T {
        let looks = async {
            loop {
                let said = self.says.recv().await.expect("the room goes on");
                if let RoomSays::Heard(Heard::State(state)) = &said {
                    self.state = state.clone();
                }
                if let Some(found) = found(&said) {
                    return found;
                }
            }
        };
        let found = tokio::time::timeout(Duration::from_secs(20), looks).await;
        found.expect("it is said in time")
    }

    async fn state(&mut self, is: impl Fn(&RoomState) -> bool) -> RoomState {
        if is(&self.state) {
            return self.state.clone();
        }
        self.until(|said| match said {
            RoomSays::Heard(Heard::State(state)) if is(state) => Some(state.clone()),
            _ => None,
        })
        .await
    }

    async fn packet(&self, is: impl Fn(Kind) -> bool) -> Vec<u8> {
        for _ in 0..400 {
            let found = {
                let packets = self.packets.lock();
                let found = packets.iter().find(|(kind, _)| is(*kind));
                found.map(|(_, payload)| payload.clone())
            };
            if let Some(payload) = found {
                return payload;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no packet came");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SealSkin's server (SEALSKIN_TEST_SERVER)"]
async fn who_comes_in_by_a_link_is_what_the_link_makes_of_them() {
    let server = Server::start();
    let host = server.enter(ROOM, "host-token").await.expect("the host");
    assert_eq!(host.permission, Permission::Controller);
    let invites = host.invites.clone();
    let take_part = invites.participant.expect("an invite");
    assert_eq!(take_part, server.link(ROOM, "take-part"));
    assert_eq!(invites.viewer, Some(server.link(ROOM, "watch")));

    let guest = enter(&take_part, &TlsPolicy::SystemRoots, Reach::Anywhere)
        .await
        .expect("a guest");
    assert_eq!(guest.permission, Permission::Participant);
    assert_ne!(guest.token(), "take-part", "a token of their own");
    assert_eq!(guest.invites.participant, None);
    let again = server.enter(ROOM, guest.token()).await.expect("them again");
    assert_eq!(again.token(), guest.token());
    let viewer = server.enter(ROOM, "watch").await.expect("a viewer");
    assert_eq!(viewer.permission, Permission::ReadOnly);

    let stream = guest.stream();
    assert_eq!(
        stream.endpoint,
        format!("http://127.0.0.1:{}/{ROOM}/", server.port)
    );
    let token = guest.token().to_owned();
    assert_eq!(stream.cookies(), format!("collab_token_{ROOM}={token}"));
    assert_eq!(stream.auth, AuthConfig::Token { token });

    let refused = server.enter(ROOM, "nothing").await;
    assert!(matches!(refused, Err(DoorError::Refused)), "{refused:?}");
    let gone = server.enter(&ROOM.replace("01", "ff"), "host-token").await;
    assert!(matches!(gone, Err(DoorError::Gone)), "{gone:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SealSkin's server (SEALSKIN_TEST_SERVER)"]
async fn a_host_and_a_guest_talk_and_hand_over_the_input() {
    let server = Server::start();
    let ticket = server.enter(ROOM, "host-token").await.expect("the host");
    let mut host = Guest::new(ticket);
    host.state(|state| state.people.len() == 1).await;
    let ticket = server.enter(ROOM, "take-part").await.expect("a guest");
    let own = ticket.token().to_owned();
    let mut guest = Guest::new(ticket);

    assert!(guest.room.ask(Ask::Name("Ann \u{c560}".to_owned())));
    let named = |state: &RoomState| state.people.iter().any(|p| p.name == "Ann \u{c560}");
    let seen = host.state(named).await;
    let ann = seen.people.iter().find(|p| p.token == own);
    let ann = ann.expect("the host knows the guest's token").clone();
    assert!(ann.online && ann.id.is_some());

    // A line, and an answer to it.
    let say = |text: &str, answers| Ask::Say {
        text: text.to_owned(),
        answers,
    };
    assert!(host.room.ask(say("Hello <b>there</b>", None)));
    let line = |said: &RoomSays| match said {
        RoomSays::Heard(Heard::Chat(line)) => Some(line.clone()),
        _ => None,
    };
    let first = guest.until(line).await;
    assert_eq!(first.text, "Hello <b>there</b>");
    assert!(guest.room.ask(say("Hi", Some(first.id.clone()))));
    host.until(line).await;
    let answer = host.until(line).await;
    assert_eq!(
        (&*answer.from, answer.answers),
        ("Ann \u{c560}", Some(first.id))
    );

    // Input goes to the guest and comes back.
    for pad in [3, 1] {
        let to = own.clone();
        assert!(host.room.ask(Ask::GivePad { to, pad }));
    }
    assert!(host.room.ask(Ask::GiveInput(Some(own.clone()))));
    let of = |state: &RoomState| state.person(&own).cloned().unwrap_or_default();
    guest
        .state(|state| of(state).pads == [1, 3] && of(state).has_input)
        .await;
    assert!(host.room.ask(Ask::TakePad(3)));
    assert!(host.room.ask(Ask::GiveInput(None)));
    guest
        .state(|state| of(state).pads == [1] && !of(state).has_input)
        .await;

    // The guest's camera and microphone.
    assert!(guest.room.ask(Ask::Camera(true)));
    assert!(guest.room.ask(Ask::Microphone(true)));
    host.state(|state| of(state).camera && of(state).mic).await;
    for _ in 0..3 {
        guest.room.outbox.picture(vec![1, 2, 3]);
        guest.room.outbox.sound(bytes::Bytes::from_static(b"opus"));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let picture = host
        .packet(|kind| kind == Kind::Picture { key: true })
        .await;
    assert_eq!(picture, [1, 2, 3]);
    assert_eq!(host.packet(|kind| kind == Kind::Opus).await, b"opus");
    assert!(guest.packets.lock().is_empty(), "nobody hears themselves");

    let size = Ask::Size {
        width: 1920,
        height: 1080,
        scale: 1.5,
    };
    assert!(guest.room.ask(size));
    let size = host
        .until(|said| match said {
            RoomSays::Heard(Heard::Size(size)) => Some(size.clone()),
            _ => None,
        })
        .await;
    assert_eq!(
        (size.token, size.width, size.scale),
        (own.clone(), 1920, 1.5)
    );

    // Who leaves gives back what they held.
    drop(guest);
    let left = host.state(|state| !of(state).online).await;
    assert!(left.person(&own).is_some_and(|ann| ann.pads.is_empty()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SealSkin's server (SEALSKIN_TEST_SERVER)"]
async fn a_room_that_is_full_and_one_that_was_joined_elsewhere_say_so() {
    let server = Server::start();
    let first = server.enter(SMALL, "take-part").await.expect("a guest");
    assert!(!first.rules.chat && first.rules.webcams);
    let again = first.clone();
    let second = server.enter(SMALL, "take-part").await.expect("another");
    let mut first = Guest::new(first);
    first.state(|state| state.people.len() > 1).await;
    let full = server.enter(SMALL, "take-part").await;
    assert!(matches!(full, Err(DoorError::Full)), "{full:?}");
    let mut second = Guest::new(second);
    second
        .until(|said| (*said == RoomSays::Heard(Heard::Full)).then_some(()))
        .await;
    second
        .until(|said| (*said == RoomSays::Over).then_some(()))
        .await;
    let _again = Guest::new(again);
    first
        .until(|said| (*said == RoomSays::Elsewhere).then_some(()))
        .await;
}

/// Writes down what the server says to a host and a guest (`SEALSKIN_RECORD`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SealSkin's server (SEALSKIN_TEST_SERVER)"]
async fn what_the_server_says_is_written_down() {
    let Ok(path) = std::env::var("SEALSKIN_RECORD") else {
        return;
    };
    let server = Server::start();
    let mut config = ClientConfig::new(format!("http://127.0.0.1:{}/", server.port));
    config.tls_policy = TlsPolicy::SystemRoots;
    let guest = server.enter(ROOM, "take-part").await.expect("a guest");
    let own = guest.token().to_owned();
    let socket = async |token: &str| {
        let path = format!("/ws/room/{ROOM}?token={token}");
        let socket = open_beside(&config, &path, 1 << 20).await;
        socket.expect("a socket")
    };
    let mut sockets = [
        ("host", socket("host-token").await),
        ("guest", socket(&own).await),
    ];
    let size = Ask::Size {
        width: 1920,
        height: 1080,
        scale: 1.5,
    };
    let say = |text: &str, answers| Ask::Say {
        text: text.to_owned(),
        answers,
    };
    let mut record = String::new();
    let mut first = None;
    for (by, ask) in [
        (1, Ask::Name("Ann".to_owned())),
        (0, say("Hello", None)),
        (1, say("Hi", Some(String::new()))),
        (1, Ask::Camera(true)),
        (1, Ask::Microphone(true)),
        (1, size),
        (0, Ask::Sizes),
        (0, Ask::Apps),
        (
            0,
            Ask::GivePad {
                to: own.clone(),
                pad: 3,
            },
        ),
        (
            0,
            Ask::GivePad {
                to: own.clone(),
                pad: 1,
            },
        ),
        (0, Ask::GiveInput(Some(own.clone()))),
        (0, Ask::Speaker(Some(own.clone()))),
        (0, Ask::TakePad(3)),
        (0, Ask::SwitchTo("none".to_owned())),
    ] {
        let ask = match ask {
            Ask::Say {
                text,
                answers: Some(_),
            } => say(&text, first.clone()),
            ask => ask,
        };
        let message = Message::text(ask.to_text(Some("Etc/UTC")));
        sockets[by].1.send(message).await.expect("it goes");
        for (who, socket) in &mut sockets {
            while let Ok(Some(Ok(message))) =
                tokio::time::timeout(Duration::from_millis(300), socket.next()).await
            {
                let Some(text) = message.as_text() else {
                    continue;
                };
                if let Some(Heard::Chat(line)) = Heard::read(text) {
                    first.get_or_insert(line.id);
                }
                record.push_str(&format!("{who} {text}\n"));
            }
        }
    }
    fs::write(path, record.replace(&own, "guest-token")).expect("the record");
}
