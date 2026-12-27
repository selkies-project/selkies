/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The client against a server of its own, over each transport: picture, sound, keys, the clipboard
//! both ways, and what happens to them as the network loses packets, stops carrying UDP, carries it
//! again, and goes away for a while; and what it does as the server changes its mode or the encoder.
//! Pictures and formatted text are copied both ways, and a printed document is taken.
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
use selkies_client_core::audio::{Ear, OpusAudioDecoder, OpusMicEncoder};
use selkies_client_core::camera::{
    CameraEncoder, Coded, DEFAULT_BITRATE, Matrix, RawFormat, RawPicture, START_BITRATE,
};
use selkies_client_core::carrier::Carrier;
use selkies_client_core::decode::{AutoVideoDecoder, DecodedFrame, VideoDecoder};
use selkies_client_core::display::{DisplayEvent, RemoteDisplay};
use selkies_client_core::http::{SelkiesHttpClient, Source};
use selkies_client_core::input::copies::{Outgoing, send_copies};
use selkies_client_core::input::encoder::{key_down, key_up, mouse_absolute};
use selkies_client_core::input::{ClipboardContent, ClipboardPayload};
use selkies_client_core::monitors::{HostDisplays, displays_of, host_displays};
use selkies_client_core::tls::sha256_fingerprint;
use selkies_client_core::{
    AuthConfig, ClientConfig, ClientCoreError, DisplayPosition, MemoryPinStore, NativeTransport,
    TlsPinStore, TlsPolicy, TransportChoice, TransportEvent, UntrustedCertificate, VideoCodec,
    Wire,
};
use selkies_ui::contract::ConnectionStatus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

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
    /// Of a thousand pieces of TCP's way up, those that are lost once.
    stalls: AtomicU32,
    /// The bits a second that go up, where that is limited. What does not fit waits up to [`QUEUE`], as
    /// in a router. Past it a datagram is lost, and a connection over TCP is read no further.
    narrow: AtomicU64,
    udp_gone: AtomicBool,
    /// Counted up as every connection over TCP is cut; none is taken while `tcp_gone`.
    cuts: AtomicU64,
    tcp_gone: AtomicBool,
    /// Nothing the server sends over TCP is passed on, until it all is.
    tcp_held: AtomicBool,
    /// The ports datagrams are taken from, where not all are.
    from: OnceLock<RangeInclusive<u16>>,
    /// What answers over TCP in the server's place, once something does.
    instead: OnceLock<SocketAddr>,
    /// What the clients sent over TCP, each connection's first bytes.
    sent: Mutex<Vec<Vec<u8>>>,
}

/// Whether it is one of the `of` in a thousand.
fn by_chance(of: &AtomicU32, state: &mut u64) -> bool {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % 1000 < u64::from(of.load(Ordering::Relaxed))
}

/// The longest a datagram waits for a narrow link.
const QUEUE: Duration = Duration::from_millis(300);

impl Network {
    /// Carry datagrams up a link that may be narrow.
    async fn climb(
        self: Arc<Self>,
        mut datagrams: UnboundedReceiver<(Vec<u8>, Arc<UdpSocket>, Instant)>,
    ) {
        let mut free = Instant::now();
        while let Some((datagram, way, came)) = datagrams.recv().await {
            let narrow = self.narrow.load(Ordering::Relaxed);
            if narrow > 0 {
                free = free.max(came);
                if free - came > QUEUE {
                    continue;
                }
                let bits = (datagram.len() as f64 + 28.0) * 8.0;
                free += Duration::from_secs_f64(bits / narrow as f64);
                tokio::time::sleep_until(free.into()).await;
            }
            let _ = way.send(&datagram).await;
        }
    }

