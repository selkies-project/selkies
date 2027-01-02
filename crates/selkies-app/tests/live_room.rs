/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Two people with this client in one room of a real SealSkin server, whose session is a real one.
//!
//! `SEALSKIN_LIVE_ROOM` is the link of the room's host, as the session list has it
//! (`https://host/room/<session>?token=...`), and `SEALSKIN_LIVE_DISPLAY` the X server the session
//! shows, on which the test looks where the pointer is.
//!
//! ```text
//! SEALSKIN_LIVE_ROOM=... SEALSKIN_LIVE_DISPLAY=:7 cargo test -p selkies-app --test live_room -- --ignored
//! ```
//!
//! The launch takes `SEALSKIN_LIVE_KEY_FILE` instead, the key file of a user of a server that can launch
//! applications, the first of which is started and ended.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use selkies_app::front::{FrontController, SealSkinLaunchConfig};
use selkies_app::vault::ClientVault;
use selkies_client_core::reach::Reach;
use selkies_client_core::{ClientConfig, MemoryPinStore, TlsPolicy};
use selkies_sealskin::room::{DoorError, RoomLink, enter};
use selkies_ui::contract::{ClientCapabilities, RoomAsk, UiCommand};
use selkies_ui::input::ViewportPreset;
use selkies_ui::room::{NAME, Room, RoomRole};
use selkies_ui::state::SealSkinWorkspace;
use serde_json::json;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is set"))
}

