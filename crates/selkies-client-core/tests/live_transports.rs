/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The client against a server of its own, over each transport: picture, sound, keys, the clipboard
//! both ways, and what happens to them as the network loses packets, stops carrying UDP, carries it
//! again, and goes away for a while.
//!
//! `SELKIES_TEST_SERVER` names the server, `DISPLAY` an X server nobody uses, and the PulseAudio
//! server of the environment plays into a sink with a monitor. It needs `xterm`, `xclip` and `paplay`:
//!
//! ```text
//! SELKIES_TEST_SERVER=target/debug/selkies \
//!   cargo test -p selkies-client-core --test live_transports -- --ignored --nocapture
//! ```

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use selkies_client_core::audio::OpusAudioDecoder;
use selkies_client_core::carrier::Carrier;
use selkies_client_core::decode::{AutoVideoDecoder, VideoDecoder};
use selkies_client_core::input::encoder::{key_down, key_up, mouse_absolute};
use selkies_client_core::{ClientConfig, NativeTransport, TransportChoice, TransportEvent, Wire};
use selkies_ui::contract::ConnectionStatus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// A program that ends with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(program: &str, args: &[&str]) -> Running {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null());
    Running(command.spawn().unwrap_or_else(|e| panic!("{program}: {e}")))
}

/// What stands between the client and the server: the same port on TCP and UDP.
#[derive(Default)]
struct Network {
    /// Of each thousand datagrams, those that are lost.
    loses: AtomicU32,
    udp_gone: AtomicBool,
    /// Counted up as every connection over TCP is cut; none is taken while `tcp_gone`.
    cuts: AtomicU64,
    tcp_gone: AtomicBool,
}

impl Network {
    fn drops(&self, state: &mut u64) -> bool {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        self.udp_gone.load(Ordering::Relaxed)
            || *state % 1000 < u64::from(self.loses.load(Ordering::Relaxed))
    }

    fn cut(&self) {
        self.tcp_gone.store(true, Ordering::Relaxed);
        self.udp_gone.store(true, Ordering::Relaxed);
        self.cuts.fetch_add(1, Ordering::Relaxed);
    }

    fn mend(&self) {
        self.tcp_gone.store(false, Ordering::Relaxed);
        self.udp_gone.store(false, Ordering::Relaxed);
    }

    async fn stand_between(self: Arc<Self>, server: SocketAddr) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front = listener.local_addr().unwrap();
        let udp = Arc::new(UdpSocket::bind(front).await.unwrap());
        let of_tcp = Arc::clone(&self);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if of_tcp.tcp_gone.load(Ordering::Relaxed) {
                    continue;
                }
                tokio::spawn(Arc::clone(&of_tcp).carry(client, server));
            }
        });
        tokio::spawn(async move {
            let mut ways = HashMap::<SocketAddr, Arc<UdpSocket>>::new();
            let mut state = 0x9E37_79B9_7F4A_7C15u64;
            let mut packet = vec![0; 65_536];
            while let Ok((len, client)) = udp.recv_from(&mut packet).await {
                if let Entry::Vacant(new) = ways.entry(client) {
                    let way = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                    way.connect(server).await.unwrap();
                    new.insert(Arc::clone(&way));
                    let (udp, network) = (Arc::clone(&udp), Arc::clone(&self));
                    tokio::spawn(async move {
                        let mut state = 0xD1B5_4A32_D192_ED03u64;
                        let mut packet = vec![0; 65_536];
                        loop {
                            let Ok(len) = way.recv(&mut packet).await else {
                                continue;
                            };
                            if !network.drops(&mut state) {
                                let _ = udp.send_to(&packet[..len], client).await;
                            }
                        }
                    });
                }
                if !self.drops(&mut state) {
                    let _ = ways[&client].send(&packet[..len]).await;
                }
            }
        });
        front
    }

    async fn carry(self: Arc<Self>, mut client: TcpStream, server: SocketAddr) {
        let Ok(mut server) = TcpStream::connect(server).await else {
            return;
        };
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        let cuts = self.cuts.load(Ordering::Relaxed);
        let (mut up, mut down) = (vec![0; 65_536], vec![0; 65_536]);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        while self.cuts.load(Ordering::Relaxed) == cuts {
            tokio::select! {
                got = client.read(&mut up) => match got {
                    Ok(len) if len > 0 && server.write_all(&up[..len]).await.is_ok() => {}
                    _ => return,
                },
                got = server.read(&mut down) => match got {
                    Ok(len) if len > 0 && client.write_all(&down[..len]).await.is_ok() => {}
                    _ => return,
                },
                _ = tick.tick() => {}
            }
        }
    }
}

