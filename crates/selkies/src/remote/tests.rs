/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session that shows another machine, against a VNC server scripted here from RFC 6143: what
//! each transport's page does reaches that server, and nothing else is asked for.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::Mutex;
use pixelflux::encoders::Codec;
use pixelflux::sink::Frame;
use pixelflux::vnc::{Password, Trouble};
use pixelflux::{CaptureSettings, ScreenCapture};

use super::display::RemoteDisplay;
use super::link::RemoteLink;
use super::{FIRST_UPDATE, LEFT_ALONE, LEFT_LONGEST, LOOK, Machine, ONE_DISPLAY, word};
use crate::clipboard::{Clipboard, CompositorClipboard, Payload, Policy};
use crate::core::PRIMARY_DISPLAY;
use crate::display::capture::{DisplayCapture as CaptureParams, populate_capture_settings};
use crate::http::testing::{parse_settings, rerun_alone};
use crate::input::x11_keyboard::XTestKeyboard;
use crate::input::x11_link::XLink;
use crate::input::{Dispatcher, InputConfig, InputHost, NullSink};
use crate::session_screens::{AppsRunner, ScreenTransport, SessionScreens};
use crate::ws::server::Timings;
use crate::ws::testkit::Rig;
use crate::ws::wiring::{Captures, DispatcherInput, WsInputHost};

/// What a client told the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Said {
    Key(u32, bool),
    /// The same with the key's number.
    Numbered(u32, bool, u32),
    /// The buttons, and where.
    Pointer(u8, u16, u16),
    Text(String),
    Size(u16, u16),
}

/// A VNC server whose screen is black.
pub(crate) struct Peer {
    port: u16,
    said: mpsc::Receiver<Said>,
    /// The connection now open, to write to.
    socket: Arc<Mutex<Option<TcpStream>>>,
}

/// The screen's size, whether a client may change it, and whether the server takes a key's number,
/// as one of a virtual machine does.
#[derive(Clone, Copy)]
struct Screen {
    size: (u16, u16),
    sizable: bool,
    numbers: bool,
}

impl Peer {
    /// Serve a screen of `size` to one client after another.
    pub(crate) fn serve(size: (u16, u16), sizable: bool) -> Peer {
        let (peer, start) = Peer::later(size, sizable);
        start();
        peer
    }

    /// One whose port nobody listens on before the start given back is called.
    fn later(size: (u16, u16), sizable: bool) -> (Peer, impl FnOnce()) {
        let numbers = false;
        Peer::of(Screen {
            size,
            sizable,
            numbers,
        })
    }

    /// A server of `screen`, which listens once the start given back is called.
    fn of(mut screen: Screen) -> (Peer, impl FnOnce()) {
        let bind = |port| TcpListener::bind(("127.0.0.1", port)).expect("a port");
        let port = bind(0).local_addr().unwrap().port();
        let (tx, said) = mpsc::channel();
        let socket: Arc<Mutex<Option<TcpStream>>> = Arc::default();
        let open = socket.clone();
        let start = move || {
            let listener = bind(port);
            std::thread::spawn(move || {
                while let Ok((stream, _)) = listener.accept() {
                    let _ = talk(stream, &open, &mut screen, &tx);
                }
            });
        };
        (Peer { port, said, socket }, start)
    }

    pub(crate) fn url(&self) -> String {
        format!("tcp://127.0.0.1:{}", self.port)
    }

    /// What the client says from now until it has been silent for a while.
    pub(crate) fn hears(&self) -> Vec<Said> {
        let mut heard = Vec::new();
        while let Ok(said) = self.said.recv_timeout(Duration::from_millis(400)) {
            heard.push(said);
        }
        heard
    }

    /// Copy `text` on the machine.
    pub(crate) fn copies(&self, text: &str) {
        let mut message = vec![3, 0, 0, 0];
        message.extend((text.len() as u32).to_be_bytes());
        message.extend(text.as_bytes());
        self.tells(&message);
    }

    /// Move the pointer at the machine itself.
    fn moves_pointer(&self, x: u16, y: u16) {
        let mut update = vec![0, 0, 0, 1];
        update.extend([x, y, 0, 0].map(u16::to_be_bytes).concat());
        update.extend((-232i32).to_be_bytes());
        self.tells(&update);
    }

    fn tells(&self, message: &[u8]) {
        let socket = self.socket.lock();
        socket
            .as_ref()
            .expect("a client")
            .write_all(message)
            .expect("the message goes out");
    }
}