    fn drops(&self, state: &mut u64) -> bool {
        self.udp_gone.load(Ordering::Relaxed) || by_chance(&self.loses, state)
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
        // What a connection has on the way to here is a queue as well, and no longer than the other.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let listener = socket.listen(64).unwrap();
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
        let (climbs, datagrams) = unbounded_channel();
        tokio::spawn(Arc::clone(&self).climb(datagrams));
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
                let way = Arc::clone(&ways[&client]);
                let _ = climbs.send((packet[..len].to_vec(), way, Instant::now()));
            }
        }
    }

    async fn carry(self: Arc<Self>, client: TcpStream, server: SocketAddr) {
        let server = self.instead.get().copied().unwrap_or(server);
        let Ok(server) = TcpStream::connect(server).await else {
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
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        let climbs = async {
            let mut up = vec![0; 4096];
            let mut free = Instant::now();
            let mut state = 88_172_645_463_325_252;
            while let Ok(len @ 1..) = from_client.read(&mut up).await {
                // A test that forgot what was sent asks after later connections.
                if let Some(sent) = self.sent.lock().unwrap().get_mut(number) {
                    let room = 4096usize.saturating_sub(sent.len()).min(len);
                    sent.extend_from_slice(&up[..room]);
                }
                let narrow = self.narrow.load(Ordering::Relaxed);
                if narrow > 0 {
                    let takes = S.mul_f64(len as f64 * 8.0 / narrow as f64);
                    free = free.max(Instant::now()) + takes;
                    tokio::time::sleep_until(free.into()).await;
                }
                // What is lost is sent again a round trip later, and all behind it waits.
                if by_chance(&self.stalls, &mut state) {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                if to_server.write_all(&up[..len]).await.is_err() {
                    break;
                }
            }
        };
        let falls = async {
            let mut down = vec![0; 65_536];
            while let Ok(len @ 1..) = from_server.read(&mut down).await {
                while self.tcp_held.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if to_client.write_all(&down[..len]).await.is_err() {
                    break;
                }
            }
        };
        let cut = async {
            while self.cuts.load(Ordering::Relaxed) == cuts {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            () = climbs => {}
            () = falls => {}
            () = cut => {}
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
    /// Every copy that came, whole.
    copies: Vec<ClipboardPayload>,
    /// The documents that were announced.
    printed: Vec<String>,
    statuses: Vec<ConnectionStatus>,
    asked: Option<UntrustedCertificate>,
    /// The codec of the last picture that came.
    codec: Option<VideoCodec>,
}

struct Watched {
    client: Arc<Carrier>,
    video: AutoVideoDecoder,
    audio: OpusAudioDecoder,
    /// The sound as a device would play it.
    sound: Ear,
    seen: Seen,
    /// The displays the server last said are attached.
    displays: Vec<String>,
    /// And where they are.
    host: HostDisplays,
    /// The bitrate the connection has room for from a camera.
    room: u32,
}

impl Watched {
    async fn connect(config: ClientConfig) -> Watched {
        let client = Carrier::connect(config).await.expect("a session");
        Watched {
            client: Arc::new(client),
            video: AutoVideoDecoder::new(),
            audio: OpusAudioDecoder::new_48k_stereo().expect("an Opus decoder"),
            sound: Ear::default(),
            seen: Seen::default(),
            displays: Vec::new(),
            host: HostDisplays::default(),
            room: START_BITRATE,
        }
    }

    async fn take(&mut self, event: TransportEvent) {
        match &event {
            TransportEvent::ServerSettings(settings) => self.sound.told(settings),
            TransportEvent::AudioPacket(packet) => self.sound.hear(packet),
            TransportEvent::PacingHint(hint) => self.sound.hint(*hint),
            _ => {}
        }
        let seen = &mut self.seen;
        match event {
            TransportEvent::VideoFrame(frame) => {
                let begun = Instant::now();
                seen.codec = Some(frame.codec);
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
            TransportEvent::AudioPacket(packet) if !packet.data.is_empty() => {
                let mut pcm = vec![0.0; 5760 * 2];
                if let Ok(samples) = self.audio.decode_f32(&packet.data, &mut pcm) {
                    seen.sounds += 1;
                    let loud = pcm[..samples * 2]
                        .iter()
                        .fold(0.0f32, |a, b| a.max(b.abs()));
                    seen.loudest = seen.loudest.max(loud);
                }
            }
            TransportEvent::Clipboard(copy) => {
                if let Ok(ClipboardContent::Text(text)) = copy.content() {
                    seen.copied = text;
                }
                seen.copies.push(copy);
            }
            TransportEvent::ConnectionChanged(status) => seen.statuses.push(status),
            TransportEvent::UntrustedCertificate(certificate) => seen.asked = Some(certificate),
            TransportEvent::InUse(in_use) => eprintln!("  in use: {in_use:?}"),
            TransportEvent::Notice(notice) => eprintln!("  notice: {notice}"),
            TransportEvent::ControlText(text) => {
                let config = text.strip_prefix("DISPLAY_CONFIG_UPDATE,");
                if let Some(displays) = config.and_then(displays_of) {
                    self.displays = displays;
                }
                if let Some(host) = config.and_then(host_displays) {
                    self.host = host;
                }
                if let Some(room) = text.strip_prefix("WEBCAM_BITRATE ") {
                    self.room = room.parse().expect("a bitrate");
                    eprintln!("  room for {room}");
                }
                let message = serde_json::from_str::<serde_json::Value>(&text);
                if let Ok(message) = message
                    && message["type"] == "print_document"
                {
                    let name = message["name"].as_str().expect("a name");
                    seen.printed.push(name.to_owned());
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
        // The server's sound begins a little after its picture, and one or two of the connection before
        // may still come.
        self.seen.sounds = 0;
        let sound = self.until(5 * S, |w| w.seen.sounds > 10).await;
        assert!(sound.is_some(), "{word}: no sound");
        eprintln!("  {word}: sound after {sound:?}");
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
        let came = self.until(LATE, |w| w.seen.copied == theirs).await;
        eprintln!("  {word}: copied there after {came:?}");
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
            self.until(Duration::from_millis(10), |_| false).await;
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

/// Puts `content` on the session's clipboard as `kind`.
fn copy_as(kind: &str, content: &[u8]) {
    use std::io::Write as _;
    let mut command = Command::new("xclip");
    command.args(["-selection", "clipboard", "-t", kind, "-i"]);
    command.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut xclip = command.stderr(Stdio::null()).spawn().expect("xclip");
    let mut input = xclip.stdin.take().expect("its input");
    input.write_all(content).expect("written");
    drop(input);
    assert!(xclip.wait().expect("xclip").success());
}

/// What the session's clipboard has as `kind`.
fn pasted_as(kind: &str) -> Vec<u8> {
    let mut command = Command::new("timeout");
    command.args(["2", "xclip", "-selection", "clipboard", "-o", "-t", kind]);
    let output = command.stderr(Stdio::null()).output().expect("xclip");
    output.stdout
}

/// A picture that packs badly, so that it goes in many parts.
fn noise(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let mut state = seed;
    let pixels: Vec<u8> = (0..width * height * 4)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().expect("a header");
    writer.write_image_data(&pixels).expect("pixels");
    writer.finish().expect("a file");
    file
}

fn outgoing(copy: ClipboardPayload) -> Option<Outgoing> {
    Some(Outgoing { number: 1, copy })
}

/// Pictures and formatted text cross both ways, whole and in parts, and none comes back as an echo; a
/// document in the print spool is announced, and taken once.
async fn copies_and_documents(mut desk: Desk, wire: Wire) {
    let mut client = desk.client().await;
    client.on(wire, S).await;
    client.works(&mut desk, "copies").await;
    let ours = tokio::sync::watch::Sender::new(None);
    let task = tokio::spawn(send_copies(
        Arc::clone(&client.client) as _,
        ours.subscribe(),
        |_, ended| assert_eq!(ended, Ok(())),
    ));

    for (name, picture) in [("small", noise(20, 20, 1)), ("large", noise(900, 700, 2))] {
        client.seen = Seen::default();
        copy_as("image/png", &picture);
        let there = |w: &Watched| {
            let mut copies = w.seen.copies.iter();
            copies.any(|copy| copy.mime == "image/png" && copy.data == picture)
        };
        let took = client.until(15 * S, there).await;
        eprintln!("  {name}, {} bytes: here after {took:?}", picture.len());
        assert!(took.is_some(), "{name}: {:?}", client.seen.copies);
    }
    // More than the server says in one message.
    let long: String = (0..12_000).map(|n| format!("{n:05} é\n")).collect();
    assert!(long.len() > 100_000);
    client.seen = Seen::default();
    copy_as("UTF8_STRING", long.as_bytes());
    let took = client.until(LATE, |w| !w.seen.copies.is_empty()).await;
    client.until(S / 2, |_| false).await;
    eprintln!("  a text of {} bytes: here after {took:?}", long.len());
    let [copy] = &client.seen.copies[..] else {
        panic!("{:?}", client.seen.copies);
    };
    assert!(copy.is_text() && copy.data == long.as_bytes(), "{copy:?}");
    let back = long.replace('é', "ü");
    let begun = Instant::now();
    ours.send_replace(outgoing(ClipboardPayload::text(back.clone())));
    while pasted_as("UTF8_STRING") != back.as_bytes() {
        assert!(begun.elapsed() < 10 * S, "the text is not there");
        client.until(S / 10, |_| false).await;
    }
    eprintln!(
        "  a text of {} bytes: there after {:?}",
        back.len(),
        begun.elapsed()
    );

    client.seen = Seen::default();
    copy_as("text/html", b"<b>theirs</b>");
    let took = client.until(LATE, |w| !w.seen.copies.is_empty()).await;
    assert!(took.is_some(), "no markup came");
    let content = client.seen.copies[0].content().expect("known");
    assert!(
        matches!(&content, ClipboardContent::Formatted { html, .. } if html == "<b>theirs</b>"),
        "{content:?}"
    );

    for (name, picture) in [("small", noise(21, 20, 3)), ("large", noise(900, 701, 4))] {
        client.seen = Seen::default();
        let begun = Instant::now();
        ours.send_replace(outgoing(ClipboardPayload::png(picture.clone())));
        while pasted_as("image/png") != picture {
            assert!(begun.elapsed() < 20 * S, "{name}: not there");
            client.until(S / 10, |_| false).await;
        }
        let took = begun.elapsed();
        eprintln!("  {name}, {} bytes: there after {took:?}", picture.len());
        let seen = client.watch(S).await;
        assert!(seen.copies.is_empty(), "an echo: {:?}", seen.copies);
        assert!(seen.pictures >= 5, "{} pictures", seen.pictures);
    }
    ours.send_replace(outgoing(ClipboardPayload::formatted("<i>ours</i>", "ours")));
    client.until(S, |_| false).await;
    assert_eq!(pasted_as("text/html"), b"<i>ours</i>");
    assert_eq!(pasted(), "ours");

    let document = b"%PDF-1.4\nprinted".repeat(20_000);
    let unfinished = desk.folder.join("bill.part");
    std::fs::write(&unfinished, &document).expect("written");
    let name = "a bill (1).pdf";
    std::fs::rename(&unfinished, desk.spool.join(name)).expect("printed");
    let took = client.until(LATE, |w| w.seen.printed == [name]).await;
    assert!(took.is_some(), "announced: {:?}", client.seen.printed);
    let http = SelkiesHttpClient::new(&desk.config).expect("a client");
    let source = Source::Printed(name);
    let mut download = http.download(source, 1 << 20).await.expect("given");
    let mut taken = Vec::new();
    while let Some(part) = download.next().await.expect("whole") {
        taken.extend_from_slice(&part);
    }
    assert!(taken == document, "another document");
    let again = http.download(source, 1 << 20).await;
    let again = again.expect_err("taken before");
    assert!(matches!(again, ClientCoreError::NotFound(_)), "{again}");
    task.abort();
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn copies_and_documents_websocket() {
    copies_and_documents(Desk::new("websockets").await, Wire::WebSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn copies_and_documents_webtransport() {
    copies_and_documents(Desk::new("webtransport").await, Wire::WebTransport).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn copies_and_documents_webrtc() {
    copies_and_documents(Desk::of_webrtc(&[]).await, Wire::WebRtc).await;
}

/// A server with something to see, to hear, and to type into.
struct Desk {
    network: Arc<Network>,
    config: ClientConfig,
    folder: PathBuf,
    typed: PathBuf,
    /// Where the server looks for printed documents.
    spool: PathBuf,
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
        let spool = folder.join("print");
        std::fs::create_dir_all(&spool).unwrap();
        let spool_arg = format!("--print-spool-path={}", spool.display());
        let mut args = vec![
            "--addr=127.0.0.1",
            &port_arg,
            &mode_arg,
            &spool_arg,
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
            spool,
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
/// How long a word of the server's may take to be seen. The test decodes the pictures where it reads what
/// comes, so on a busy machine a word waits behind up to a thousand of them and of the sounds.
const LATE: Duration = Duration::from_secs(20);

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

    // The user's own choice, which leaves the server and everybody else where they are. What the new
    // connection has room for is found out anew.
    client.room = 1;
    client
        .client
        .choose(TransportChoice::WebSockets)
        .await
        .unwrap();
    client.on(Wire::WebSocket, 5 * S).await;
    client.works(&mut desk, "chosen").await;
    assert_eq!(client.room, START_BITRATE);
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

/// A device that takes 10 ms of the sound at a time, and what it heard of the tone.
struct Device {
    heard: Arc<Mutex<Vec<(f32, usize)>>>,
    on: Arc<AtomicBool>,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.on.store(false, Ordering::Relaxed);
    }
}

impl Device {
    fn to(sound: Ear) -> Device {
        let device = Device {
            heard: Arc::default(),
            on: Arc::new(AtomicBool::new(true)),
        };
        let (heard, on) = (Arc::clone(&device.heard), Arc::clone(&device.on));
        std::thread::spawn(move || {
            let begun = Instant::now();
            for piece in 1u32.. {
                if !on.load(Ordering::Relaxed) {
                    return;
                }
                let mut out = [0.0f32; 480 * 2];
                sound.play(|player| player.map(|player| player.pull(&mut out)));
                let power: f32 = out
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|frame| frame[0] * frame[0])
                    .sum();
                let held = sound.stats().held;
                heard.lock().unwrap().push(((power / 480.0).sqrt(), held));
                let next = begun + piece * Duration::from_millis(10);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        device
    }

    /// The milliseconds in which less than half of the tone was heard since the last look, and how
    /// many waited to be played in the last second.
    fn told(&self, what: &str) -> (usize, usize) {
        let heard = std::mem::take(&mut *self.heard.lock().unwrap());
        // The tone's own level is 9000 of 32768 at its peak.
        let weak = heard.iter().filter(|(level, _)| *level < 0.097).count() * 10;
        let last = &heard[heard.len().saturating_sub(100)..];
        let waits = last.iter().map(|(_, held)| held).sum::<usize>() / last.len().max(1);
        eprintln!(
            "  {what}: {weak} ms weak of {}, {waits} ms wait",
            heard.len() * 10
        );
        (weak, waits)
    }
}

/// The tone goes on without a hole, over a path that loses packets too, and a path that stood still
/// for two seconds leaves no delay behind.
async fn sounds_whole(mode: &str) {
    let desk = match mode {
        "webrtc" => Desk::of_webrtc(&[]).await,
        mode => Desk::new(mode).await,
    };
    let mut client = desk.client().await;
    let device = Device::to(client.sound.clone());
    client.watch(3 * S).await;
    device.told("begun");
    client.watch(8 * S).await;
    let (weak, waits) = device.told("clean");
    assert!(weak <= 160 && waits <= 50, "clean");

    desk.network.loses.store(10, Ordering::Relaxed);
    client.watch(8 * S).await;
    let (weak, waits) = device.told("1 % lost");
    assert!(weak <= 240 && waits <= 80, "1 % lost");
    desk.network.loses.store(0, Ordering::Relaxed);

    desk.network.tcp_held.store(true, Ordering::Relaxed);
    desk.network.udp_gone.store(true, Ordering::Relaxed);
    client.watch(2 * S).await;
    desk.network.tcp_held.store(false, Ordering::Relaxed);
    desk.network.udp_gone.store(false, Ordering::Relaxed);
    client.watch(3 * S).await;
    device.told("two seconds of nothing");
    client.watch(6 * S).await;
    let (weak, waits) = device.told("after them");
    assert!(weak <= 160 && waits <= 80, "after them");
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn sounds_whole_websocket() {
    sounds_whole("websockets").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn sounds_whole_webtransport() {
    sounds_whole("webtransport").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn sounds_whole_webrtc() {
    sounds_whole("webrtc").await;
}

/// A network without a path for WebRTC is said with the way out, which the client then takes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_network_that_carries_no_webrtc_is_left_for_the_websocket() {
    let mut desk = Desk::of_webrtc(&["--enable-dual-mode=true"]).await;
    desk.network.udp_gone.store(true, Ordering::Relaxed);
    let begun = Instant::now();
    let first = Carrier::connect(desk.config.clone()).await;
    let Err(ClientCoreError::Blocked { leave: true }) = first else {
        panic!("not said: {:?}", first.err());
    };
    eprintln!("  said after {:?}", begun.elapsed());
    desk.config.leave_webrtc = true;
    let mut client = desk.client().await;
    client.on(Wire::WebSocket, S).await;
    client.works(&mut desk, "left").await;
    client.client.close().await.unwrap();
}

/// A link with a token behind its `#` opens a session in secure mode, that of a viewer to look on
/// alone, and one the server does not know opens none.
async fn a_link_with_a_token(mode: &str, wire: Wire) {
    use std::os::unix::fs::PermissionsExt as _;
    let table = std::env::temp_dir().join(format!("live-tokens-{mode}-{}", std::process::id()));
    let tokens = r#"{"drives+it": {"role": "controller"}, "looks-on": {"role": "viewer"}}"#;
    std::fs::write(&table, tokens).unwrap();
    std::fs::set_permissions(&table, std::fs::Permissions::from_mode(0o600)).unwrap();
    let file = format!("--tokens-file={}", table.display());
    let settings = ["--master-token=nobody-has-it", &file];
    let mut desk = match wire {
        Wire::WebRtc => Desk::of_webrtc(&settings).await,
        _ => Desk::with(mode, &settings).await,
    };
    let server = desk.config.endpoint.clone();
    let link = |part: &str| format!("{}/{part}", server.trim_end_matches('/'));

    desk.config.endpoint = link("#token=not-there");
    // Over WebRTC the server lets nobody in, and it closes a WebSocket as soon as that stands.
    if let Ok(refused) = Carrier::connect(desk.config.clone()).await {
        let over = async {
            loop {
                match refused.recv_event().await.expect("it says that it failed") {
                    TransportEvent::ConnectionChanged(ConnectionStatus::Failed) => return,
                    TransportEvent::VideoFrame(_) => panic!("a picture"),
                    _ => {}
                }
            }
        };
        let over = tokio::time::timeout(10 * S, over).await;
        over.expect("it is not tried for ever");
    }

    desk.config.endpoint = link("#token=drives%2Bit");
    let mut client = desk.client().await;
    client.on(wire, S).await;
    client.works(&mut desk, "link").await;

    desk.config.endpoint = link("#shared&token=looks-on");
    let mut viewer = desk.client().await;
    let seen = viewer.watch(3 * S).await;
    assert!(seen.pictures >= 10, "{} pictures", seen.pictures);
    viewer.types("nobody").await;
    viewer.watch(S).await;
    assert_eq!(std::fs::read_to_string(&desk.typed).unwrap(), desk.words);
    // A proxy writes the first line of a request to its log.
    for sent in desk.network.sent.lock().unwrap().iter() {
        let line = sent.split(|byte| *byte == b'\n').next().unwrap_or_default();
        let line = String::from_utf8_lossy(line);
        assert!(
            !["there", "drives", "looks"]
                .iter()
                .any(|part| line.contains(part)),
            "{line}"
        );
    }
    viewer.client.close().await.unwrap();
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_link_with_a_token_websocket() {
    a_link_with_a_token("websockets", Wire::WebSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_link_with_a_token_webtransport() {
    a_link_with_a_token("webtransport", Wire::WebTransport).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_link_with_a_token_webrtc() {
    a_link_with_a_token("webrtc", Wire::WebRtc).await;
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

/// Opens a display beside the first, and tells the sizes of its pictures.
fn open_beside(config: ClientConfig) -> (RemoteDisplay, std::sync::mpsc::Receiver<(u32, u32)>) {
    let (tells, sizes) = std::sync::mpsc::channel();
    let show = move |picture: DecodedFrame| {
        picture.pixels();
        let _ = tells.send((picture.width, picture.height));
    };
    let runtime = tokio::runtime::Handle::current();
    (RemoteDisplay::open(&runtime, config, show, || {}), sizes)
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
    // The sound server takes a while to feed a new recorder.
    let sound = first.until(5 * S, |w| w.seen.sounds > 0).await;
    assert!(sound.is_some(), "no sound");
    let mut config = desk.config.clone();
    "display2".clone_into(&mut config.display_id);
    config.display_position = Some(DisplayPosition::Right);
    (config.initial_width, config.initial_height) = (640, 480);
    let mut words = String::new();
    for word in ["beside", "besideagain"] {
        let (mut second, sizes) = open_beside(config.clone());
        let begun = Instant::now();
        let (mut pictures, mut sized) = (0, None);
        first.seen = Seen::default();
        while begun.elapsed() < 4 * S {
            first.until(Duration::from_millis(10), |_| false).await;
            for size in sizes.try_iter() {
                pictures += 1;
                if size == (640, 480) {
                    sized.get_or_insert_with(|| begun.elapsed());
                }
            }
            while let Some(event) = second.try_next() {
                match event {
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
        // Over WebRTC the client sends the last of what moves within a few milliseconds.
        second.say(mouse_absolute(180, 90, 0, 0));
        first.until(Duration::from_millis(60), |_| false).await;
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
    let mut mine = Some(open_beside(config.clone()));
    let mut theirs = None;
    let (mut shown, mut why) = ([false; 2], None);
    let begun = Instant::now();
    while begun.elapsed() < 8 * S && !(shown[1] && (why.is_some() || wire == Wire::WebRtc)) {
        first.until(Duration::from_millis(10), |_| false).await;
        if shown[0] && theirs.is_none() && begun.elapsed() > 2 * S {
            theirs = Some(open_beside(config.clone()));
        }
        for (at, display) in [&mut mine, &mut theirs].into_iter().enumerate() {
            let Some((display, sizes)) = display else {
                continue;
            };
            shown[at] |= sizes.try_iter().count() > 0;
            while let Some(event) = display.try_next() {
                match event {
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

/// A user's pick of an encoder reaches the encoder, from the display's owner and from who sits beside
/// it; the verb of the frame rate a client sees changes nothing.
async fn changes_its_encoder(desk: &Desk) {
    let mut first = desk.client().await;
    let is = |codec| move |w: &Watched| w.seen.codec == Some(codec);
    let pick = |encoder: &str| {
        let pick = serde_json::json!({ "encoder": encoder, "picked": ["encoder"] });
        pick.as_object().expect("an object").clone()
    };
    assert!(is(VideoCodec::H264)(&first), "{:?}", first.seen.codec);
    first.say("_f,vp8enc".to_owned()).await;
    let changed = first.until(S, is(VideoCodec::Vp8)).await;
    assert_eq!(changed, None, "the verb of a frame rate");

    first.client.send_settings(pick("vp8enc")).await.unwrap();
    let took = first.until(5 * S, is(VideoCodec::Vp8)).await;
    eprintln!("  VP8 after {:?}", took.expect("VP8"));

    let mut second = Watched::connect(desk.config.clone()).await;
    second.until(S, |w| w.seen.codec.is_some()).await;
    second.client.send_settings(pick("h264enc")).await.unwrap();
    let took = first.until(5 * S, is(VideoCodec::H264)).await;
    eprintln!("  H.264 again after {:?}", took.expect("H.264"));
    second.client.close().await.unwrap();
    first.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn another_encoder_websocket() {
    changes_its_encoder(&Desk::new("websockets").await).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn another_encoder_webtransport() {
    changes_its_encoder(&Desk::new("webtransport").await).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn another_encoder_webrtc() {
    changes_its_encoder(&Desk::of_webrtc(&[]).await).await;
}

/// Somebody else has the server change its mode, in every direction three times: a picture comes over
/// the next transport within a second of the server's having taken the change.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn after_the_servers_mode() {
    let desk = Desk::of_webrtc(&[]).await;
    let mut client = desk.client().await;
    let http = Arc::new(SelkiesHttpClient::new(&desk.config).expect("a client"));
    let modes = [
        ("websockets", Wire::WebSocket),
        ("webtransport", Wire::WebTransport),
        ("webrtc", Wire::WebRtc),
        ("webtransport", Wire::WebTransport),
        ("websockets", Wire::WebSocket),
        ("webrtc", Wire::WebRtc),
    ];
    let mut slow = Vec::new();
    for round in 1..=3 {
        for (mode, wire) in modes {
            let from = client.client.wire();
            // Longer than the server refuses one that comes back.
            client.until(S, |_| false).await;
            client.seen = Seen::default();
            let asked = Instant::now();
            let switching = Arc::clone(&http);
            let switching = tokio::spawn(async move {
                switching.switch_mode(mode).await.expect("switched");
                Instant::now()
            });
            client.on(wire, 15 * S).await;
            let on = Instant::now();
            client.seen.pictures = 0;
            let came = client.until(5 * S, |w| w.seen.pictures > 0).await;
            came.expect("a picture");
            let taken = switching.await.unwrap();
            let after = taken.elapsed();
            eprintln!(
                "  {round}: {from:?} to {wire:?}: taken after {:?}, there {:?} later, a picture {after:?} later",
                taken - asked,
                on.saturating_duration_since(taken)
            );
            if after >= S {
                slow.push((round, from, wire, after));
            }
        }
    }
    assert!(slow.is_empty(), "{slow:?}");
    client.client.close().await.unwrap();
}

/// A drag begins on the primary, goes over its edge, and ends on the display beside it, all of it on
/// the connection it began on, to a window that lies on both; and the other way round.
async fn drags_across(desk: &Desk) {
    let mouse = desk.folder.join("mouse");
    let _ = std::fs::remove_file(&mouse);
    let into = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006h'; exec cat > '{}'",
        mouse.display()
    );
    let mut first = desk.client().await;
    let mut config = desk.config.clone();
    "display2".clone_into(&mut config.display_id);
    config.display_position = Some(DisplayPosition::Right);
    (config.initial_width, config.initial_height) = (640, 480);
    let (second, _sizes) = open_beside(config);
    let beside = |w: &Watched| w.host.places.get("display2").is_some_and(|p| p.x == 800);
    let there = first.until(8 * S, beside).await;
    there.expect("the second display, right of the first");
    let window = ["-geometry", "80x10+560+200", "-e", "sh", "-c", &into];
    let _window = run("xterm", &window);
    first.until(2 * S, |_| false).await;

    let said = || std::fs::read_to_string(&mouse).unwrap_or_default();
    // Each report is the button, the column, the row, and an m where it is released.
    let reports = |from: usize| -> Vec<(u32, i32, bool)> {
        let said = said();
        let reports = said[from..].split('\x1b').filter_map(|one| {
            let up = one.ends_with('m');
            let mut parts = one
                .strip_prefix("[<")?
                .trim_end_matches(['m', 'M'])
                .split(';');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, up))
        });
        reports.collect()
    };
    for back in [false, true] {
        let from = said().len();
        let way: [i32; 5] = [700, 780, 810, 900, 950];
        let mut way = way.map(|x| if back { x - 800 } else { x });
        if back {
            way.reverse();
        }
        for (nth, x) in way.into_iter().enumerate() {
            let buttons = u32::from(nth + 1 < way.len());
            let mut verbs = vec![mouse_absolute(x, 260, buttons, 0)];
            if nth == 0 {
                verbs.insert(0, mouse_absolute(x, 260, 0, 0));
            }
            for verb in verbs {
                if back {
                    second.say(verb);
                } else {
                    first.say(verb).await;
                }
            }
            first.until(Duration::from_millis(80), |_| false).await;
        }
        let ended = |_: &Watched| reports(from).last().is_some_and(|(_, _, up)| *up);
        first.until(3 * S, ended).await;
        let seen = reports(from);
        eprintln!("  {}: {seen:?}", if back { "back" } else { "over" });
        let (Some((0, began, false)), Some((0, ended, true))) = (seen.first(), seen.last()) else {
            panic!("no press and release: {seen:?}");
        };
        // 250 pixels are 41 columns of six.
        let columns = if back { began - ended } else { ended - began };
        assert!((40..=43).contains(&columns), "{columns} columns");
        let moved = seen.iter().filter(|(button, ..)| *button == 32).count();
        assert!(moved >= 3, "movement in between");
        assert_eq!(seen.iter().filter(|(_, _, up)| *up).count(), 1);
    }
    drop(second);
    first.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_drag_across_websocket() {
    drags_across(&Desk::new("websockets").await).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_drag_across_webtransport() {
    drags_across(&Desk::new("webtransport").await).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_drag_across_webrtc() {
    drags_across(&Desk::of_webrtc(&[]).await).await;
}

/// What a camera hands over: 1280x720 with a coarse grain that is another in every picture, which
/// takes all the bits an encoder is given.
fn grain(phase: u32) -> Vec<u8> {
    let (w, h) = (1280, 720);
    let mut samples = vec![128; w * h * 3 / 2];
    for (at, y) in samples[..w * h].iter_mut().enumerate() {
        let block = (at / w / 8 * 160 + at % w / 8) as u32;
        let mixed = (block ^ phase.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x85EB_CA6B);
        *y = 64 + (mixed >> 25) as u8;
    }
    samples
}

/// A camera on a thread of its own, as the client has it, until it is dropped.
struct Filming {
    frames: UnboundedReceiver<Coded>,
    bitrate: Arc<AtomicU32>,
}

impl Filming {
    fn new(bitrate: u32) -> Self {
        let bitrate = Arc::new(AtomicU32::new(bitrate));
        let (tx, frames) = unbounded_channel();
        let within = Arc::clone(&bitrate);
        let pictures: Vec<Vec<u8>> = (0..10).map(grain).collect();
        std::thread::spawn(move || {
            let mut encoder =
                CameraEncoder::new(within.load(Ordering::Relaxed), 30.0).expect("an encoder");
            let mut next = Instant::now();
            for data in pictures.iter().cycle() {
                encoder
                    .set_bitrate(within.load(Ordering::Relaxed))
                    .expect("taken");
                let picture = RawPicture {
                    format: RawFormat::I420,
                    width: 1280,
                    height: 720,
                    stride: 1280,
                    matrix: Matrix::Bt601,
                    full_range: false,
                    data,
                };
                let coded = encoder.encode(&picture, false).expect("encoded");
                if coded.is_some_and(|coded| tx.send(coded).is_err()) {
                    return;
                }
                next = (next + S / 30).max(Instant::now());
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        Self { frames, bitrate }
    }
}

async fn filmed(camera: &mut Option<Filming>) -> Coded {
    match camera {
        Some(camera) => camera.frames.recv().await.expect("a frame"),
        None => std::future::pending().await,
    }
}

impl Watched {
    /// What a camera is sent at: what there is room for, or all of it where the environment says so,
    /// to see what that does.
    fn camera_bitrate(&self) -> u32 {
        if std::env::var_os("SELKIES_TEST_WHOLE_CAMERA").is_some() {
            DEFAULT_BITRATE
        } else {
            self.room.min(DEFAULT_BITRATE)
        }
    }

    /// Types a line every so often for `time`, beside the pictures of a camera where there is one.
    /// Returns how long the lines took to arrive, the shortest first.
    async fn types_beside(
        &mut self,
        desk: &mut Desk,
        time: Duration,
        mut camera: Option<Filming>,
        what: &str,
    ) -> Vec<Duration> {
        self.seen = Seen::default();
        let (mut took, mut sent) = (Vec::new(), 0);
        let begun = Instant::now();
        let mut look = tokio::time::interval(Duration::from_millis(2));
        let mut typed: Option<Instant> = None;
        while begun.elapsed() < time {
            tokio::select! {
                coded = filmed(&mut camera) => {
                    let (codec, flags) = coded.head();
                    sent += coded.data.len();
                    let frame = self.client.send_webcam_frame(codec, flags, coded.data.into());
                    frame.await.expect("sent");
                }
                event = self.client.recv_event() => match event.expect("a session") {
                    // Not decoded: that takes longer here than there is time beside the camera.
                    TransportEvent::VideoFrame(frame) => {
                        self.seen.pictures += 1;
                        let gap = self.seen.last.replace(Instant::now());
                        let gap = gap.map_or(Duration::ZERO, |last| last.elapsed());
                        self.seen.gap = self.seen.gap.max(gap);
                        let _ = self.client.send_frame_ack(frame.frame_id, 5.0).await;
                    }
                    event => self.take(event).await,
                },
                _ = look.tick() => {}
            }
            if let Some(camera) = &camera {
                camera
                    .bitrate
                    .store(self.camera_bitrate(), Ordering::Relaxed);
            }
            let there = std::fs::metadata(&desk.typed).map_or(0, |of| of.len());
            if there >= desk.words.len() as u64 {
                took.extend(typed.take().map(|at| at.elapsed()));
            }
            // Each some time after the last, and no two at once.
            let due = S / 4 * (took.len() as u32 + 1);
            if typed.is_none() && begun.elapsed() >= due {
                desk.words.push_str("x\n");
                self.types("x\n").await;
                typed = Some(Instant::now());
            }
        }
        took.extend(typed.map(|at| at.elapsed()));
        took.sort();
        eprintln!(
            "  {what}: {} lines, half within {:?}, the slowest {:?}; {} pictures, longest gap {:?}; {} kbit/s of the camera",
            took.len(),
            took[took.len() / 2],
            took[took.len() - 1],
            self.seen.pictures,
            self.seen.gap,
            sent as u128 * 8 / begun.elapsed().as_millis()
        );
        took
    }
}

/// A camera on an uplink with less room than it would take: what is typed goes on arriving at once,
/// and on one with enough the camera is given all it may have.
async fn a_camera_on_a_narrow_uplink(mut desk: Desk, wire: Wire) {
    let mut client = desk.client().await;
    client.on(wire, S).await;
    client.works(&mut desk, "wide").await;
    client
        .types_beside(&mut desk, 3 * S, None, "wide, alone")
        .await;
    let camera = Some(Filming::new(client.camera_bitrate()));
    client
        .types_beside(&mut desk, 12 * S, camera, "wide, a camera")
        .await;
    let given = client.camera_bitrate();
    desk.network.narrow.store(1_500_000, Ordering::Relaxed);
    client
        .types_beside(&mut desk, 3 * S, None, "narrow, alone")
        .await;
    let camera = Some(Filming::new(client.camera_bitrate()));
    client
        .types_beside(&mut desk, 10 * S, camera, "narrow, a camera")
        .await;
    let camera = Some(Filming::new(client.camera_bitrate()));
    let took = client
        .types_beside(&mut desk, 10 * S, camera, "narrow, later")
        .await;
    let half = took[took.len() / 2];
    // One frame of the camera takes some 70 ms of such a link, and what is typed behind it waits.
    assert!(
        half < S * 3 / 20,
        "what is typed waits for the camera: {half:?}"
    );
    assert_eq!(given, DEFAULT_BITRATE, "a wide link");
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_camera_on_a_narrow_uplink_websocket() {
    a_camera_on_a_narrow_uplink(Desk::new("websockets").await, Wire::WebSocket).await;
}

/// An uplink with all the room there is that loses a packet now and then, whose camera stays whole.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_camera_on_a_lossy_uplink_websocket() {
    let mut desk = Desk::new("websockets").await;
    let mut client = desk.client().await;
    client.on(Wire::WebSocket, S).await;
    client.works(&mut desk, "wide").await;
    desk.network.stalls.store(10, Ordering::Relaxed);
    let camera = Some(Filming::new(client.camera_bitrate()));
    client
        .types_beside(&mut desk, 15 * S, camera, "lossy, a camera")
        .await;
    let camera = Some(Filming::new(client.camera_bitrate()));
    client
        .types_beside(&mut desk, 20 * S, camera, "lossy, later")
        .await;
    assert_eq!(client.camera_bitrate(), DEFAULT_BITRATE);
    client.client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_camera_on_a_narrow_uplink_webtransport() {
    a_camera_on_a_narrow_uplink(Desk::new("webtransport").await, Wire::WebTransport).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server, an X server and a sound server"]
async fn a_camera_on_a_narrow_uplink_webrtc() {
    a_camera_on_a_narrow_uplink(Desk::of_webrtc(&[]).await, Wire::WebRtc).await;
}