/// What a client saw and heard, counted up.
#[derive(Default)]
struct Seen {
    pictures: u64,
    failed: u64,
    sounds: u64,
    loudest: f32,
    /// The longest between two pictures, and when the last one came.
    gap: Duration,
    last: Option<Instant>,
    copied: String,
    statuses: Vec<ConnectionStatus>,
}

struct Watched {
    client: Carrier,
    video: AutoVideoDecoder,
    audio: OpusAudioDecoder,
    seen: Seen,
}

impl Watched {
    async fn connect(config: ClientConfig) -> Watched {
        let client = Carrier::connect(config).await.expect("a session");
        Watched {
            client,
            video: AutoVideoDecoder::new(),
            audio: OpusAudioDecoder::new_48k_stereo().expect("an Opus decoder"),
            seen: Seen::default(),
        }
    }

    async fn take(&mut self, event: TransportEvent) {
        let seen = &mut self.seen;
        match event {
            TransportEvent::VideoFrame(frame) => {
                let begun = Instant::now();
                match self.video.decode_video(&frame) {
                    Ok(Some(picture)) => {
                        assert!(picture.width > 0 && picture.height > 0);
                        seen.pictures += 1;
                        if let Some(last) = seen.last {
                            seen.gap = seen.gap.max(last.elapsed());
                        }
                        seen.last = Some(Instant::now());
                        let took = begun.elapsed().as_secs_f32() * 1000.0;
                        let _ = self.client.send_frame_ack(frame.frame_id, took).await;
                    }
                    Ok(None) => {}
                    Err(_) => seen.failed += 1,
                }
            }
            TransportEvent::AudioPacket(packet) if !packet.opus.is_empty() => {
                let mut pcm = vec![0.0; 5760 * 2];
                if let Ok(samples) = self.audio.decode_f32(&packet.opus, &mut pcm) {
                    seen.sounds += 1;
                    let loud = pcm[..samples * 2]
                        .iter()
                        .fold(0.0f32, |a, b| a.max(b.abs()));
                    seen.loudest = seen.loudest.max(loud);
                }
            }
            TransportEvent::ClipboardText { text, .. } => seen.copied = text,
            TransportEvent::ConnectionChanged(status) => seen.statuses.push(status),
            TransportEvent::InUse(in_use) => eprintln!("  in use: {in_use:?}"),
            TransportEvent::Notice(notice) => eprintln!("  notice: {notice}"),
            _ => {}
        }
    }

    /// Take what comes until `done` or for `most`; whether it was done, and after how long.
    async fn until(&mut self, most: Duration, done: impl Fn(&Watched) -> bool) -> Option<Duration> {
        let begun = Instant::now();
        while begun.elapsed() < most {
            if done(self) {
                return Some(begun.elapsed());
            }
            let wait = Duration::from_millis(20);
            match tokio::time::timeout(wait, self.client.recv_event()).await {
                Ok(Some(event)) => self.take(event).await,
                Ok(None) => return done(self).then(|| begun.elapsed()),
                Err(_) => {}
            }
        }
        done(self).then(|| begun.elapsed())
    }

    /// Forget what was seen, and watch for `time`.
    async fn watch(&mut self, time: Duration) -> &Seen {
        self.seen = Seen::default();
        self.until(time, |_| false).await;
        &self.seen
    }

    async fn on(&mut self, wire: Wire, most: Duration) -> Duration {
        let took = self.until(most, |w| w.client.wire() == wire).await;
        took.unwrap_or_else(|| {
            panic!(
                "not on {wire:?} after {most:?}, on {:?}",
                self.client.wire()
            )
        })
    }

    async fn say(&self, verb: String) {
        self.client.send_control(verb).await.expect("sent");
    }

