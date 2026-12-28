/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The choice of player, what is read of one, and the listener against a bus of its own.

#[cfg(target_os = "linux")]
use super::mpris::{PATH, PLAYERCTLD, followed, read, words};
use super::*;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::io::BufRead;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
#[cfg(target_os = "linux")]
use zbus::Variant;

fn plays(status: Status, title: &str) -> Playback {
    Playback {
        status,
        title: title.to_string(),
        controllable: true,
        ..Default::default()
    }
}

fn current(players: &Players) -> Option<&str> {
    players.current().map(|p| p.name.as_str())
}

/// A player by its title, or without one, and its process.
fn who(title: &str, pid: u32) -> Introduction {
    Introduction {
        title: Some(title.to_string()).filter(|title| !title.is_empty()),
        entry: None,
        pid: Some(pid),
    }
}

/// A stream that gives itself a player's name.
fn stream(name: &str) -> Stream {
    Stream {
        pid: None,
        names: vec![name.to_string()],
    }
}

#[test]
fn the_choice_goes_to_the_player_that_plays_and_started_last() {
    let mut players = Players::default();
    assert_eq!(players.payload(&Artwork::None), nothing());
    players.update("a", plays(Status::Playing, "one"));
    assert_eq!(current(&players), None, "not before it is heard");
    players.hear(Some(&[stream("a")]));
    assert_eq!(current(&players), Some("a"));
    players.update("b", plays(Status::Playing, "two"));
    assert_eq!(current(&players), Some("a"), "not before that one is heard");
    players.hear(Some(&[stream("A"), stream("B")]));
    assert_eq!(current(&players), Some("b"));
    players.update("a", plays(Status::Playing, "another track"));
    assert_eq!(current(&players), Some("b"), "a new track is no new start");
    players.update("b", plays(Status::Paused, "two"));
    assert_eq!(current(&players), Some("a"), "the other one plays still");
    players.update("a", plays(Status::Paused, "another track"));
    assert_eq!(current(&players), Some("a"), "pausing keeps it current");
}

#[test]
fn the_choice_never_goes_to_a_player_that_does_not_play() {
    let mut players = Players::default();
    players.update("paused", plays(Status::Paused, "before"));
    players.hear(None);
    assert_eq!(current(&players), None, "one that is there from the start");
    let told = players.payload(&Artwork::None);
    assert_eq!(told["state"], json!("none"));
    assert_eq!(
        told["players"],
        json!([{"id": "paused", "name": "paused"}]),
        "though it is there to pick"
    );
    players.update("a", plays(Status::Playing, "one"));
    players.hear(None);
    players.update("a", plays(Status::Paused, "one"));
    players.update("new", plays(Status::Paused, "not yet"));
    players.update("stopped", plays(Status::Stopped, "not yet"));
    players.hear(None);
    assert_eq!(
        current(&players),
        Some("a"),
        "one that appears beside a pause"
    );
    players.remove("a");
    assert_eq!(current(&players), None, "one that is left over");
    players.update("new", plays(Status::Playing, "now"));
    players.hear(None);
    assert_eq!(current(&players), Some("new"), "it plays");
}

#[test]
fn a_player_without_sound_is_not_gone_to_and_not_stayed_with() {
    let mut players = Players::default();
    let long_ago = Instant::now().checked_sub(SILENT_AFTER).unwrap();
    let play_silently = |players: &mut Players, name: &str| {
        players.update(name, plays(Status::Playing, "an animation"));
        let player = players.players.iter_mut().find(|p| p.name == name);
        player.unwrap().playing = Some(long_ago);
    };
    play_silently(&mut players, "browser");
    players.hear(Some(&[]));
    assert_eq!(current(&players), None);
    assert!(players.unheard().is_some(), "it is listened for still");

    players.update("music", plays(Status::Playing, "a song"));
    players.hear(Some(&[stream("music")]));
    players.update("music", plays(Status::Paused, "a song"));
    players.hear(Some(&[]));
    assert_eq!(current(&players), Some("music"), "not even beside a pause");

    players.hear(Some(&[stream("browser")]));
    assert_eq!(current(&players), Some("browser"), "its sound came later");
    assert!(players.unheard().is_none());
    players.update("browser", plays(Status::Paused, "a video"));
    players.update("browser", plays(Status::Playing, "a video"));
    players.hear(Some(&[]));
    assert_eq!(current(&players), Some("browser"), "its stream is to come");
    play_silently(&mut players, "browser");
    players.hear(Some(&[]));
    assert_eq!(current(&players), None, "it stayed silent");

    players.pick(Some("browser"));
    assert_eq!(current(&players), Some("browser"), "a page may pick it");
}

