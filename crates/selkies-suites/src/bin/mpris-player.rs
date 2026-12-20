/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A media player, for the suites: an MPRIS player on the session bus `DBUS_SESSION_BUS_ADDRESS`
//! names, with two tracks of 200 seconds. It says `ready` once it is on the bus, and then each
//! call and each property set on it, one a line. A line on its standard input, `Playing`,
//! `Paused`, or `Stopped`, changes its state as its own window would. It plays no sound: a suite
//! that wants it heard plays a stream under its name.
//!
//! Usage: mpris-player NAME IDENTITY STATE [ARTWORK]
//! (NAME follows `org.mpris.MediaPlayer2.`; ARTWORK is an address)

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::ExitCode;

use futures::StreamExt;
use zbus::object_server::SignalEmitter;
use zbus::{ObjectPath, Variant};

const PATH: &str = "/org/mpris/MediaPlayer2";
const TRACKS: [(&str, &str); 2] = [("First Song", "Band A"), ("Second Song", "Band B")];
const LENGTH_US: i64 = 200_000_000;

/// Say one thing on the standard output.
fn say(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

struct Root(String);

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    #[zbus(property)]
    fn identity(&self) -> &str {
        &self.0
    }
}

struct Player {
    state: String,
    track: usize,
    position: i64,
    shuffle: bool,
    repeat: String,
    volume: f64,
    artwork: String,
}

impl Player {
    /// Take a state, and tell the bus.
    async fn turn(&mut self, state: &str, on: &SignalEmitter<'_>) {
        self.state = state.to_string();
        let _ = self.playback_status_changed(on).await;
    }

    /// Go to the other track, and tell the bus.
    async fn skip(&mut self, on: &SignalEmitter<'_>) {
        self.track = 1 - self.track;
        self.position = 0;
        let _ = self.metadata_changed(on).await;
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    async fn play(&mut self, #[zbus(signal_emitter)] on: SignalEmitter<'_>) {
        say("Play");
        self.turn("Playing", &on).await;
    }

    async fn pause(&mut self, #[zbus(signal_emitter)] on: SignalEmitter<'_>) {
        say("Pause");
        self.turn("Paused", &on).await;
    }

    async fn stop(&mut self, #[zbus(signal_emitter)] on: SignalEmitter<'_>) {
        say("Stop");
        self.turn("Stopped", &on).await;
    }

    async fn next(&mut self, #[zbus(signal_emitter)] on: SignalEmitter<'_>) {
        say("Next");
        self.skip(&on).await;
    }

    async fn previous(&mut self, #[zbus(signal_emitter)] on: SignalEmitter<'_>) {
        say("Previous");
        self.skip(&on).await;
    }

    async fn set_position(
        &mut self,
        _track: ObjectPath<'_>,
        position: i64,
        #[zbus(signal_emitter)] on: SignalEmitter<'_>,
    ) {
        say(&format!("SetPosition {}", position / 1_000_000));
        self.position = position;
        let _ = Self::seeked(&on, position).await;
    }

    #[zbus(signal)]
    async fn seeked(on: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        &self.state
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, Variant<'static>> {
        let (title, artist) = TRACKS[self.track];
        let track = ObjectPath::try_from(format!("/track/{}", self.track)).expect("a path");
        HashMap::from([
            ("xesam:title".to_string(), Variant::from(title)),
            ("xesam:artist".to_string(), Variant::from(vec![artist])),
            ("mpris:trackid".to_string(), Variant::from(track)),
            ("mpris:length".to_string(), Variant::from(LENGTH_US)),
            (
                "mpris:artUrl".to_string(),
                Variant::from(self.artwork.clone()),
            ),
        ])
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.position
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.shuffle
    }

    #[zbus(property)]
    fn set_shuffle(&mut self, on: bool) {
        say(&format!("Shuffle {on}"));
        self.shuffle = on;
    }

    #[zbus(property)]
    fn loop_status(&self) -> &str {
        &self.repeat
    }

    #[zbus(property)]
    fn set_loop_status(&mut self, status: String) {
        say(&format!("LoopStatus {status}"));
        self.repeat = status;
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.volume
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) {
        say(&format!("Volume {volume}"));
        self.volume = volume;
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [name, identity, state, rest @ ..] = args.as_slice() else {
        eprintln!("usage: mpris-player NAME IDENTITY STATE [ARTWORK]");
        return ExitCode::from(2);
    };
    let player = Player {
        state: state.clone(),
        track: 0,
        position: 30_000_000,
        shuffle: false,
        repeat: "None".into(),
        volume: 1.0,
        artwork: rest.first().cloned().unwrap_or_default(),
    };
    match zbus::block_on(serve(name, identity, player)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mpris-player: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Be on the bus until the standard input ends.
async fn serve(name: &str, identity: &str, player: Player) -> zbus::Result<()> {
    let connection = zbus::connection::Builder::session()
        .serve_at(PATH, Root(identity.to_string()))
        .serve_at(PATH, player)
        .name(format!("org.mpris.MediaPlayer2.{name}"))
        .build()
        .await?;
    say("ready");
    let player = connection
        .object_server()
        .interface::<_, Player>(PATH)
        .await?;
    // Read on a thread of its own, since the connection answers while this one waits.
    let (lines, mut states) = futures::channel::mpsc::unbounded();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines.unbounded_send(line).is_err() {
                break;
            }
        }
    });
    while let Some(state) = states.next().await {
        let on = player.signal_emitter().to_owned();
        player.get_mut().await.turn(state.trim(), &on).await;
    }
    Ok(())
}