    async fn types(&self, text: &str) {
        for c in text.chars() {
            let key = if c == '\n' { 0xff0d } else { u32::from(c) };
            self.say(key_down(key, 0)).await;
            self.say(key_up(key, 0)).await;
        }
    }

    /// Pictures and sound come, keys arrive in the order they were typed, and the clipboard goes both
    /// ways.
    async fn works(&mut self, desk: &mut Desk, word: &str) {
        let seen = self.watch(Duration::from_secs(2)).await;
        eprintln!(
            "  {word}: {} pictures ({} failed), longest gap {:?}, {} sounds, loudest {:.2}",
            seen.pictures, seen.failed, seen.gap, seen.sounds, seen.loudest
        );
        assert!(seen.pictures >= 10, "{word}: {} pictures", seen.pictures);
        assert!(seen.sounds >= 50 && seen.loudest > 0.01, "{word}: no sound");
        self.types(&format!("{word}\n")).await;
        let typed = |desk: &Desk| std::fs::read_to_string(&desk.typed).unwrap_or_default();
        desk.words.push_str(&format!("{word}\n"));
        for _ in 0..50 {
            if typed(desk) == desk.words {
                break;
            }
            self.until(Duration::from_millis(60), |_| false).await;
        }
        assert_eq!(typed(desk), desk.words, "what was typed");

        let theirs = format!("copied there, {word}");
        copy(&theirs);
        let came = self
            .until(Duration::from_secs(5), |w| w.seen.copied == theirs)
            .await;
        assert!(
            came.is_some(),
            "{word}: the client has {:?}",
            self.seen.copied
        );
        let ours = format!("copied here, {word}");
        self.say(format!("cw,{}", BASE64.encode(&ours))).await;
        for _ in 0..50 {
            if pasted() == ours {
                return;
            }
            self.until(Duration::from_millis(60), |_| false).await;
        }
        panic!("{word}: the desktop has {:?}", pasted());
    }
}

fn copy(text: &str) {
    let command = format!("printf %s '{text}' | xclip -selection clipboard -i");
    let mut shell = Command::new("sh");
    shell
        .args(["-c", &command])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    assert!(shell.status().expect("xclip").success());
}

