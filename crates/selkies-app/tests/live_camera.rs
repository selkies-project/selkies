/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The camera of this device in the session of a server, over each transport: a picture that leaves
//! a V4L2 device here is read from the camera the server gives its programs, with its colors and its
//! sides where they were.
//!
//! No machine of ours has a camera, so the V4L2 interposer of the repository
//! (`addons/v4l2-interposer`) shows one twice. This test runs under it with a camera of its own,
//! which the `virtual_camera` example of pixelflux feeds with a picture; and `ffmpeg`, under it too,
//! reads the server's. The two are told apart by the folder of their socket. `DISPLAY` is an X server
//! nobody uses.
//!
//! ```text
//! mkdir /tmp/camera && SELKIES_WEBCAM_SOCKET_PATH=/tmp/camera \
//!   SELKIES_TEST_SERVER=target/debug/selkies \
//!   SELKIES_TEST_CAMERA=target/debug/examples/virtual_camera \
//!   LD_PRELOAD=$PWD/addons/v4l2-interposer/selkies_v4l2_interposer.so \
//!   target/debug/deps/live_camera-... --ignored --nocapture --test-threads=1
//! ```
#![cfg(target_os = "linux")]

use std::io::{BufRead as _, Read as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use selkies_app::front::{FrontController, FrontMode};
use selkies_app::vault::ClientVault;
use selkies_client_core::{ClientConfig, Wire};
use selkies_ui::contract::{ClientCapabilities, ConnectionStatus, UiCommand};
use selkies_ui::input::ViewportPreset;
use serde_json::json;

const S: Duration = Duration::from_secs(1);
/// The name of a camera's socket.
const SOCKET: &str = "selkies_webcam0.sock";
/// The size of the picture as it is looked at here.
const W: usize = 64;
const H: usize = 36;
/// The quarters of the picture: above red and green, below blue and yellow.
const QUARTERS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];

/// A program that ends with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

/// Runs a program without the interposer, and counts the lines it writes.
fn run(command: &mut Command, tag: &'static str) -> (Running, Arc<AtomicU64>) {
    command.env_remove("LD_PRELOAD").stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = command.spawn().unwrap_or_else(|e| panic!("{tag}: {e}"));
    let (out, lines) = (child.stdout.take().expect("its output"), Arc::default());
    let count: Arc<AtomicU64> = Arc::clone(&lines);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            eprintln!("[{tag}] {line}");
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    (Running(child), lines)
}

/// Draws the quarters, with a middle of the shade that is named.
fn picture(folder: &Path, middle: &str) -> PathBuf {
    let path = folder.join(format!("{middle}.jpg"));
    let boxes = "drawbox=0:0:640:360:0xff0000:fill,drawbox=640:0:640:360:0x00ff00:fill,\
        drawbox=0:360:640:360:0x0000ff:fill,drawbox=640:360:640:360:0xffff00:fill";
    let drawn = format!("{boxes},drawbox=480:270:320:180:{middle}:fill,format=yuvj420p");
    let mut command = Command::new("ffmpeg");
    command.env_remove("LD_PRELOAD");
    command.args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"]);
    command.arg("color=black:s=1280x720,format=rgb24");
    command.args(["-vf", &drawn, "-frames:v", "1", "-q:v", "2"]);
    let done = command.arg(&path).status().expect("ffmpeg");
    assert!(done.success(), "{middle} is drawn");
    path
}

/// A program of the server's session that reads its camera, and the last picture it was given.
struct Reader {
    _running: Running,
    last: Arc<Mutex<Option<Vec<u8>>>>,
}

impl Reader {
    /// Begins once the server has its camera, whose `socket` folder this is.
    fn new(client: &mut Client, socket: &Path) -> Self {
        let there = client.until(15 * S, |_| socket.join(SOCKET).exists());
        assert!(there, "the server has a camera");
        let mut command = Command::new("ffmpeg");
        command.env("SELKIES_WEBCAM_SOCKET_PATH", socket);
        command.args(["-loglevel", "error", "-f", "v4l2", "-i", "/dev/video0"]);
        command.args(["-vf", &format!("scale={W}:{H}:flags=neighbor")]);
        command.args(["-pix_fmt", "rgb24", "-f", "rawvideo", "-"]);
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = command.spawn().expect("ffmpeg");
        let mut out = child.stdout.take().expect("its output");
        let last = Arc::new(Mutex::new(None));
        let into = Arc::clone(&last);
        std::thread::spawn(move || {
            let mut picture = vec![0; W * H * 3];
            while out.read_exact(&mut picture).is_ok() {
                *into.lock().unwrap() = Some(picture.clone());
            }
        });
        Self {
            _running: Running(child),
            last,
        }
    }