/// The client without its window, whose user is this test.
struct Client {
    front: FrontController,
    folder: PathBuf,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.front.disconnect();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

impl Client {
    fn new(name: &str) -> Self {
        let folder = format!("selkies-live-room-{}-{name}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        let front = FrontController::new(
            ClientVault::open(&folder).expect("a vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        );
        Self {
            front: front.expect("the client"),
            folder,
        }
    }

    fn is(&self, holds: impl Fn(&Room) -> bool) -> bool {
        self.front.ui.state.room.as_deref().is_some_and(holds)
    }

    /// Opens `address` as its user does, who trusts the certificate the server shows.
    fn open(&mut self, address: &str) {
        self.front.connect_direct(ClientConfig::new(address));
        let asked = |front: &FrontController| {
            front.ui.state.certificate.is_some() || front.ui.state.link.is_some()
        };
        self.until("its door answers", |client| {
            asked(&client.front) || client.front.is_in_room()
        });
        if self.front.ui.state.certificate.is_some() {
            self.front.trust_certificate();
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        all_until(&mut [self], what, |clients| done(clients[0]));
    }

    /// Whether the last picture has this size.
    fn sees(&self, size: (u32, u32)) -> bool {
        let picture = self.front.newest_picture();
        picture.is_some_and(|picture| (picture.width, picture.height) == size)
    }

    fn ask(&mut self, ask: RoomAsk) {
        self.front.execute_ui_command(UiCommand::Room(ask));
    }
}

/// Lets all of `clients` go on until `done`.
fn all_until(clients: &mut [&mut Client], what: &str, done: impl Fn(&[&mut Client]) -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done(clients) {
        for client in clients.iter_mut() {
            client.front.poll_session_events();
        }
        let notices = |client: &&mut Client| {
            let toasts = client.front.ui.state.toasts.iter();
            toasts.map(|toast| toast.message.clone()).collect()
        };
        let notices: Vec<Vec<String>> = clients.iter().map(notices).collect();
        assert!(Instant::now() < end, "never: {what} ({notices:?})");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Where the pointer of the session's desktop is.
fn pointer() -> (i16, i16) {
    let (server, screen) = x11rb::connect(Some(&env("SEALSKIN_LIVE_DISPLAY"))).expect("X");
    let root = server.setup().roots[screen].root;
    let asked = server.query_pointer(root).expect("asked").reply();
    let at = asked.expect("where it is");
    (at.root_x, at.root_y)
}

#[test]
#[ignore = "needs a room of a live SealSkin server (SEALSKIN_LIVE_ROOM, SEALSKIN_LIVE_DISPLAY)"]
fn two_clients_share_a_room() {
    let address = env("SEALSKIN_LIVE_ROOM");
    let link = RoomLink::parse(&address).expect("the link of a room");
    let mut host = Client::new("host");
    let mut guest = Client::new("guest");
    let door = async {
        let store = Arc::new(MemoryPinStore::new());
        let mut once = enter(&link, &TlsPolicy::Tofu { store }, Reach::Anywhere).await;
        if let Err(DoorError::Failed(why)) = &once
            && let Some(shown) = why.untrusted()
        {
            let pinned = TlsPolicy::PinnedSha256(shown.fingerprint.clone());
            once = enter(&link, &pinned, Reach::Anywhere).await;
        }
        once.expect("its host is let in").invites.participant
    };
    let invite = host.front.runtime().block_on(door);
    let invite = invite.expect("an invite").to_url();

    host.open(&address);
    host.until("the host sees the session", |host| {
        host.front.newest_picture().is_some()
    });
    assert!(host.is(|room| room.role == RoomRole::Host));

    guest.front.on_window_resized((1000, 704), 1.0);
    guest.open(&invite);
    guest.until("the guest is asked for a name", |guest| {
        guest.front.ui.state.link.as_ref().is_some_and(|l| l.room)
    });
    guest.front.ui.state.set_text(NAME, "Ann");
    guest.front.execute_ui_command(UiCommand::SetSetting {
        key: "link".to_owned(),
        value: json!("open"),
    });
    guest.until("the guest sees the session", |guest| {
        guest.front.newest_picture().is_some()
    });
    let both = &mut [&mut host, &mut guest];
    all_until(both, "each knows of the other", |both| {
        let named = |room: &Room| room.present().any(|person| person.name == "Ann");
        both.iter().all(|client| client.is(named))
    });

    guest.ask(RoomAsk::Say {
        text: "hello".to_owned(),
        answers: None,
    });
    let both = &mut [&mut host, &mut guest];
    all_until(both, "both read what was said", |both| {
        let said = |room: &Room| {
            let line = room.lines.iter().find(|line| line.text == "hello");
            line.is_some_and(|line| line.from == "Ann" && line.own == (room.role != RoomRole::Host))
        };
        both.iter().all(|client| client.is(said))
    });

    // Who holds the input moves the pointer, and nobody else.
    host.front.send_control("m,100,100,0,0".to_owned());
    host.until("the host moves the pointer", |_| pointer() == (100, 100));
    guest.front.send_control("m,300,200,0,0".to_owned());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(pointer(), (100, 100), "the guest was given nothing yet");
    let ann = host.front.ui.state.room.as_ref().and_then(|room| {
        // Who was called that in a run before is still of the room, and away.
        let ann = room.people.iter().find(|p| p.name == "Ann" && p.online);
        ann.map(|ann| ann.token.clone())
    });
    host.ask(RoomAsk::GiveInput(ann));
    let both = &mut [&mut host, &mut guest];
    all_until(both, "the guest holds the input", |both| {
        both[1].front.ui.state.snapshot.viewer_grants.input
    });
    guest.front.send_control("m,300,200,0,0".to_owned());
    guest.until("the guest moves the pointer", |_| pointer() == (300, 200));
    let both = &mut [&mut host, &mut guest];
    all_until(both, "the stream fits the guest's window", |both| {
        both.iter().all(|client| client.sees((1000, 704)))
    });
    host.ask(RoomAsk::GiveInput(None));
    let both = &mut [&mut host, &mut guest];
    all_until(both, "the host has it back", |both| {
        !both[1].front.ui.state.snapshot.viewer_grants.input
    });
    host.front.send_control("m,100,100,0,0".to_owned());
    host.until("the host moves it again", |_| pointer() == (100, 100));

    guest.front.disconnect();
    host.until("the guest is gone", |host| {
        host.is(|room| room.present().count() == 1)
    });
}

#[test]
#[ignore = "needs a live SealSkin server that launches applications (SEALSKIN_LIVE_KEY_FILE)"]
fn an_application_opens_in_a_room_of_ones_own() {
    let mut host = Client::new("launch");
    let key_file = PathBuf::from(env("SEALSKIN_LIVE_KEY_FILE"));
    host.front.configure_sealskin(SealSkinLaunchConfig {
        key_file: Some(key_file),
        ..SealSkinLaunchConfig::default()
    });
    fn held(client: &Client) -> Option<&SealSkinWorkspace> {
        client.front.ui.state.hub.sealskin.as_ref()
    }
    host.until("the server answers", |host| {
        host.front.ui.state.certificate.is_some() || held(host).is_some_and(|ws| ws.connected)
    });
    if host.front.ui.state.certificate.is_some() {
        host.front.trust_certificate();
    }
    host.until("its applications are there", |host| {
        held(host).is_some_and(|ws| !ws.apps.is_empty())
    });
    let app_id = held(&host).expect("one").apps[0].id.clone();
    let workspace = host.front.ui.state.hub.sealskin.as_mut();
    workspace.expect("one").in_room = true;
    host.front.execute_ui_command(UiCommand::HubLaunchApp {
        app_id: app_id.clone(),
    });
    host.until(
        "the room is open and its host sees the application",
        |host| {
            host.front.newest_picture().is_some()
                && host.is(|room| room.connected && room.role == RoomRole::Host)
        },
    );
    assert!(host.is(|room| room.invites == (true, true)));
    assert!(!held(&host).expect("one").in_room, "for one launch");
    let known = |room: &Room| room.apps.iter().filter(|app| app.active).count() == 1;
    host.until("the room's applications are known", |host| host.is(known));
    host.front.return_to_hub();
    assert!(host.front.is_in_room(), "it stands behind the hub");
    host.front.execute_ui_command(UiCommand::HubRefresh);
    let runs = |host: &Client| {
        held(host).is_some_and(|ws| ws.running.iter().any(|session| session.app_id == app_id))
    };
    host.until("the session is in the list", runs);
    let before = held(&host).expect("one").running.clone();
    for session in before.iter().filter(|session| session.app_id == app_id) {
        host.front.execute_ui_command(UiCommand::HubStopSession {
            session_id: session.session_id.clone(),
        });
    }
    host.until("it is ended", |host| !runs(host));
}