fn pasted() -> String {
    let mut command = Command::new("timeout");
    command.args(["1", "xclip", "-selection", "clipboard", "-o"]);
    let output = command.stderr(Stdio::null()).output().expect("xclip");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A server with something to see, to hear, and to type into.
struct Desk {
    network: Arc<Network>,
    config: ClientConfig,
    typed: PathBuf,
    words: String,
    _running: Vec<Running>,
}

impl Desk {
    async fn new(mode: &str) -> Desk {
        let _ = env_logger();
        let server = std::env::var("SELKIES_TEST_SERVER").expect("SELKIES_TEST_SERVER");
        let folder = std::env::temp_dir().join(format!("live-{mode}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (typed, tone) = (folder.join("typed"), folder.join("tone.wav"));
        let _ = std::fs::remove_file(&typed);
        std::fs::write(&tone, wave(120)).unwrap();
        // The scene moves, and the pointer rests on the window that takes the keys.
        let scene = "while :; do head -c 600 /dev/urandom | base64; sleep 0.03; done";
        let into = format!("stty -echo; exec cat > '{}'", typed.display());
        let mut running = vec![
            run(
                "xterm",
                &["-geometry", "80x20+0+300", "-e", "sh", "-c", scene],
            ),
            run(
                "xterm",
                &["-geometry", "80x20+0+0", "-e", "sh", "-c", &into],
            ),
            run("paplay", &[tone.to_str().unwrap()]),
        ];
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (port_arg, mode_arg) = (format!("--port={port}"), format!("--mode={mode}"));
        let args = [
            "--addr=127.0.0.1",
            &port_arg,
            &mode_arg,
            "--enable-basic-auth=false",
        ];
        running.push(run(&server, &args));
        let at = SocketAddr::from(([127, 0, 0, 1], port));
        for _ in 0..200 {
            if TcpStream::connect(at).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let network = Arc::new(Network::default());
        let front = Arc::clone(&network).stand_between(at).await;
        let mut config = ClientConfig::new(format!("http://{front}"));
        (config.initial_width, config.initial_height) = (800, 600);
        config.preferred_encoder = Some("h264enc".to_owned());
        config.framerate = Some(30);
        Desk {
            network,
            config,
            typed,
            words: String::new(),
            _running: running,
        }
    }

    async fn client(&self) -> Watched {
        let mut client = Watched::connect(self.config.clone()).await;
        let first = client
            .until(Duration::from_secs(10), |w| w.seen.pictures > 0)
            .await;
        eprintln!("  first picture after {:?}", first.expect("a picture"));
        client.say(mouse_absolute(200, 100, 0, 0)).await;
        client
    }
}

/// Seconds of a tone, 48 kHz in stereo.
fn wave(seconds: u32) -> Vec<u8> {
    let frames = 48_000 * seconds;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + frames * 4).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&192_000u32.to_le_bytes());
    out.extend_from_slice(b"\x04\0\x10\0data");
    out.extend_from_slice(&(frames * 4).to_le_bytes());
    for i in 0..frames {
        let sample =
            ((f64::from(i) * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 9000.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Log what the client says of its connections.
fn env_logger() -> Result<(), log::SetLoggerError> {
    struct Print;
    impl log::Log for Print {
        fn enabled(&self, of: &log::Metadata<'_>) -> bool {
            of.target().starts_with("selkies_client_core")
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                eprintln!("  [{}] {}", record.level(), record.args());
            }
        }
        fn flush(&self) {}
    }
    log::set_max_level(log::LevelFilter::Debug);
    log::set_boxed_logger(Box::new(Print))
}

const S: Duration = Duration::from_secs(1);

/// The connection is lost and found again: the client comes back by itself with all it had.
async fn comes_back(desk: &mut Desk, client: &mut Watched, wire: Wire) {
    client.seen = Seen::default();
    desk.network.cut();
    let lost = |w: &Watched| w.seen.statuses.contains(&ConnectionStatus::Reconnecting);
    let noticed = client.until(15 * S, lost).await.expect("noticed");
    client.until(S, |_| false).await;
    desk.network.mend();
    let back = |w: &Watched| w.seen.statuses.last() == Some(&ConnectionStatus::Connected);
    let took = client.until(15 * S, back).await.expect("back");
    eprintln!("  the network gone was noticed after {noticed:?}, back {took:?} after it was");
    client.on(wire, S).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn over_the_websocket() {
    let mut desk = Desk::new("websockets").await;
    let mut client = desk.client().await;
    client.on(Wire::WebSocket, S).await;
    client.works(&mut desk, "socket").await;
    comes_back(&mut desk, &mut client, Wire::WebSocket).await;
    client.works(&mut desk, "socketagain").await;
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn over_webtransport() {
    let mut desk = Desk::new("webtransport").await;
    let mut client = desk.client().await;
    client.on(Wire::WebTransport, S).await;
    client.works(&mut desk, "session").await;

    desk.network.loses.store(30, Ordering::Relaxed);
    client.works(&mut desk, "lossy").await;
    desk.network.loses.store(0, Ordering::Relaxed);

    // The user's own choice, which leaves the server and everybody else where they are.
    client
        .client
        .choose(TransportChoice::WebSockets)
        .await
        .unwrap();
    client.on(Wire::WebSocket, 5 * S).await;
    client.works(&mut desk, "chosen").await;
    client
        .client
        .choose(TransportChoice::Automatic)
        .await
        .unwrap();
    client.on(Wire::WebTransport, 5 * S).await;

    desk.network.udp_gone.store(true, Ordering::Relaxed);
    let took = client.on(Wire::WebSocket, 12 * S).await;
    eprintln!("  UDP gone: on the WebSocket after {took:?}");
    client.works(&mut desk, "fallenback").await;
    desk.network.udp_gone.store(false, Ordering::Relaxed);
    let trial = client
        .until(20 * S, |w| w.client.wire() == Wire::WebTransport)
        .await;
    eprintln!("  UDP back: on WebTransport after {trial:?}");
    client.works(&mut desk, "after").await;

    let wire = client.client.wire();
    comes_back(&mut desk, &mut client, wire).await;
    client.works(&mut desk, "again").await;
    client.client.close().await.unwrap();
}