    /// The colors amid the quarters and in the middle of the last picture.
    fn colors(&self) -> Option<([[u8; 3]; 4], [u8; 3])> {
        let last = self.last.lock().unwrap();
        let of = |x: usize, y: usize| {
            let at = (y * W + x) * 3;
            last.as_ref().map(|p| [p[at], p[at + 1], p[at + 2]])
        };
        let (l, r, t, b) = (W / 8, W * 7 / 8, H / 8, H * 7 / 8);
        let quarters = [of(l, t)?, of(r, t)?, of(l, b)?, of(r, b)?];
        Some((quarters, of(W / 2, H / 2)?))
    }
}

fn is_near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 24)
}

/// The client without its window, whose user is this test.
struct Client(FrontController);

impl Client {
    /// Goes on until `done`, or for as long as `most`.
    fn until(&mut self, most: Duration, mut done: impl FnMut(&FrontController) -> bool) -> bool {
        let begun = Instant::now();
        while !done(&self.0) {
            if begun.elapsed() > most {
                return false;
            }
            self.0.poll_session_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Takes what the notice offers that asks for the camera.
    fn allow(&mut self) {
        let mut toasts = self.0.ui.state.toasts.iter();
        let asks = toasts.find(|toast| toast.message.contains("asks for a camera"));
        let offer = asks.and_then(|toast| toast.offer.clone());
        let (_, command) = offer.expect("the question");
        self.0.execute_ui_command(command);
    }

    fn turn(&mut self, on: bool) {
        let (key, value) = ("webcam_enabled".to_owned(), json!(on));
        self.0
            .execute_ui_command(UiCommand::SetSetting { key, value });
    }
}

fn is_on(front: &FrontController) -> bool {
    front.ui.state.on("webcam_enabled")
}

/// Waits until the reader has seen the picture with both of its middles.
fn seen(client: &mut Client, reader: &Reader, what: &str) {
    let begun = Instant::now();
    let (mut dark, mut light) = (false, false);
    let arrived = client.until(15 * S, |_| {
        if let Some((quarters, middle)) = reader.colors()
            && (0..4).all(|at| is_near(quarters[at], QUARTERS[at]))
        {
            dark |= is_near(middle, [0; 3]);
            light |= is_near(middle, [255; 3]);
        }
        dark && light
    });
    let took = begun.elapsed();
    assert!(arrived, "{what}: the last is {:?}", reader.colors());
    eprintln!("== {what} after {took:?}: {:?}", reader.colors());
}

/// A server at `at`, whose own camera has its socket in `theirs`.
fn serve(at: SocketAddr, mode: &str, theirs: &Path) -> Running {
    let mut server = Command::new(env("SELKIES_TEST_SERVER"));
    server.args(["--addr=127.0.0.1", "--enable-basic-auth=false"]);
    server.args([format!("--port={}", at.port()), format!("--mode={mode}")]);
    server.args(["--webcam-enabled=true", "--webcam-on-start=demand"]);
    server.args(["--webcam-width=640", "--webcam-height=360"]);
    server.arg("--webcam-device=false");
    server.arg(format!("--webcam-socket-path={}", theirs.display()));
    let (server, _) = run(&mut server, "server");
    let up = (0..200).any(|_| {
        std::thread::sleep(S / 20);
        std::net::TcpStream::connect(at).is_ok()
    });
    assert!(up, "the server is up");
    server
}

/// Logs what the client says of its camera and its connections.
fn log_to_stderr() {
    struct Print(Instant);
    impl log::Log for Print {
        fn enabled(&self, of: &log::Metadata<'_>) -> bool {
            of.target() == "camera" || of.target().starts_with("selkies_client_core")
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                eprintln!("  [{:?}] {}", self.0.elapsed(), record.args());
            }
        }
        fn flush(&self) {}
    }
    log::set_max_level(log::LevelFilter::Debug);
    // Another test of this run may have set it.
    let _ = log::set_boxed_logger(Box::new(Print(Instant::now())));
}

/// Has the session ask for the camera, gives it, keeps it through a server that goes away and comes
/// back, and takes it back.
fn over(mode: &str, wire: Wire) {
    log_to_stderr();
    let folder = std::env::temp_dir().join(format!("live-camera-{mode}-{}", std::process::id()));
    let theirs = folder.join("theirs");
    std::fs::create_dir_all(&theirs).expect("a folder");
    let mut camera = Command::new(env("SELKIES_TEST_CAMERA"));
    camera.args(["--no-pipewire", "--stats", "--socket"]);
    camera.arg(Path::new(&env("SELKIES_WEBCAM_SOCKET_PATH")).join(SOCKET));
    for middle in ["black", "white"] {
        // Each for long enough that no reader misses it.
        for _ in 0..10 {
            camera.arg("--picture").arg(picture(&folder, middle));
        }
    }
    let (_camera, figures) = run(&mut camera, "camera");

    let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr());
    let at = port.expect("a port");
    let server = serve(at, mode, &theirs);