/// One connection, from the greeting to its end.
fn talk(
    mut stream: TcpStream,
    open: &Mutex<Option<TcpStream>>,
    screen: &mut Screen,
    said: &mpsc::Sender<Said>,
) -> std::io::Result<()> {
    fn take<const N: usize>(stream: &mut TcpStream) -> std::io::Result<[u8; N]> {
        let mut bytes = [0; N];
        stream.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn skip(stream: &mut TcpStream, count: usize) -> std::io::Result<Vec<u8>> {
        let mut bytes = vec![0; count];
        stream.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    let pair = |bytes: &[u8]| {
        let at = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        (at(0), at(2))
    };

    stream.write_all(b"RFB 003.008\n")?;
    take::<12>(&mut stream)?;
    stream.write_all(&[1, 1])?; // one security type: none
    take::<1>(&mut stream)?;
    stream.write_all(&[0; 4])?;
    take::<1>(&mut stream)?;
    let (width, height) = screen.size;
    let mut init = [width.to_be_bytes(), height.to_be_bytes()].concat();
    // 32 bits of 24, true color, blue in the lowest byte.
    init.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    init.extend([0, 0, 0, 4]);
    init.extend(b"peer");
    stream.write_all(&init)?;
    *open.lock() = Some(stream.try_clone()?);

    // The size is said as a rectangle of its own: at first, which offers changing it, and as the
    // answer to each change.
    let mut say_size = screen.sizable.then_some(0u16);
    let mut say_numbers = screen.numbers;
    // A framebuffer of another size holds nothing of the last one's.
    let mut blank = false;
    loop {
        match take::<1>(&mut stream)?[0] {
            0 => drop(skip(&mut stream, 19)?),
            2 => {
                let count = usize::from(pair(&[&take::<3>(&mut stream)?[1..], &[0, 0]].concat()).0);
                skip(&mut stream, count * 4)?;
            }
            3 => {
                let whole = take::<9>(&mut stream)?[0] == 0 || blank;
                blank = false;
                let (width, height) = screen.size;
                let mut update = vec![0, 0];
                let told = u16::from(say_size.is_some()) + u16::from(say_numbers);
                update.extend((told + u16::from(whole)).to_be_bytes());
                if update[3] == 0 {
                    continue; // nothing changes on a black screen
                }
                let header = |x: u16, encoding: i32| {
                    let [w, h] = [width, height].map(u16::to_be_bytes);
                    let mut out = [x.to_be_bytes(), [0, 0], w, h].concat();
                    out.extend(encoding.to_be_bytes());
                    out
                };
                if let Some(reason) = say_size.take() {
                    update.extend(header(reason, -308));
                    update.extend([1, 0, 0, 0]);
                    update.extend([0; 8]);
                    update.extend([width.to_be_bytes(), height.to_be_bytes()].concat());
                    update.extend([0; 4]);
                }
                if std::mem::take(&mut say_numbers) {
                    update.extend([0; 8]);
                    update.extend((-258i32).to_be_bytes());
                }
                if whole {
                    update.extend(header(0, 0));
                    update.resize(
                        update.len() + usize::from(width) * usize::from(height) * 4,
                        0,
                    );
                }
                stream.write_all(&update)?;
            }
            4 => {
                let [down, _, _, keysym @ ..] = take::<7>(&mut stream)?;
                let _ = said.send(Said::Key(u32::from_be_bytes(keysym), down != 0));
            }
            5 => {
                let [buttons, at @ ..] = take::<5>(&mut stream)?;
                let (x, y) = pair(&at);
                let _ = said.send(Said::Pointer(buttons, x, y));
            }
            6 => {
                let [_, _, _, len @ ..] = take::<7>(&mut stream)?;
                let text = skip(&mut stream, u32::from_be_bytes(len) as usize)?;
                let text = text.iter().map(|b| char::from(*b)).collect();
                let _ = said.send(Said::Text(text));
            }
            251 => {
                let [_, size @ .., screens, _] = take::<7>(&mut stream)?;
                skip(&mut stream, usize::from(screens) * 16)?;
                screen.size = pair(&size);
                blank = true;
                let _ = said.send(Said::Size(screen.size.0, screen.size.1));
                // The change is said by the server at once, as the reply to this client's asking.
                let (width, height) = screen.size;
                let [w, h] = [width, height].map(u16::to_be_bytes);
                let mut update = vec![0, 0, 0, 1];
                update.extend([[0, 1], [0, 0], w, h].concat());
                update.extend((-308i32).to_be_bytes());
                update.extend([1, 0, 0, 0]);
                update.extend([0; 8]);
                update.extend([w, h].concat());
                update.extend([0; 4]);
                stream.write_all(&update)?;
            }
            255 if screen.numbers => {
                let [_, _, down, about @ ..] = take::<11>(&mut stream)?;
                let [keysym, number] = [0, 4].map(|at| {
                    u32::from_be_bytes([about[at], about[at + 1], about[at + 2], about[at + 3]])
                });
                let _ = said.send(Said::Numbered(keysym, down != 0, number));
            }
            other => panic!("a client says {other} to a server that offered no such thing"),
        }
    }
}

/// The settings of a process that shows the screen of `peer`. The page's sound settings and a
/// Wayland session's are as an image sets them.
pub(crate) fn settings_for(peer: &Peer) {
    settings_at(&peer.url());
}

fn settings_at(url: &str) {
    let settings = parse_settings(
        &[],
        &[
            ("SELKIES_VNC_URL", url),
            ("SELKIES_VNC_PASSWORD", "not to be logged"),
            ("SELKIES_WAYLAND", "true"),
            ("SELKIES_ENCODER", "jpeg"),
        ],
    );
    assert!(!settings.wayland().on, "no compositor is started for it");
    crate::settings::install(settings);
}

/// The machine the settings name.
pub(crate) fn machine() -> Arc<Machine> {
    Machine::from_settings(&crate::settings::settings()).expect("vnc_url names one")
}

/// The input stack of a session that shows `machine`, over the transport `host`.
pub(crate) fn dispatcher(machine: &Arc<Machine>, host: Arc<dyn InputHost>) -> Arc<Dispatcher> {
    Dispatcher::new(
        InputConfig::from_settings().driving(Some(machine.clone())),
        host,
        Arc::new(NullSink),
        Arc::new(NullSink),
        None,
        None,
        Arc::new(AppsRunner::default()),
    )
}

/// Screens of a session with no compositor.
pub(crate) fn screens() -> Arc<SessionScreens> {
    SessionScreens::new(None, false, None)
}

/// Wait until the machine is shown at `size`.
pub(crate) async fn shown(machine: &Arc<Machine>, size: (i32, i32)) {
    for _ in 0..500 {
        if machine.size() == Some(size) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("shown at {:?}, not {size:?}", machine.size());
}

const SHIFT: u32 = 0xffe1;

/// What a page does reaches the machine: `say` hands over one message of the page's.
pub(crate) async fn a_page_drives_the_machine(
    peer: &Peer,
    clipboard: &Arc<Clipboard>,
    mut say: impl AsyncFnMut(&str),
) {
    peer.hears();
    for message in ["kd,97", "ku,97", "kd,65505", "kd,65", "ku,65", "ku,65505"] {
        say(message).await;
    }
    let key = |keysym, down| Said::Key(keysym, down);
    assert_eq!(
        peer.hears(),
        [
            key(97, true),
            key(97, false),
            key(SHIFT, true),
            key(65, true),
            key(65, false),
            key(SHIFT, false),
        ]
    );
    // A move, a press and its release, a step of the wheel toward the user, and a delta.
    for message in [
        "m,30,40,0,0",
        "m,30,40,1,0",
        "m,30,40,0,0",
        "m,30,40,8,1",
        "m2,-5,7,0,0",
    ] {
        say(message).await;
    }
    let at = |buttons, x, y| Said::Pointer(buttons, x, y);
    let mut moves = peer.hears();
    moves.dedup();
    assert_eq!(
        moves,
        [
            at(0, 30, 40),
            at(1, 30, 40),
            at(0, 30, 40),
            at(1 << 4, 30, 40),
            at(0, 30, 40),
            at(0, 25, 47),
        ]
    );
    let secret = Payload::concealed("\u{e9}t\u{e9}");
    assert!(clipboard.write(secret, None).await);
    assert_eq!(peer.hears(), [Said::Text("\u{e9}t\u{e9}".into())]);
}

#[test]
fn only_the_primary_display_shows_the_machine_and_its_password_is_not_said() {
    let settings = parse_settings(
        &[],
        &[
            ("SELKIES_VNC_URL", "ws://host/console?token=abc"),
            ("SELKIES_VNC_PASSWORD", "not to be logged"),
            ("SELKIES_VNC_USERNAME", "ann"),
            ("SELKIES_VNC_CERTIFICATE", "AB:CD"),
            ("SELKIES_VNC_WEAK_LOGIN", "true"),
        ],
    );
    let of = |display: &str| {
        let params = CaptureParams {
            display_id: display.into(),
            is_wayland: false,
            monitor: None,
            scale: 1.0,
            framerate: 60.0,
            display_fps: 0.0,
            encoder: "jpeg".into(),
            use_cpu: true,
            cbr: false,
            bitrate_kbps: 4000.0,
            crf: 25,
            paintover_crf: 18,
            paintover_burst: 5,
            fullcolor: false,
            ten_bit: false,
            streaming: false,
            use_paint_over_quality: true,
            lossless_still: false,
            capture_cursor: true,
            cursor_size_cap_hint: 0,
            cpu_encode_threading: true,
        };
        let mut capture = CaptureSettings::default();
        populate_capture_settings(&mut capture, &settings, &params);
        capture
    };
    let primary = of("primary");
    assert_eq!(primary.vnc_url, "ws://host/console?token=abc");
    assert_eq!(primary.vnc_password, Password::new("not to be logged"));
    assert_eq!(primary.vnc_username, "ann");
    assert_eq!(primary.vnc_certificate, "AB:CD");
    assert!(primary.vnc_weak_login && !parse_settings(&[], &[]).vnc_weak_login());
    assert!(!format!("{primary:?}").contains("not to be logged"));
    assert_eq!(of("display2").vnc_url, "");
    let told = serde_json::to_string(&settings.diagnostics_settings()).unwrap();
    assert!(!told.contains("not to be logged") && !told.contains("token=abc"));
    assert!(!told.contains("\"ann\""));
}

/// A page over WebSockets, from its first settings to the end of its session.
#[tokio::test(flavor = "multi_thread")]
async fn a_websocket_page_shows_and_drives_the_machine() {
    if rerun_alone("remote::tests::a_websocket_page_shows_and_drives_the_machine") {
        return;
    }
    let peer = Peer::serve((1024, 768), true);
    settings_for(&peer);
    let machine = machine();
    let mut built = None;
    let rig = Rig::with(
        Timings::default(),
        |deps| {
            deps.display = Arc::new(RemoteDisplay::new(machine.clone()));
            deps.captures = Arc::new(Captures {
                remote: Some(machine.clone()),
            });
        },
        |service, _| {
            let host = WsInputHost {
                service: service.clone(),
                screens: screens(),
            };
            let dispatcher = dispatcher(&machine, Arc::new(host));
            built = Some(dispatcher.clone());
            Arc::new(DispatcherInput(dispatcher))
        },
    );
    let dispatcher = built.expect("the input stack");
    dispatcher.connect().await;
    let clipboard = Clipboard::new(
        rig.service.clone(),
        dispatcher.clone(),
        Some(machine.clone()),
        Policy::from_settings(),
    );
    dispatcher.set_clipboard(Arc::new(clipboard.clone()));

    let mut page = rig.owner("tab").await;
    shown(&machine, (1280, 720)).await;
    assert!(
        peer.hears().contains(&Said::Size(1280, 720)),
        "the machine is asked for the page's size"
    );
    a_page_drives_the_machine(&peer, &clipboard, async |message| page.say(message).await).await;

    page.say("r,800x600").await;
    shown(&machine, (800, 600)).await;
    let layout = rig.layout("primary").expect("the primary is laid out");
    assert_eq!((layout.w, layout.h), (800, 600));
    assert_eq!(
        rig.service.second_screen_availability(),
        (false, ONE_DISPLAY.to_string())
    );

    // Where the machine moves its pointer itself reaches the page. The wheel turns there and is no
    // move of the page's, and a delta goes on from there.
    peer.hears();
    let moved = r#"system,{"action":"machine_pointer,300,200"}"#;
    for _ in 0..50 {
        peer.moves_pointer(300, 200);
        tokio::time::sleep(Duration::from_millis(100)).await;
        if page.has(moved).await {
            break;
        }
    }
    assert!(page.has(moved).await, "{:?}", page.texts().await);
    let taken = r#"system,{"action":"machine_pointer,none"}"#;
    page.say("m2,0,0,8,1").await;
    let turned = [1 << 4, 0].map(|buttons| Said::Pointer(buttons, 300, 200));
    assert_eq!(peer.hears(), turned);
    assert!(!page.has(taken).await, "{:?}", page.texts().await);
    page.say("m2,-5,7,0,0").await;
    assert_eq!(peer.hears(), [Said::Pointer(0, 295, 207)]);
    assert!(page.has(taken).await, "{:?}", page.texts().await);

    // What the machine copies reaches the page, once.
    clipboard.spawn_monitor();
    let copied = "clipboard,".to_string() + &BASE64.encode("from the machine");
    let mut told = false;
    for _ in 0..50 {
        peer.copies("from the machine");
        tokio::time::sleep(Duration::from_millis(100)).await;
        if page.texts().await.iter().any(|text| text.contains(&copied)) {
            told = true;
            break;
        }
    }
    assert!(told, "{:?}", page.texts().await);
    clipboard.stop();
}

/// A machine that keeps its size is shown at that size, and the page is told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_keeps_its_size_is_shown_as_it_is() {
    if rerun_alone("remote::tests::a_machine_that_keeps_its_size_is_shown_as_it_is") {
        return;
    }
    let peer = Peer::serve((720, 400), false);
    settings_for(&peer);
    let machine = machine();
    let rig = Rig::with(
        Timings::default(),
        |deps| {
            deps.display = Arc::new(RemoteDisplay::new(machine.clone()));
            deps.captures = Arc::new(Captures {
                remote: Some(machine.clone()),
            });
        },
        |_, fake| fake,
    );
    let mut page = rig.owner("tab").await;
    shown(&machine, (720, 400)).await;
    page.say("r,800x600").await;
    let layout = rig.layout("primary").expect("the primary is laid out");
    assert_eq!((layout.w, layout.h), (720, 400));
    let sizes: Vec<String> = page.texts().await;
    let last = sizes
        .iter()
        .rfind(|text| text.contains("stream_resolution"))
        .expect("the page is told a size");
    assert!(last.contains("720") && last.contains("400"), "{last}");
    assert!(machine.size() == Some((720, 400)) && peer.hears().is_empty());
}

/// A page opened before the machine it shows is started has it once it is, at the page's size.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_was_there_first_shows_the_machine_once_it_is_up() {
    if rerun_alone("remote::tests::a_page_that_was_there_first_shows_the_machine_once_it_is_up") {
        return;
    }
    let (peer, start) = Peer::later((720, 400), true);
    settings_for(&peer);
    let machine = machine();
    let rig = Rig::with(
        Timings::default(),
        |deps| {
            deps.display = Arc::new(RemoteDisplay::new(machine.clone()));
            deps.captures = Arc::new(Captures {
                remote: Some(machine.clone()),
            });
        },
        |_, fake| fake,
    );
    let _page = rig.owner("tab").await;
    rig.service.handle_resize("800x600", PRIMARY_DISPLAY).await;
    let asked = Instant::now();
    assert_eq!(machine.shown_size(), None);
    assert!(asked.elapsed() < FIRST_UPDATE, "its size is not waited for");
    start();
    shown(&machine, (800, 600)).await;
    assert_eq!(peer.hears(), [Said::Size(800, 600)]);
}

/// The first time is at once, for who mended the password; a flood of them is a few.
#[test]
fn a_machine_that_refused_is_asked_again_with_growing_pauses() {
    let (machine, begun) = (Machine::default(), Instant::now());
    let second = |n| begun + Duration::from_secs(n);
    let asked = |from: u64, to: u64| -> Vec<u64> {
        let each = from..to;
        each.filter(|n| machine.may_ask(second(*n))).collect()
    };
    assert_eq!(asked(0, 100), [0, 3, 9, 21, 45, 93]);
    assert_eq!(asked(100, 1200), [189, 381, 681, 981]);
    assert!(asked(1200, 1201).is_empty());
    assert_eq!(
        asked(1581, 1590),
        [1581, 1584],
        "a while later it begins anew"
    );
}

/// The settings of a process that shows a machine which refuses every login, and the count of them.
pub(crate) fn refusing() -> Arc<Mutex<u32>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a port");
    let port = listener.local_addr().unwrap().port();
    let logins = Arc::new(Mutex::new(0));
    let counted = logins.clone();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut answer = [0; 12 + 1 + 16];
            // One security type, a password's, with its challenge.
            let asked = stream.write_all(&[&b"RFB 003.008\n\x01\x02"[..], &[7; 16]].concat());
            if asked.and(stream.read_exact(&mut answer)).is_ok() {
                *counted.lock() += 1;
                let _ = stream.write_all(b"\0\0\0\x01\0\0\0\x05wrong");
            }
        }
    });
    settings_at(&format!("tcp://127.0.0.1:{port}"));
    logins
}