#[test]
fn a_player_nobody_listened_for_is_not_silent() {
    let mut players = Players::default();
    let long_ago = Instant::now().checked_sub(SILENT_AFTER * 2).unwrap();
    for (name, since) in [("late", SILENT_AFTER), ("early", Duration::ZERO)] {
        players.update(name, plays(Status::Playing, "a song"));
        let player = players.players.iter_mut().find(|p| p.name == name);
        player.unwrap().playing = Some(long_ago + since);
    }
    players.chosen = Some("early".into());
    players.choose();
    assert_eq!(current(&players), Some("early"), "it was not asked for");
    players.hear(Some(&[stream("early"), stream("late")]));
    assert_eq!(
        current(&players),
        Some("late"),
        "of those heard at once, the one that started last"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_stream_is_told_by_its_process_or_its_name() {
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let (own, started) = (std::process::id(), child.id());
    let of = |pid: u32| Stream {
        pid: Some(pid),
        names: vec!["AudioStream".into()],
    };
    let mut players = Players::default();
    players.update(
        "org.mpris.MediaPlayer2.firefox.instance_1_2",
        plays(Status::Playing, ""),
    );
    let player = |players: &Players, stream: &Stream| stream.is_of(&players.players[0]);
    let name = "org.mpris.MediaPlayer2.firefox.instance_1_2";
    players.introduce(name, who("Mozilla firefox", own));
    assert!(player(&players, &of(own)));
    assert!(player(&players, &of(started)), "a process of the player's");
    assert!(!player(&players, &of(1)));
    assert!(player(&players, &stream("Firefox")), "by the bus name");
    assert!(!player(&players, &stream("Spotify")));
    players.introduce(
        name,
        Introduction {
            entry: Some("org.some.App".into()),
            ..who("Player", started)
        },
    );
    assert!(!player(&players, &of(own)), "the player's parent is not it");
    assert!(
        player(&players, &stream("org.some.app")),
        "by the desktop entry"
    );

    let told = Playback {
        stands_for: Some(own),
        ..plays(Status::Playing, "")
    };
    players.update(name, told);
    assert!(player(&players, &of(own)), "by the process it tells of");
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_stream_is_read_off_the_sound_servers_description() {
    let properties = [
        ("application.name", "Spotify"),
        ("application.process.id", "42"),
    ];
    let node = PulseNode {
        proplist: properties.map(|(k, v)| (k.into(), v.into())).into(),
        ..Default::default()
    };
    let stream = Stream::of(&node);
    assert_eq!(
        (stream.pid, stream.names),
        (Some(42), vec!["Spotify".to_string()])
    );
}

#[test]
fn a_browsers_own_player_gives_way_to_the_integration_that_tells_of_it() {
    let (own, told) = ("firefox.instance_1_2", "plasma-browser-integration");
    let of = |pid: u32, status: Status| Playback {
        stands_for: Some(pid),
        ..plays(status, "now")
    };
    let mut players = Players::default();
    players.update("other", plays(Status::Paused, "other"));
    players.introduce("other", who("", 9));
    players.update(told, of(7, Status::Playing));
    players.introduce(told, who("", 8));
    players.hear(None);
    players.update(own, plays(Status::Playing, "stale"));
    players.introduce(own, who("", 7));
    players.hear(None);
    assert_eq!(
        current(&players),
        Some(told),
        "though the other started last"
    );
    assert_eq!(players.offered().count(), 2);
    players.update(told, of(7, Status::Paused));
    assert_eq!(
        current(&players),
        Some(told),
        "in its pause between two tracks too"
    );
    players.remove(told);
    assert_eq!(
        current(&players),
        Some(own),
        "left alone, the browser's own is it"
    );
}

#[test]
fn a_player_that_takes_no_control_is_never_current() {
    let mut players = Players::default();
    let mut playback = plays(Status::Playing, "one");
    playback.controllable = false;
    players.update("a", playback);
    players.hear(None);
    assert_eq!(current(&players), None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_stopped_player_counts_only_with_something_to_play() {
    let stopped = |can_play: bool| {
        let property = |v: Variant<'_>| v.try_into_owned().unwrap();
        read(&HashMap::from([
            ("PlaybackStatus".to_string(), property("Stopped".into())),
            ("CanControl".to_string(), property(true.into())),
            ("CanPlay".to_string(), property(can_play.into())),
        ]))
    };
    assert!(stopped(true).controllable);
    assert!(!stopped(false).controllable);
}

#[cfg(target_os = "linux")]
#[test]
fn playerctld_repeats_the_others_and_is_not_followed() {
    assert!(followed("org.mpris.MediaPlayer2.spotify"));
    assert!(followed("org.mpris.MediaPlayer2.firefox.instance_1_23"));
    assert!(!followed(PLAYERCTLD));
    assert!(!followed("org.freedesktop.Notifications"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_text_is_held_to_its_bound_and_a_list_is_joined() {
    assert_eq!(words(&Variant::from(vec!["A", "B"])), "A, B");
    assert_eq!(words(&Variant::from(7u32)), "");
    let long = "é".repeat(TEXT_CHARS + 10);
    assert_eq!(words(&Variant::from(long)).chars().count(), TEXT_CHARS);
}

#[test]
fn only_the_named_actions_parse() {
    assert_eq!(Action::parse(&["next"]), Some(Action::Next));
    assert_eq!(
        Action::parse(&["seek", "1.5"]),
        Some(Action::Seek(Duration::from_millis(1500)))
    );
    for other in ["Next", "Quit", "", "playpause", "seek"] {
        assert_eq!(Action::parse(&[other]), None, "{other}");
    }
    for place in ["-1", "NaN", "inf", "1e300", ""] {
        assert_eq!(Action::parse(&["seek", place]), None, "{place}");
    }
    assert_eq!(
        Action::parse(&["shuffle", "1"]),
        Some(Action::Shuffle(true))
    );
    assert_eq!(Action::parse(&["shuffle", "yes"]), None);
    assert_eq!(
        Action::parse(&["repeat", "track"]),
        Some(Action::Repeat(Repeat::Track))
    );
    assert_eq!(Action::parse(&["repeat", "Track"]), None);
    assert_eq!(Action::parse(&["volume", "0.5"]), Some(Action::Volume(0.5)));
    for volume in ["-0.1", "1.1", "NaN", ""] {
        assert_eq!(Action::parse(&["volume", volume]), None, "{volume}");
    }
    assert_eq!(
        Action::parse(&["pick", "vlc"]),
        Some(Action::Pick(Some("vlc".into())))
    );
    assert_eq!(Action::parse(&["pick", ""]), Some(Action::Pick(None)));
    assert_eq!(Action::parse(&["artwork"]), Some(Action::Artwork));
}

#[test]
fn a_picked_player_is_current_whenever_it_is_there() {
    let (one, two) = (
        "org.mpris.MediaPlayer2.one.instance_1",
        "org.mpris.MediaPlayer2.two",
    );
    let mut players = Players::default();
    players.update(one, plays(Status::Paused, "a"));
    players.update(two, plays(Status::Playing, "b"));
    players.hear(None);
    assert_eq!(current(&players), Some(two), "automatic unless picked");
    players.pick(Some("one.instance_1"));
    assert_eq!(current(&players), Some(one));
    assert_eq!(players.payload(&Artwork::None)["picked"], json!(true));
    players.update(two, plays(Status::Paused, "b"));
    players.update(two, plays(Status::Playing, "b"));
    players.hear(None);
    assert_eq!(current(&players), Some(one), "though another starts");

    players.remove(one);
    assert_eq!(current(&players), Some(two), "automatic while it is away");
    assert_eq!(players.payload(&Artwork::None)["picked"], json!(false));
    let again = "org.mpris.MediaPlayer2.one.instance_2";
    players.update(again, plays(Status::Paused, "a"));
    assert_eq!(current(&players), Some(again), "the application is back");
    players.update(one, plays(Status::Paused, "a"));
    assert_eq!(current(&players), Some(one), "the very one goes first");
    players.clear();
    assert_eq!(current(&players), None);
    players.update(again, plays(Status::Paused, "a"));
    assert_eq!(current(&players), Some(again), "on a new bus too");

    players.pick(None);
    assert_eq!(current(&players), None, "the automatic choice is a pick");
    players.pick(Some("org.freedesktop.systemd1"));
    assert_eq!(players.picked, None, "only a player is picked");
}

#[test]
fn a_playing_tracks_position_runs_on_from_where_it_was_read() {
    let at = |position: f64| Playback {
        position,
        length: 100.0,
        rate: 2.0,
        ..plays(Status::Playing, "one")
    };
    let mut players = Players::default();
    let told = |players: &Players| {
        players.payload(&Artwork::None)["position"]
            .as_f64()
            .unwrap()
    };
    let pass = |players: &mut Players, seconds: u64| {
        let passed = Duration::from_secs(seconds);
        players.players[0].placed = Instant::now().checked_sub(passed).unwrap();
    };
    let near = |a: f64, b: f64| (a - b).abs() < 0.5;
    players.update("a", at(10.0));
    players.pick(Some("a"));
    pass(&mut players, 5);
    assert!(near(told(&players), 20.0), "whatever has it told again");
    players.update("a", at(10.0));
    assert!(
        near(told(&players), 20.0),
        "a player that does not keep its position says the same"
    );
    players.jumped("a");
    players.update("a", at(10.0));
    assert!(near(told(&players), 10.0), "unless it went back there");
    players.update("a", at(30.0));
    assert!(near(told(&players), 30.0));
    pass(&mut players, 60);
    assert!(near(told(&players), 100.0), "to its end");
    players.update("a", plays(Status::Paused, "one"));
    pass(&mut players, 60);
    assert!(near(told(&players), 0.0), "a paused one stays");
}

#[test]
fn a_player_under_two_names_is_one_player() {
    let (own, instance) = (
        "org.mpris.MediaPlayer2.vlc",
        "org.mpris.MediaPlayer2.vlc.instance12",
    );
    let mut players = Players::default();
    for name in [instance, own] {
        players.update(name, plays(Status::Playing, "one"));
        players.introduce(name, who("VLC media player", 12));
    }
    players.hear(None);
    assert_eq!(current(&players), Some(own));
    assert_eq!(players.offered().count(), 1);
    players.pick(Some("vlc.instance12"));
    assert_eq!(current(&players), Some(own), "by its other name too");
    players.pick(None);
    let beside = "org.mpris.MediaPlayer2.vlc.instance34";
    players.update(beside, plays(Status::Paused, "two"));
    players.introduce(beside, who("VLC media player", 34));
    assert_eq!(players.offered().count(), 2, "another process is another");
    players.remove(own);
    assert_eq!(
        current(&players),
        Some(instance),
        "with the one it has left"
    );

    // One process may have players of its own for several devices.
    let mut players = Players::default();
    for name in ["kdeconnect.mpris_1", "kdeconnect.mpris_2"] {
        players.update(name, plays(Status::Paused, "one"));
        players.introduce(name, who("", 7));
    }
    assert_eq!(players.offered().count(), 2);
}

#[test]
fn a_picture_is_read_unless_the_operator_locked_it_off() {
    assert!(artwork_read(true, false) && artwork_read(true, true));
    assert!(artwork_read(false, false), "off, a page may turn it on");
    assert!(!artwork_read(false, true));
}

#[test]
fn a_dragged_volume_is_set_once_where_it_ends() {
    assert_eq!(
        without_overtaken(vec![
            Action::Volume(0.1),
            Action::Next,
            Action::Volume(0.2),
            Action::Volume(0.3),
        ]),
        [Action::Next, Action::Volume(0.3)]
    );
}

#[test]
fn a_position_is_told_again_only_where_it_jumped() {
    let at = |position: f64| json!({"state": "playing", "title": "a", "length": 100.0, "position": position, "rate": 1.0});
    let later = run_on(at(10.0), Duration::from_secs(5));
    assert_eq!(later["position"], json!(15.0));
    let five = Duration::from_secs(5);
    assert!(known(&at(10.0), five, &at(15.3)));
    assert!(!known(&at(10.0), five, &at(40.0)));
    assert!(
        !known(&at(10.0), five, &at(10.0)),
        "it went back to where it was"
    );
    assert_eq!(
        run_on(at(98.0), Duration::from_secs(5))["position"],
        json!(100.0)
    );
    let mut paused = at(10.0);
    paused["state"] = json!("paused");
    assert_eq!(run_on(paused.clone(), Duration::from_secs(5)), paused);
    assert!(!known(&at(10.0), five, &paused));
}

/// A bus that is not there is looked for less and less often, and at once as a page joins.
#[test]
fn a_page_that_joins_ends_the_wait_for_a_bus() {
    let (mut joins, joining) = mpsc::channel(0);
    let mut audience = Audience {
        pages: Box::new(|| 0),
        joining,
        joined: None,
    };
    let begun = Instant::now();
    assert!(!audience.joins_within(Duration::from_millis(30)));
    assert!(begun.elapsed() >= Duration::from_millis(30));
    assert!(!audience.there());

    let page = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        joins.try_send(()).unwrap();
        joins
    });
    assert!(audience.joins_within(RETRY_MOST));
    assert!(begun.elapsed() < RETRY, "not at the wait's end");
    assert!(audience.there(), "the page counts from its joining on");
    let _joins = page.join().unwrap();

    assert_eq!(longer(RETRY), RETRY * 2);
    assert_eq!(longer(longer(longer(RETRY))), RETRY_MOST);
    assert_eq!(longer(RETRY_MOST), RETRY_MOST);
}

/// A player of one track that records the methods it is called with.
#[cfg(target_os = "linux")]
struct Fake {
    status: &'static str,
    calls: Arc<Mutex<Vec<&'static str>>>,
    position: i64,
    shuffle: bool,
    repeat: String,
    volume: f64,
    artwork: String,
}

#[cfg(target_os = "linux")]
#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Fake {
    async fn play(&mut self, #[zbus(signal_emitter)] on: zbus::object_server::SignalEmitter<'_>) {
        self.calls.lock().push("Play");
        self.status = "Playing";
        let _ = self.playback_status_changed(&on).await;
    }

    async fn pause(&mut self, #[zbus(signal_emitter)] on: zbus::object_server::SignalEmitter<'_>) {
        self.calls.lock().push("Pause");
        self.status = "Paused";
        let _ = self.playback_status_changed(&on).await;
    }

    fn next(&self) {
        self.calls.lock().push("Next");
    }

    async fn set_position(
        &mut self,
        track: zbus::ObjectPath<'_>,
        position: i64,
        #[zbus(signal_emitter)] on: zbus::object_server::SignalEmitter<'_>,
    ) {
        assert_eq!(track.as_str(), "/track/1");
        self.calls.lock().push("SetPosition");
        self.position = position;
        let _ = Self::seeked(&on, position).await;
    }

    #[zbus(signal)]
    async fn seeked(on: &zbus::object_server::SignalEmitter<'_>, position: i64)
    -> zbus::Result<()>;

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
        self.shuffle = on;
    }

    #[zbus(property)]
    fn loop_status(&self) -> &str {
        &self.repeat
    }

    #[zbus(property)]
    fn set_loop_status(&mut self, status: String) {
        self.repeat = status;
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.volume
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) {
        self.volume = volume;
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.status
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, Variant<'static>> {
        HashMap::from([
            ("xesam:title".to_string(), Variant::from("Song")),
            ("xesam:artist".to_string(), Variant::from(vec!["Band"])),
            ("mpris:length".to_string(), Variant::from(180_000_000u64)),
            ("mpris:trackid".to_string(), Variant::from("/track/1")),
            (
                "mpris:artUrl".to_string(),
                Variant::from(self.artwork.clone()),
            ),
        ])
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

/// A session bus of the test's own, ended with it.
#[cfg(target_os = "linux")]
struct Bus {
    daemon: std::process::Child,
    address: String,
}

#[cfg(target_os = "linux")]
impl Bus {
    fn start() -> Bus {
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs");
        let mut address = String::new();
        std::io::BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .expect("it says its address");
        Bus {
            daemon,
            address: address.trim().to_string(),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

#[cfg(target_os = "linux")]
fn wait_for(what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !holds() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_player_on_the_bus_is_told_and_takes_the_keys() {
    let bus = Bus::start();
    let told: Arc<Mutex<Vec<Json>>> = Arc::default();
    let (mut presses, mut pressed) = mpsc::channel(PRESSES);
    let (address, sink) = (bus.address.clone(), told.clone());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // The player is heard once the test says so.
    let sounding = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicUsize::new(0));
    let (streams, asks) = (sounding.clone(), asked.clone());
    let sounds: Listen = Arc::new(move || {
        asks.fetch_add(1, SeqCst);
        let on = streams.load(SeqCst);
        let streams = on.then(|| stream("fake")).into_iter().collect();
        Box::pin(async move { Some(streams) })
    });
    // No page is there at first.
    let pages = Arc::new(AtomicUsize::new(0));
    let counted = pages.clone();
    let (mut joins, joining) = mpsc::channel(0);
    let mut audience = Audience {
        pages: Box::new(move || counted.load(SeqCst)),
        joining,
        joined: None,
    };
    let handle = runtime.handle().clone();
    std::thread::spawn(move || {
        let mut source = zbus::block_on(mpris::Bus::open(&address)).unwrap();
        zbus::block_on(listen(
            &handle,
            &sounds,
            &mut source,
            &mut Players::default(),
            &mut audience,
            &mut pressed,
            &mut |payload| {
                sink.lock().push(payload);
            },
        ))
    });
    let last = |field: &str| told.lock().last().map(|p| p[field].clone());
    wait_for("no player yet", || last("state") == Some(json!("none")));

    let dir = tempfile::tempdir().unwrap();
    let cover = dir.path().join("cover.png");
    image::RgbImage::new(8, 8).save(&cover).unwrap();
    let calls: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let player = zbus::block_on(async {
        zbus::connection::Builder::address(bus.address.as_str())
            .serve_at(
                PATH,
                Fake {
                    status: "Paused",
                    calls: calls.clone(),
                    position: 5_000_000,
                    shuffle: false,
                    repeat: "None".into(),
                    volume: 1.0,
                    artwork: url::Url::from_file_path(&cover).unwrap().into(),
                },
            )
            .name("org.mpris.MediaPlayer2.fake")
            .build()
            .await
    })
    .expect("the player joins the bus");
    let offered = json!([{"id": "fake", "name": "fake"}]);
    wait_for("the paused player is offered", || {
        last("players") == Some(offered.clone())
    });
    assert_eq!(last("state"), Some(json!("none")), "and not gone to");
    presses.try_send(Action::Pick(Some("fake".into()))).unwrap();
    wait_for("the player is told", || {
        last("state") == Some(json!("paused"))
    });
    assert_eq!(last("title"), Some(json!("Song")));
    assert_eq!(last("artist"), Some(json!("Band")));
    assert_eq!(last("can_next"), Some(json!(true)));
    assert_eq!(last("can_previous"), Some(json!(false)));

    presses.try_send(Action::Pick(None)).unwrap();
    wait_for("left to itself there is none", || {
        last("state") == Some(json!("none"))
    });
    presses.try_send(Action::Pick(Some("fake".into()))).unwrap();
    presses.try_send(Action::Play).unwrap();
    wait_for("it plays", || last("state") == Some(json!("playing")));
    presses.try_send(Action::Pick(None)).unwrap();
    wait_for("but is not heard", || last("state") == Some(json!("none")));
    std::thread::sleep(LISTEN * 2);
    assert_eq!(asked.load(SeqCst), 0, "nobody is there to ask for");
    let back = Instant::now();
    pages.store(1, SeqCst);
    wait_for("a page is back, which never left", || {
        asked.load(SeqCst) > 1
    });
    let most = back.elapsed().as_millis() / LISTEN.as_millis() + 2;
    assert!(
        u128::try_from(asked.load(SeqCst)).unwrap() <= most,
        "at intervals"
    );
    assert_eq!(last("state"), Some(json!("none")), "it is silent still");
    pages.store(0, SeqCst);
    std::thread::sleep(LISTEN * 2);
    let before = asked.load(SeqCst);
    std::thread::sleep(LISTEN * 3);
    assert_eq!(asked.load(SeqCst), before, "it went");
    joins.try_send(()).unwrap();
    wait_for("another joins", || asked.load(SeqCst) > before);
    sounding.store(true, SeqCst);
    wait_for("it is heard", || last("state") == Some(json!("playing")));
    let place = || last("position").unwrap().as_f64().unwrap();
    let (before, at) = (place(), Instant::now());
    std::thread::sleep(Duration::from_millis(1500));
    presses.try_send(Action::Volume(0.5)).unwrap();
    wait_for("it is told again", || last("volume") == Some(json!(0.5)));
    let passed = place() - before;
    let off = passed - at.elapsed().as_secs_f64();
    assert!(off.abs() < 0.5, "its position ran on, by {passed} s");
    presses.try_send(Action::Next).unwrap();
    presses.try_send(Action::Pause).unwrap();
    wait_for("it pauses", || last("state") == Some(json!("paused")));
    assert_eq!(last("length"), Some(json!(180.0)));
    assert_eq!(last("position"), Some(json!(5.0)));
    presses
        .try_send(Action::Seek(Duration::from_secs(500)))
        .unwrap();
    wait_for("it seeks, to its end at most", || {
        last("position") == Some(json!(180.0))
    });
    assert_eq!(*calls.lock(), ["Play", "Next", "Pause", "SetPosition"]);

    presses.try_send(Action::Shuffle(true)).unwrap();
    presses.try_send(Action::Repeat(Repeat::Playlist)).unwrap();
    presses.try_send(Action::Volume(0.25)).unwrap();
    wait_for("its settings follow", || {
        last("shuffle") == Some(json!(true))
            && last("repeat") == Some(json!("playlist"))
            && last("volume") == Some(json!(0.25))
    });
    assert_eq!(last("player"), Some(json!("fake")));
    assert_eq!(
        last("players"),
        Some(json!([{"id": "fake", "name": "fake"}]))
    );
    assert_eq!(
        last("artwork"),
        Some(json!(null)),
        "no page asked for its picture"
    );
    presses.try_send(Action::Artwork).unwrap();
    wait_for("its picture is read", || {
        last("artwork").is_some_and(|id| id.as_str().is_some_and(|id| id.len() == 32))
    });

    drop(player);
    wait_for("it is gone", || last("state") == Some(json!("none")));
}