    let vault = ClientVault::open(folder.join("vault")).expect("a vault");
    let metrics = ViewportPreset::Desktop720p.metrics();
    let front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native());
    let mut client = Client(front.expect("a client"));
    client
        .0
        .connect_direct(ClientConfig::new(format!("http://{at}")));
    let streams = client.until(20 * S, |front| front.mode == FrontMode::Streaming);
    assert!(streams, "a session: {:?}", client.0.mode);
    let carried = |front: &FrontController| {
        let in_use = front.transport_in_use.as_ref();
        in_use.is_some_and(|in_use| in_use.wire == wire)
    };
    assert!(client.until(10 * S, carried), "over {wire:?}");

    // A program of the session opens its camera, and this one's stays closed until its user agrees.
    let mut reader = Reader::new(&mut client, &theirs);
    let asked = |front: &FrontController| {
        let mut toasts = front.ui.state.toasts.iter();
        toasts.any(|toast| toast.message.contains("asks for a camera"))
    };
    assert!(client.until(10 * S, asked), "the session asks");
    client.until(2 * S, |_| false);
    assert!(!is_on(&client.0));
    let begun = figures.load(Ordering::Relaxed);
    assert_eq!(begun, 1, "nobody opened the camera");
    client.allow();
    seen(&mut client, &reader, "the camera's picture");
    let told = |front: &FrontController| {
        let mut toasts = front.ui.state.toasts.iter();
        toasts.any(|toast| {
            toast
                .message
                .starts_with("The session has your camera now: ")
        })
    };
    assert!(told(&client.0), "{:?}", client.0.ui.state.toasts);
    assert!(client.0.has_camera());

    let closed = |client: &mut Client, what: &str| {
        // Its feeder writes a line a second while anybody has the camera open.
        client.until(S * 3 / 2, |_| false);
        let lines = figures.load(Ordering::Relaxed);
        client.until(3 * S, |_| false);
        assert_eq!(figures.load(Ordering::Relaxed), lines, "{what}");
        eprintln!("== the camera is closed: {what}");
    };
    // The program ends, and with it the need; another one is given the camera without a word.
    drop(reader);
    assert!(client.until(15 * S, |front| !is_on(front)), "let go");
    closed(&mut client, "nobody reads it");
    reader = Reader::new(&mut client, &theirs);
    assert!(client.until(10 * S, is_on), "asked again");
    seen(&mut client, &reader, "the picture for the next program");

    // As the badge in the window's bar does.
    client.0.turn_camera(false);
    assert!(!client.0.has_camera());
    closed(&mut client, "turned off by hand, though it is read");
    client.turn(true);
    seen(&mut client, &reader, "the picture turned on by hand");

    let before = figures.load(Ordering::Relaxed);
    drop((server, reader));
    let lost =
        |front: &FrontController| front.ui.state.snapshot.status == ConnectionStatus::Reconnecting;
    assert!(client.until(20 * S, lost), "the server is missed");
    client.until(2 * S, |_| false);
    // Killed, it left this behind.
    let _ = std::fs::remove_file(theirs.join(SOCKET));
    let _server = serve(at, mode, &theirs);
    let back = |front: &FrontController| {
        front.ui.state.snapshot.status == ConnectionStatus::Connected && carried(front)
    };
    assert!(client.until(20 * S, back), "it is found again");
    reader = Reader::new(&mut client, &theirs);
    seen(
        &mut client,
        &reader,
        "the picture for the server that is back",
    );
    assert!(
        figures.load(Ordering::Relaxed) >= before + 2,
        "the camera stayed open meanwhile"
    );
    assert!(carried(&client.0), "still over {wire:?}");

    client.0.disconnect();
    closed(&mut client, "disconnected");
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
#[ignore = "needs a server, an X server, the interposer and ffmpeg"]
fn over_the_websocket() {
    over("websockets", Wire::WebSocket);
}

#[test]
#[ignore = "needs a server, an X server, the interposer and ffmpeg"]
fn over_webtransport() {
    over("webtransport", Wire::WebTransport);
}

#[test]
#[ignore = "needs a server, an X server, the interposer and ffmpeg"]
fn over_webrtc() {
    over("webrtc", Wire::WebRtc);
}