/// Have `time` more have gone by since the machine was last asked again.
pub(crate) fn pass(machine: &Machine, time: Duration) {
    let mut asked = machine.asked.lock();
    let (at, _) = asked.as_mut().expect("asked before");
    *at = at.checked_sub(time).expect("the clock reaches back");
}

/// Wait until the machine refused `count` logins and `told` says so.
pub(crate) async fn refused(logins: &Mutex<u32>, count: u32, told: impl Fn() -> String) {
    for _ in 0..500 {
        if *logins.lock() == count && told() == r#"{"value":"login"}"# {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} logins, told {}", logins.lock(), told());
}

/// A session over WebSockets that shows `machine`.
fn showing(machine: &Arc<Machine>) -> Rig {
    Rig::with(
        Timings::default(),
        |deps| {
            deps.display = Arc::new(RemoteDisplay::new(machine.clone()));
            deps.captures = Arc::new(Captures {
                remote: Some(machine.clone()),
            });
        },
        |_, fake| fake,
    )
}

/// A login the machine refused is told to the pages by its kind, and goes out again when one of them
/// asks, not with a page that opens or comes back to its tab.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_is_told_and_not_sent_again_unasked() {
    if rerun_alone("remote::tests::a_refused_login_is_told_and_not_sent_again_unasked") {
        return;
    }
    let logins = refusing();
    let machine = machine();
    let rig = showing(&machine);
    let told = || {
        let settings = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
        serde_json::to_string(&settings.get("machine_trouble")).unwrap()
    };
    let mut page = rig.owner("tab").await;
    assert_eq!(
        (told().as_str(), *logins.lock()),
        (r#"{"value":"login"}"#, 1)
    );
    page.say("STOP_VIDEO").await;
    page.say("START_VIDEO").await;
    let _reload = rig.owner("tab").await;
    // Twice the wait before a second attempt.
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        assert_eq!(*logins.lock(), 1);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    rig.service.connect_machine_again().await;
    assert_eq!(
        (told().as_str(), *logins.lock()),
        (r#"{"value":"login"}"#, 2)
    );
}

/// What a page asks for within the wait is not lost: it is told that the machine is tried again,
/// and one login goes out at the wait's end, however often it asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_asked_for_too_early_goes_out_once_the_wait_is_over() {
    if rerun_alone("remote::tests::a_login_asked_for_too_early_goes_out_once_the_wait_is_over") {
        return;
    }
    let logins = refusing();
    let machine = machine();
    let rig = showing(&machine);
    let told = || {
        let settings = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
        serde_json::to_string(&settings.get("machine_trouble")).unwrap()
    };
    let page = rig.owner("tab").await;
    let transport: Arc<dyn ScreenTransport> = rig.service.clone();
    let watch = tokio::spawn(machine.clone().watch([transport]));
    refused(&logins, 1, told).await;
    rig.service.connect_machine_again().await;
    for (count, wait) in [(2, LEFT_ALONE), (3, 2 * LEFT_ALONE)] {
        refused(&logins, count, told).await;
        page.clear().await;
        for _ in 0..20 {
            rig.service.connect_machine_again().await;
        }
        let texts = page.texts().await;
        let again = |text: &String| text.contains(r#""machine_trouble":{"value":"away"}"#);
        assert!(texts.iter().any(again), "the page is told");
        pass(&machine, wait - Duration::from_secs(2));
        tokio::time::sleep(LOOK * 3).await;
        assert_eq!(
            (told().as_str(), *logins.lock()),
            (r#"{"value":"away"}"#, count)
        );
        pass(&machine, Duration::from_secs(2));
    }
    refused(&logins, 4, told).await;
    pass(&machine, LEFT_LONGEST);
    tokio::time::sleep(LOOK * 3).await;
    assert_eq!(*logins.lock(), 4, "nobody asked for more");
    watch.abort();
}

/// A machine that let somebody in is asked again without a pause when it refuses later.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_ends_the_pauses() {
    if rerun_alone("remote::tests::a_picture_ends_the_pauses") {
        return;
    }
    let peer = Peer::serve((1024, 768), false);
    settings_for(&peer);
    let machine = machine();
    let rig = showing(&machine);
    assert!(machine.may_ask(Instant::now()));
    assert!(!machine.may_ask(Instant::now()));
    let transport: Arc<dyn ScreenTransport> = rig.service.clone();
    let watch = tokio::spawn(machine.clone().watch([transport]));
    let _page = rig.owner("tab").await;
    shown(&machine, (1024, 768)).await;
    tokio::time::sleep(LOOK * 3).await;
    assert!(machine.may_ask(Instant::now()));
    watch.abort();
}

/// A word the page has no sentence for would be shown as no trouble at all.
#[test]
fn the_page_has_a_sentence_for_every_trouble() {
    let page = include_str!("../../../../web/selkies-web-core/lib/machine-trouble.ts");
    let (_, sentences) = page.split_once("const SENTENCES").expect("the sentences");
    let (sentences, _) = sentences.split_once("};").expect("their end");
    let words = sentences.lines().filter_map(|l| l.trim().split_once(": '"));
    let words: Vec<&str> = words.map(|(word, _)| word).collect();
    let troubles = [
        Trouble::Away,
        Trouble::Login,
        Trouble::Certificate,
        Trouble::Refused,
    ];
    assert_eq!(words, troubles.map(word));
}

/// The keyboard the shim types on, against the machine's.
#[test]
fn characters_are_typed_as_on_the_keyboard_a_machine_stands_for() {
    if rerun_alone("remote::tests::characters_are_typed_as_on_the_keyboard_a_machine_stands_for") {
        return;
    }
    let peer = Peer::serve((64, 48), false);
    settings_for(&peer);
    let machine = machine();
    let capture = Arc::new(ScreenCapture::new());
    let settings = CaptureSettings {
        vnc_url: peer.url(),
        codec: Codec::Jpeg,
        ..CaptureSettings::default()
    };
    capture
        .start_capture(Arc::new(|_: Vec<Frame>| {}), settings)
        .expect("the capture");
    machine.attach(&capture, None);
    let link: Arc<dyn XLink> = Arc::new(RemoteLink::new(machine));
    let mut keyboard = XTestKeyboard::new(link);

    // A capital by itself brings its Shift, as a page that sends text alone needs.
    assert!(keyboard.type_text("aB", true, &[]));
    let tap = |keysym| [Said::Key(keysym, true), Said::Key(keysym, false)];
    let [shift, up] = tap(SHIFT);
    let [b, b_up] = tap(66);
    let mut expected = tap(97).to_vec();
    expected.extend([shift.clone(), b, b_up, up.clone()]);
    assert_eq!(peer.hears(), expected);

    // The plain character of a key under a held Shift lets Shift go for it.
    keyboard.press(SHIFT, false, &[]).unwrap();
    keyboard.press(u32::from(b'/'), true, &[SHIFT]).unwrap();
    keyboard.release(u32::from(b'/')).unwrap();
    keyboard.release(SHIFT).unwrap();
    let slash = u32::from(b'/');
    assert_eq!(
        peer.hears(),
        [
            shift.clone(),
            up.clone(),
            Said::Key(slash, true),
            shift,
            Said::Key(slash, false),
            up,
        ]
    );

    // A character of no key is sent by its own keysym, and a key without one as it is named.
    assert!(keyboard.type_text("\u{ac00}", true, &[]));
    keyboard.press(0xff0d, false, &[]).unwrap();
    keyboard.release(0xff0d).unwrap();
    let typed = [tap(0x0100_ac00), tap(0xff0d)].concat();
    assert_eq!(peer.hears(), typed);

    // A capital of no key has Shift down, the held one or one of its own; a small letter has not.
    let (typed, capital, small) = (0x07d9, 0x0100_03a9, 0x0100_03c9); // Greek omega
    keyboard.press(SHIFT, false, &[]).unwrap();
    keyboard.press(typed, true, &[SHIFT]).unwrap();
    keyboard.release(typed).unwrap();
    keyboard.release(SHIFT).unwrap();
    assert!(keyboard.type_text("\u{3a9}\u{3c9}\u{3a9}", true, &[]));
    let [shift, up] = tap(SHIFT);
    let mut shifted = vec![shift];
    shifted.extend(tap(capital));
    shifted.push(up);
    let typed = [&shifted[..], &shifted, &tap(small), &shifted].concat();
    assert_eq!(peer.hears(), typed);
    capture.stop_capture().unwrap();
    keyboard.press(97, false, &[]).unwrap();
    assert!(peer.hears().is_empty(), "nothing shows the machine");
}

/// The system of a virtual machine reads the keys with a layout of its own, which its server knows
/// nothing of and the settings name.
#[cfg(target_os = "linux")]
#[test]
fn a_machine_of_another_layout_is_typed_on_by_its_keys() {
    if rerun_alone("remote::tests::a_machine_of_another_layout_is_typed_on_by_its_keys") {
        return;
    }
    let (peer, start) = Peer::of(Screen {
        size: (64, 48),
        sizable: false,
        numbers: true,
    });
    // The server says nothing after the handshake while this is held.
    let silent = peer.socket.lock();
    start();
    settings_for(&peer);
    let machine = machine();
    let capture = Arc::new(ScreenCapture::new());
    let settings = CaptureSettings {
        vnc_url: peer.url(),
        codec: Codec::Jpeg,
        ..CaptureSettings::default()
    };
    capture
        .start_capture(Arc::new(|_: Vec<Frame>| {}), settings)
        .expect("the capture");
    machine.attach(&capture, None);
    let mut keyboard = XTestKeyboard::new(RemoteLink::with_layout(machine.clone(), "de"));
    // Pressed before it says that it takes numbers, and let go after: as they were pressed.
    let early = ['z', '^'].map(u32::from);
    for keysym in early {
        keyboard.press(keysym, false, &[]).unwrap();
    }
    drop(silent);
    let told = || machine.remote().is_some_and(|r| r.takes_key_numbers());
    let asked = Instant::now();
    while !told() {
        assert!(asked.elapsed() < Duration::from_secs(10), "a first update");
        std::thread::sleep(Duration::from_millis(5));
    }
    for keysym in early {
        keyboard.release(keysym).unwrap();
    }
    let said = [true, false].map(|down| early.map(|keysym| Said::Key(keysym, down)));
    assert_eq!(peer.hears(), said.concat());
    let tap = |keysym, number| [true, false].map(|down| Said::Numbered(keysym, down, number));
    let [shift, shift_up] = [true, false].map(|down| Said::Key(SHIFT, down));
    let [altgr, altgr_up] = tap(0xfe03, 0xb8);

    // z where a US keyboard has its y, / on Shift+7, @ on AltGr+Q.
    assert!(keyboard.type_text("z/@", true, &[]));
    let [slash, slash_up] = tap(u32::from(b'/'), 0x08);
    let [at, at_up] = tap(u32::from(b'@'), 0x10);
    let mut expected = tap(u32::from(b'z'), 0x15).to_vec();
    expected.extend([shift.clone(), slash, slash_up, shift_up.clone()]);
    expected.extend([altgr, at, at_up, altgr_up]);
    assert_eq!(peer.hears(), expected);

    // No key of the layout has these: ^ is the dead circumflex and the space bar, and the first
    // letter of Korean is sent as it is.
    assert!(keyboard.type_text("^\u{ac00}", true, &[]));
    let mut expected = [tap(0xfe52, 0x29), tap(0x20, 0x39)].concat();
    expected.extend([true, false].map(|down| Said::Key(0x0100_ac00, down)));
    assert_eq!(peer.hears(), expected);

    // Under a held Shift, Ê is the dead circumflex without it and the E with it.
    keyboard.press(SHIFT, false, &[]).unwrap();
    keyboard.press(0xca, false, &[SHIFT]).unwrap();
    keyboard.release(0xca).unwrap();
    keyboard.release(SHIFT).unwrap();
    let [e, e_up] = tap(u32::from(b'E'), 0x12);
    let mut expected = vec![shift.clone(), shift_up.clone()];
    expected.extend(tap(0xfe52, 0x29));
    expected.extend([shift.clone(), e, e_up, shift_up.clone(), shift, shift_up]);
    assert_eq!(peer.hears(), expected);

    // The accent of a dead key, which a page types until the letter comes.
    assert!(keyboard.type_text("´", true, &[]));
    assert_eq!(peer.hears(), [tap(0xfe51, 0x0d), tap(0x20, 0x39)].concat());

    // Two keys have ’, and it goes by the one that has it at the level held.
    keyboard.press(SHIFT, false, &[]).unwrap();
    keyboard.press(0xfe03, false, &[SHIFT]).unwrap();
    keyboard.press(0x0ad1, false, &[SHIFT, 0xfe03]).unwrap();
    for keysym in [0x0ad1, 0xfe03, SHIFT] {
        keyboard.release(keysym).unwrap();
    }
    let [shift, shift_up] = [true, false].map(|down| Said::Key(SHIFT, down));
    let [altgr, altgr_up] = tap(0xfe03, 0xb8);
    let [quote, quote_up] = tap(0x0ad1, 0x31);
    assert_eq!(
        peer.hears(),
        [shift, altgr, quote, quote_up, altgr_up, shift_up]
    );

    // A server that takes numbers hears none from the US keyboard.
    let mut keyboard = XTestKeyboard::new(RemoteLink::new(machine));
    for keysym in [u32::from(b'@'), 0xfe03] {
        keyboard.press(keysym, true, &[]).unwrap();
        keyboard.release(keysym).unwrap();
    }
    let said = [
        (SHIFT, true),
        (0x40, true),
        (0x40, false),
        (SHIFT, false),
        (0xfe03, true),
        (0xfe03, false),
    ];
    assert_eq!(peer.hears(), said.map(|(k, down)| Said::Key(k, down)));
    capture.stop_capture().unwrap();
}

/// A layout may have one character at every level of a key, which on an X server is a bind of the
/// shim's own.
#[cfg(target_os = "linux")]
#[test]
fn a_key_of_one_character_is_no_spare() {
    let link = || RemoteLink::with_layout(Arc::default(), "la");
    let number = link().keysym_to_keycode(0x0100_0ebb);
    assert_ne!(number, 0);
    let spares = XTestKeyboard::new(link()).find_spare_keycodes();
    assert!(!spares.is_empty() && !spares.contains(&number));
}

/// A client may press any keysym there is, and more of them than there are numbers.
#[test]
fn a_flood_of_keys_leaves_the_modifiers_their_numbers() {
    let link = RemoteLink::new(Arc::default());
    let shift = link.keysym_to_keycode(SHIFT);
    link.fake_key(link.keysym_to_keycode(0xffbe), true);
    let held = link.keysym_to_keycode(0xffbe);
    for keysym in 0x1008_ff00..0x1008_ff00 + 1000 {
        let number = link.keysym_to_keycode(keysym);
        assert_ne!(number, 0);
        assert_eq!(link.keycode_to_keysym(number, 0), keysym);
    }
    assert_eq!(link.keysym_to_keycode(SHIFT), shift);
    assert_eq!(link.keysym_to_keycode(0xffbe), held, "it is down");
    assert_eq!(link.keysym_to_keycode(0xff51), 113);
}

#[test]
fn nothing_reaches_a_machine_no_capture_shows() {
    let machine = Machine::default();
    let entries = vec![("text/plain".to_string(), b"x".to_vec())];
    assert!(machine.set_clipboard(entries).is_err());
    assert_eq!(machine.name(), "VNC");
    assert!(machine.remote().is_none() && machine.size().is_none());
}
