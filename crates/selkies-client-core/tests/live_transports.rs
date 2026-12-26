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
use std::f32::consts::TAU;
use std::io::BufRead as _;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustls::pki_types::PrivateKeyDer;
use selkies_client_core::audio::{OpusAudioDecoder, OpusMicEncoder};
use selkies_client_core::carrier::Carrier;
use selkies_client_core::decode::{AutoVideoDecoder, VideoDecoder};
use selkies_client_core::display::{DisplayEvent, RemoteDisplay};
use selkies_client_core::input::encoder::{key_down, key_up, mouse_absolute};
use selkies_client_core::monitors::displays_of;
use selkies_client_core::tls::sha256_fingerprint;
use selkies_client_core::{
    AuthConfig, ClientConfig, ClientCoreError, DisplayPosition, MemoryPinStore, NativeTransport,
    TlsPinStore, TlsPolicy, TransportChoice, TransportEvent, UntrustedCertificate, Wire,
};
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
    /// The ports datagrams are taken from, where not all are.
    from: OnceLock<RangeInclusive<u16>>,
    /// What answers over TCP in the server's place, once something does.
    instead: OnceLock<SocketAddr>,
    /// What the clients sent over TCP, each connection's first bytes.
    sent: Mutex<Vec<Vec<u8>>>,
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
        tokio::spawn(Arc::clone(&self).carry_datagrams(udp, server));
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if self.tcp_gone.load(Ordering::Relaxed) {
                    continue;
                }
                tokio::spawn(Arc::clone(&self).carry(client, server));
            }
        });
        front
    }

    /// Carry what comes to `udp` to `server`, and its answers back.
    async fn carry_datagrams(self: Arc<Self>, udp: Arc<UdpSocket>, server: SocketAddr) {
        let mut ways = HashMap::<SocketAddr, Arc<UdpSocket>>::new();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut packet = vec![0; 65_536];
        while let Ok((len, client)) = udp.recv_from(&mut packet).await {
            if self
                .from
                .get()
                .is_some_and(|ports| !ports.contains(&client.port()))
            {
                continue;
            }
            if let Entry::Vacant(new) = ways.entry(client) {
                let way = Arc::new(UdpSocket::bind((server.ip(), 0)).await.unwrap());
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
    }

    async fn carry(self: Arc<Self>, mut client: TcpStream, server: SocketAddr) {
        let server = self.instead.get().copied().unwrap_or(server);
        let Ok(mut server) = TcpStream::connect(server).await else {
            return;
        };
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        let cuts = self.cuts.load(Ordering::Relaxed);
        let number = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(Vec::new());
            sent.len() - 1
        };
        let (mut up, mut down) = (vec![0; 65_536], vec![0; 65_536]);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        while self.cuts.load(Ordering::Relaxed) == cuts {
            tokio::select! {
                got = client.read(&mut up) => {
                    let Ok(len @ 1..) = got else { return };
                    {
                        let sent = &mut self.sent.lock().unwrap()[number];
                        let room = 4096usize.saturating_sub(sent.len()).min(len);
                        sent.extend_from_slice(&up[..room]);
                    }
                    if server.write_all(&up[..len]).await.is_err() {
                        return;
                    }
                }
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
    asked: Option<UntrustedCertificate>,
}

struct Watched {
    client: Carrier,
    video: AutoVideoDecoder,
    audio: OpusAudioDecoder,
    seen: Seen,
    /// The displays the server last said are attached.
    displays: Vec<String>,
}

impl Watched {
    async fn connect(config: ClientConfig) -> Watched {
        let client = Carrier::connect(config).await.expect("a session");
        Watched {
            client,
            video: AutoVideoDecoder::new(),
            audio: OpusAudioDecoder::new_48k_stereo().expect("an Opus decoder"),
            seen: Seen::default(),
            displays: Vec::new(),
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
            TransportEvent::UntrustedCertificate(certificate) => seen.asked = Some(certificate),
            TransportEvent::InUse(in_use) => eprintln!("  in use: {in_use:?}"),
            TransportEvent::Notice(notice) => eprintln!("  notice: {notice}"),
            TransportEvent::ControlText(text) => {
                let config = text.strip_prefix("DISPLAY_CONFIG_UPDATE,");
                if let Some(displays) = config.and_then(displays_of) {
                    self.displays = displays;
                }
            }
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
        // The server's sound begins a little after its picture.
        self.seen.sounds = 0;
        let sound = self.until(5 * S, |w| w.seen.sounds > 0).await;
        assert!(sound.is_some(), "{word}: no sound");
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

impl Watched {
    /// The microphone and the camera: what is spoken here is recorded there, and a camera's pictures
    /// open one there.
    async fn sends(&mut self, desk: &Desk, word: &str) {
        let mut encoder = OpusMicEncoder::new(48_000, 1, 32_000).expect("an Opus encoder");
        let mut camera = openh264::encoder::Encoder::new().expect("an H.264 encoder");
        let recorded = desk.folder.join(format!("{word}.raw"));
        let mut recorder = None;
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for packet in 0..150u32 {
            tick.tick().await;
            let pcm: Vec<f32> = (0..960)
                .map(|i| (((packet * 960 + i) as f32) * 440.0 * TAU / 48_000.0).sin() * 0.5)
                .collect();
            let opus = encoder.encode_f32_to_bytes(&pcm).expect("a packet");
            self.client.send_mic_opus(opus).await.expect("sent");
            if packet % 2 == 0 {
                let grey = vec![(packet % 200) as u8; 320 * 240 * 3 / 2];
                let picture = openh264::formats::YUVBuffer::from_vec(grey, 320, 240);
                let coded = camera.encode(&picture).expect("a picture").to_vec();
                let flags = u8::from(packet == 0);
                let sent = self.client.send_webcam_frame(1, flags, coded.into());
                sent.await.expect("sent");
            }
            // The microphone there is made with the first packet.
            if packet == 50 {
                let file = format!("--device=SelkiesVirtualMic {}", recorded.display());
                let command = format!("exec parec --format=s16le --rate=48000 --channels=1 {file}");
                recorder = Some(run("sh", &["-c", &command]));
            }
            self.until(Duration::ZERO, |_| false).await;
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(1), self.client.recv_event()).await
            {
                self.take(event).await;
            }
        }
        drop(recorder);
        let heard = std::fs::read(&recorded).unwrap_or_default();
        let heard: Vec<i16> = heard
            .as_chunks::<2>()
            .0
            .iter()
            .map(|sample| i16::from_le_bytes(*sample))
            .collect();
        let loud = heard.iter().filter(|s| s.unsigned_abs() > 4000).count();
        eprintln!(
            "  {word}: {} samples recorded, {loud} of them loud",
            heard.len()
        );
        assert!(loud > 24_000, "{word}: the microphone is not heard");
        let camera = desk.said.lock().unwrap().contains("Virtual webcam serving");
        assert!(camera, "{word}: no camera");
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
    folder: PathBuf,
    typed: PathBuf,
    words: String,
    /// What the server logged.
    said: Arc<Mutex<String>>,
    _running: Vec<Running>,
}

/// An address of this machine's that is not the loopback's; nothing is sent to find it.
fn own_address() -> IpAddr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").expect("a network");
    socket.local_addr().unwrap().ip()
}

/// A port nobody has.
fn free_port() -> u16 {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.local_addr().unwrap().port()
}

/// The address the media of a WebRTC session is told to go to, where the network stands.
const MEDIA: &str = "127.0.0.2";

impl Desk {
    async fn new(mode: &str) -> Desk {
        Self::with(mode, &[]).await
    }

    /// A desk that streams over WebRTC through the network: the one address it names is the
    /// network's, and it answers there without seeking another way to the client.
    async fn of_webrtc(settings: &[&str]) -> Desk {
        let port = free_port();
        let (port_arg, address) = (
            format!("--webrtc-udp-mux-port={port}"),
            format!("--webrtc-public-ip={MEDIA}"),
        );
        let mut all = vec![&port_arg[..], &address, "--webrtc-ice-lite=true"];
        all.extend(settings);
        let desk = Self::with("webrtc", &all).await;
        let front = Arc::new(UdpSocket::bind((MEDIA, port)).await.unwrap());
        let server = SocketAddr::new(own_address(), port);
        tokio::spawn(Arc::clone(&desk.network).carry_datagrams(front, server));
        desk
    }

    async fn with(mode: &str, settings: &[&str]) -> Desk {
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
        let mut args = vec![
            "--addr=127.0.0.1",
            &port_arg,
            &mode_arg,
            "--enable-basic-auth=false",
        ];
        args.extend(settings);
        let mut command = Command::new(&server);
        command.args(&args).stdin(Stdio::null());
        command.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("a server");
        let said = Arc::new(Mutex::new(String::new()));
        let (log, saying) = (child.stderr.take().expect("a log"), Arc::clone(&said));
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(log).lines().map_while(Result::ok) {
                eprintln!("{line}");
                saying.lock().unwrap().push_str(&(line + "\n"));
            }
        });
        running.push(Running(child));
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
            folder,
            typed,
            words: String::new(),
            said,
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
    client.sends(&desk, "socketup").await;
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn over_webtransport() {
    let mut desk = Desk::new("webtransport").await;
    let mut client = desk.client().await;
    client.on(Wire::WebTransport, S).await;
    client.works(&mut desk, "session").await;
    client.sends(&desk, "sessionup").await;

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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn over_webrtc() {
    let mut desk = Desk::of_webrtc(&[]).await;
    let mut client = desk.client().await;
    client.on(Wire::WebRtc, S).await;
    client.works(&mut desk, "peer").await;
    client.sends(&desk, "peerup").await;

    desk.network.loses.store(30, Ordering::Relaxed);
    client.works(&mut desk, "lossy").await;
    desk.network.loses.store(0, Ordering::Relaxed);

    // The signaling alone is cut, which the picture does not notice.
    client.seen = Seen::default();
    desk.network.cuts.fetch_add(1, Ordering::Relaxed);
    client.until(3 * S, |_| false).await;
    assert_eq!(client.seen.statuses, [], "nothing was lost");
    assert!(client.seen.gap < S, "a gap of {:?}", client.seen.gap);

    comes_back(&mut desk, &mut client, Wire::WebRtc).await;
    client.works(&mut desk, "again").await;

    // The whole server goes over to WebSockets and back, and the client with it.
    client
        .client
        .choose(TransportChoice::WebSockets)
        .await
        .unwrap();
    let took = client.on(Wire::WebSocket, 15 * S).await;
    eprintln!("  on the WebSocket after {took:?}");
    client.works(&mut desk, "socket").await;
    client.client.choose(TransportChoice::WebRtc).await.unwrap();
    let took = client.on(Wire::WebRtc, 15 * S).await;
    eprintln!("  on WebRTC after {took:?}");
    client.works(&mut desk, "peeragain").await;
    client.client.close().await.unwrap();
}

/// The network carries media for a relay alone, which `turnserver` is.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server, a sound server and turnserver"]
async fn over_webrtc_through_a_relay() {
    let port = free_port();
    let _relay = run(
        "turnserver",
        &[
            "-n",
            "--listening-ip=127.0.0.1",
            "--relay-ip=127.0.0.1",
            &format!("--listening-port={port}"),
            "--min-port=20000",
            "--max-port=20100",
            "--realm=test",
            "--use-auth-secret",
            "--static-auth-secret=of-the-test",
            "--allow-loopback-peers",
            "--no-cli",
            "--no-tls",
            "--no-dtls",
            "--log-file=stdout",
        ],
    );
    let mut desk = Desk::of_webrtc(&[
        "--turn-host=127.0.0.1",
        &format!("--turn-port={port}"),
        "--turn-shared-secret=of-the-test",
    ])
    .await;
    desk.network.from.set(20000..=20100).unwrap();
    let mut client = desk.client().await;
    client.on(Wire::WebRtc, S).await;
    client.works(&mut desk, "relayed").await;
    client.client.close().await.unwrap();
}

/// A server with a certificate of its own is sent nothing until its user has trusted that, and then
/// it is as any other.
async fn behind_its_own_certificate(mode: &str, wire: Wire) {
    // Made here: the one a server takes by itself may be among the roots of the machine it is on.
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).expect("made");
    let folder =
        std::env::temp_dir().join(format!("live-certificate-{mode}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (cert, key) = (folder.join("cert.pem"), folder.join("key.pem"));
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let settings = [
        "--enable-https=true",
        &format!("--https-cert={}", cert.display()),
        &format!("--https-key={}", key.display()),
    ];
    let mut desk = match wire {
        Wire::WebRtc => Desk::of_webrtc(&settings).await,
        _ => Desk::with(mode, &settings).await,
    };
    desk.config.endpoint = desk.config.endpoint.replacen("http:", "https:", 1);
    desk.config.auth = AuthConfig::Token {
        token: "a-token-nobody-else-may-see".to_owned(),
    };
    let store = Arc::new(MemoryPinStore::new());
    desk.config.tls_policy = TlsPolicy::Tofu {
        store: Arc::clone(&store) as Arc<dyn TlsPinStore>,
    };
    let refused = Carrier::connect(desk.config.clone()).await.err();
    let Some(ClientCoreError::Untrusted(certificate)) = refused else {
        panic!("the certificate was taken unasked, or not for itself: {refused:?}");
    };
    eprintln!("  refused: {certificate:?}");
    assert!(!certificate.changed);
    assert_eq!(certificate.fingerprint, sha256_fingerprint(made.cert.der()));
    assert_eq!(
        store.get_pin(&certificate.host_key()),
        None,
        "nothing is trusted by asking"
    );
    // What it still says as it ends the handshake is on its way.
    tokio::time::sleep(Duration::from_millis(200)).await;
    client_sent_a_hello_alone(&desk.network.sent.lock().unwrap());

    // Trusted as the command line does it.
    desk.config.auth = AuthConfig::None;
    desk.config.tls_policy = TlsPolicy::SystemRoots;
    desk.config.tls_fingerprint = Some(certificate.fingerprint.clone());
    let mut client = desk.client().await;
    client.on(wire, S).await;
    client.works(&mut desk, "trusted").await;
    client.client.close().await.unwrap();

    // Trusted as the window does it. Then the connection is lost, and what is at the address when it
    // is looked for again has another certificate.
    store.set_pin(&certificate.host_key(), certificate.fingerprint);
    desk.config.tls_policy = TlsPolicy::Tofu { store };
    desk.config.tls_fingerprint = None;
    let mut client = desk.client().await;
    client.on(wire, S).await;
    let (other, fingerprint) = somebody_else().await;
    client.seen = Seen::default();
    desk.network.cut();
    let lost = |w: &Watched| w.seen.statuses.contains(&ConnectionStatus::Reconnecting);
    client.until(15 * S, lost).await.expect("noticed");
    desk.network.instead.set(other).unwrap();
    desk.network.sent.lock().unwrap().clear();
    // Over TCP alone: a session over UDP would find the server it is with again, and go on.
    desk.network.tcp_gone.store(false, Ordering::Relaxed);
    let asked = client.until(60 * S, |w| w.seen.asked.is_some()).await;
    eprintln!("  asked again after {:?}", asked.expect("a question"));
    let asked = client.seen.asked.take().unwrap();
    assert!(asked.changed, "it is not the one that was trusted");
    assert_eq!(asked.fingerprint, fingerprint);
    // Unanswered, it is not tried again either.
    client.until(3 * S, |_| false).await;
    assert_eq!(client.seen.statuses.last(), Some(&ConnectionStatus::Failed));
    client_sent_a_hello_alone(&desk.network.sent.lock().unwrap());
}

/// A server with a certificate of its own that takes every connection, and that certificate's
/// fingerprint.
async fn somebody_else() -> (SocketAddr, String) {
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).expect("made");
    let fingerprint = sha256_fingerprint(made.cert.der());
    let key = PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let accepting = acceptor.accept(client);
            tokio::spawn(async move {
                if let Ok(mut taken) = accepting.await {
                    let _ = taken.read_to_end(&mut Vec::new()).await;
                }
            });
        }
    });
    (at, fingerprint)
}

/// Of each connection, one TLS record of the handshake in the clear, the hello, and after it no more
/// than the alert that ends it.
fn client_sent_a_hello_alone(connections: &[Vec<u8>]) {
    let connections: Vec<_> = connections.iter().filter(|sent| !sent.is_empty()).collect();
    assert!(!connections.is_empty());
    for sent in connections {
        assert_eq!((sent[0], sent[5]), (22, 1), "a client's hello");
        let hello = 5 + usize::from(u16::from_be_bytes([sent[3], sent[4]]));
        let after = sent.len() - hello;
        eprintln!("  sent a hello of {hello} bytes and {after} bytes after it");
        // A change of cipher, six bytes, and an alert, sealed or not.
        assert!(after <= 6 + 24, "{after} bytes after the hello");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn its_own_certificate_websocket() {
    behind_its_own_certificate("websockets", Wire::WebSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn its_own_certificate_webtransport() {
    behind_its_own_certificate("webtransport", Wire::WebTransport).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn its_own_certificate_webrtc() {
    behind_its_own_certificate("webrtc", Wire::WebRtc).await;
}

/// A second display beside the first: a picture of its own size, a pointer and keys that land on it,
/// and the first one going on as it comes, leaves, and comes back.
async fn beside_the_primary(desk: &mut Desk, wire: Wire) {
    let typed = desk.folder.join("typed-beside");
    let into = format!("stty -echo; exec cat > '{}'", typed.display());
    // It lies right of the 800 pixels of the first.
    let _window = run(
        "xterm",
        &["-geometry", "80x20+830+20", "-e", "sh", "-c", &into],
    );
    let mut first = desk.client().await;
    first.on(wire, S).await;
    let mut config = desk.config.clone();
    "display2".clone_into(&mut config.display_id);
    config.display_position = Some(DisplayPosition::Right);
    (config.initial_width, config.initial_height) = (640, 480);
    let mut words = String::new();
    for word in ["beside", "besideagain"] {
        let mut second = RemoteDisplay::open(&tokio::runtime::Handle::current(), config.clone());
        let begun = Instant::now();
        let (mut pictures, mut sized) = (0, None);
        first.seen = Seen::default();
        while begun.elapsed() < 4 * S {
            first.until(Duration::from_millis(10), |_| false).await;
            while let Some(event) = second.try_next() {
                match event {
                    DisplayEvent::Picture(picture) => {
                        pictures += 1;
                        if (picture.width, picture.height) == (640, 480) {
                            sized.get_or_insert_with(|| begun.elapsed());
                        }
                    }
                    DisplayEvent::Still(_) => {}
                    DisplayEvent::Ended(why) => panic!("{word}: ended: {why}"),
                }
            }
        }
        eprintln!("  {word}: {pictures} pictures, of its size after {sized:?}");
        assert!(sized.is_some(), "{word}: no picture of its size");
        let seen = &first.seen;
        eprintln!(
            "  the first meanwhile: {} pictures, {} sounds",
            seen.pictures, seen.sounds
        );
        assert!(
            seen.pictures >= 60 && seen.sounds >= 200,
            "the first stopped"
        );
        assert!(first.displays.contains(&"display2".to_owned()));
        // The server passes on what moved, and the X server moves the pointer as a display leaves.
        second.say(mouse_absolute(180, 90, 0, 0));
        second.say(mouse_absolute(200, 100, 0, 0));
        for c in format!("{word}\n").chars() {
            let key = if c == '\n' { 0xff0d } else { u32::from(c) };
            second.say(key_down(key, 0));
            second.say(key_up(key, 0));
        }
        words.push_str(&format!("{word}\n"));
        let there = || std::fs::read_to_string(&typed).unwrap_or_default();
        for _ in 0..50 {
            if there() == words {
                break;
            }
            first.until(Duration::from_millis(60), |_| false).await;
        }
        assert_eq!(there(), words, "typed on the second display");
        drop(second);
        let left = |w: &Watched| !w.displays.contains(&"display2".to_owned());
        let left = first.until(10 * S, left).await;
        eprintln!("  {word}: gone after {left:?}");
        assert!(left.is_some(), "{word}: {:?}", first.displays);
    }
    // Another opens the same display: it takes it over, and who had it is told so, but over WebRTC,
    // where the server has both of them on it.
    let runtime = tokio::runtime::Handle::current();
    let mut mine = Some(RemoteDisplay::open(&runtime, config.clone()));
    let mut theirs = None;
    let (mut shown, mut why) = ([false; 2], None);
    let begun = Instant::now();
    while begun.elapsed() < 8 * S && !(shown[1] && (why.is_some() || wire == Wire::WebRtc)) {
        first.until(Duration::from_millis(10), |_| false).await;
        if shown[0] && theirs.is_none() && begun.elapsed() > 2 * S {
            theirs = Some(RemoteDisplay::open(&runtime, config.clone()));
        }
        for (at, display) in [&mut mine, &mut theirs].into_iter().enumerate() {
            while let Some(event) = display.as_mut().and_then(RemoteDisplay::try_next) {
                match event {
                    DisplayEvent::Picture(_) => shown[at] = true,
                    DisplayEvent::Still(_) => {}
                    DisplayEvent::Ended(told) => why = Some(told),
                }
            }
        }
    }
    eprintln!("  opened by another: {why:?}");
    assert_eq!(shown, [true; 2]);
    assert_eq!(why.is_some_and(|why| !why.is_empty()), wire != Wire::WebRtc);
    drop((mine, theirs));

    first.say(mouse_absolute(200, 100, 0, 0)).await;
    first.works(desk, "alone").await;
    first.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn two_displays_websocket() {
    let mut desk = Desk::new("websockets").await;
    beside_the_primary(&mut desk, Wire::WebSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn two_displays_webtransport() {
    let mut desk = Desk::new("webtransport").await;
    beside_the_primary(&mut desk, Wire::WebTransport).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn two_displays_webrtc() {
    let mut desk = Desk::of_webrtc(&[]).await;
    beside_the_primary(&mut desk, Wire::WebRtc).await;
}
