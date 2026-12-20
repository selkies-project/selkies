/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The VNC capture source: a remote framebuffer as a pixelflux capture, so any
//! RFB server's console streams through the same WebRTC pipeline as a local desktop.
//!
//! Why a network source beside the WGC capture: the machine's display exists
//! from power-on — BIOS screens, boot menus, OS installers — and no desktop
//! capture API can see it, because there is no desktop yet. A VNC connection
//! to the virtual machine's framebuffer can, which is what a standalone viewer
//! like TigerVNC shows. This module brings that framebuffer into pixelflux:
//! the RFB stream is decoded into BGRA, the shared software pipeline encodes
//! it, and the frames fan out over the same `FrameSink` every other backend
//! uses. Interaction flows the other way as RFB events: the session's keysyms
//! become `KeyEvent`s and its pointer becomes a `PointerEvent`, so the remote
//! machine is driven, not merely watched.
//!
//! The capture is additive and selected by `CaptureSettings::vnc_url` (empty,
//! the default, is the local Windows capture exactly as it was). Shapes:
//! `tcp://host:port` for a classic VNC server, `ws://host:port/path` for one
//! behind a WebSocket bridge.
//!
//! Encoding strategy: ZRLE first, then Raw and CopyRect, requested beside the
//! DesktopSize and Cursor pseudo encodings. ZRLE carries changed regions
//! zlib-compressed over one stream for the connection's life, so a large
//! damage rect travels compressed through every hop instead of as megabytes
//! of raw pixels; CopyRect carries a moved region (a dragged window, a
//! scrolled pane) as a source position. The
//! cursor's shape arrives as cursor rects and is handed
//! to the registered `CursorSink` as a PNG, so the client draws it at its own
//! pointer position instead of waiting for the server to composite it into
//! the framebuffer — a composited cursor trails the mouse by a frame time
//! plus encode and decode latency, which reads as pointer lag. RFB is
//! on-demand — the server sends only the regions that
//! changed — and a console's changes are small text areas, so Raw's cost
//! tracks the actual change rate rather than the screen's area; Hextile/ZRLE
//! can join the request list later without touching anything else here.
//!
//! Threading: one thread, a nonblocking socket, and a state machine. A
//! classic blocking reader would hold the socket while waiting for the next
//! update — which on a still screen is indefinitely — and starve the input
//! the user is typing in exactly that stillness. The poll loop reads what
//! arrived, drains the input channel, and encodes on the frame pace, so keys
//! and motion leave immediately without a second thread or shared socket
//! state.
//!
//! Input ordering: `inject_key` sends from the caller's thread through the
//! unbounded channel in [`Controls`], and the capture thread forwards events
//! before reading, so a keypress reaches the guest while the connection is
//! otherwise idle — the case the blocked-reader design above would hang.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::CaptureSettings;
use crate::encoders::codec::Codec;
use crate::encoders::software::EncodedStripe;
use crate::pipeline::X11Pipeline;
use crate::sink::{CursorImage, CursorSink};

/// An event the session injects into the remote machine.
///
/// Keysyms travel as themselves: RFB's `KeyEvent` carries exactly the X
/// keysym the web client produced, and the VNC server owns the keysym-to-key
/// mapping for its own guest — the conversion the X11 path does host-side is
/// the guest's business here.
#[derive(Clone, Copy, Debug)]
pub enum VncInput {
    /// One key transition by X keysym.
    Key { keysym: u32, down: bool },
    /// The pointer's absolute position in framebuffer pixels with the RFB
    /// button mask (bit 0 the primary button, then middle, right, and the
    /// wheel's up/down as bits 3 and 4 — the X core pointer's own numbering).
    Pointer { x: u16, y: u16, mask: u8 },
}

/// The live controls of a VNC capture: the shared knobs the Windows capture
/// reports through, plus the input channel.
///
/// The fields mirror `windows::Controls` deliberately — the `ScreenCapture`
/// rate and report arms treat a VNC capture the same way once they have its
/// controls — with the input sender replacing what a local capture needs no
/// channel for. `inject_key`/`inject_keys` hold a clone; a send failing after
/// the connection died is dropped, the way a stopped capture drops input.
pub struct Controls {
    pub stop: AtomicBool,
    pub force_idr: AtomicBool,
    /// The capture and encoder's current geometry report for this session.
    pub report: Arc<crate::report::StreamReport>,
    /// The remote framebuffer's size (what the guest runs at).
    pub source_width: AtomicI32,
    pub source_height: AtomicI32,
    /// The encoded output's size; equal to the source while the capture does
    /// not rescale (the console needs the machine's own pixels, not a fit).
    pub output_width: AtomicI32,
    pub output_height: AtomicI32,
    /// FPS as `f64::to_bits`, read by the capture loop after `rate_dirty`.
    pub fps_bits: AtomicU64,
    pub bitrate_kbps: AtomicI32,
    pub link_kbps: AtomicI32,
    pub vbv_multiplier_milli: AtomicI32,
    pub rate_dirty: AtomicBool,
    /// The latest display tunables payload, replaced wholesale between jobs.
    pub tunables: Mutex<Option<crate::LiveTunables>>,
    pub tunables_dirty: AtomicBool,
    /// The input queue `ScreenCapture::inject_key` feeds from its caller's
    /// thread; the capture loop drains it so events leave without waiting
    /// for the next framebuffer update.
    pub input: std::sync::mpsc::Sender<VncInput>,
    /// The channel's receiving end, parked until the capture thread takes
    /// it with [`Controls::take_input`] — at most one loop drains the queue.
    input_rx: Mutex<Option<std::sync::mpsc::Receiver<VncInput>>>,
}

impl Controls {
    /// New controls with an open input channel; the capture loop keeps the
    /// receiving end.
    pub fn new() -> Arc<Self> {
        let (input_tx, input_rx) = std::sync::mpsc::channel::<VncInput>();
        Arc::new(Self {
            report: crate::report::StreamReport::new("vnc"),
            stop: AtomicBool::new(false),
            force_idr: AtomicBool::new(false),
            source_width: AtomicI32::new(0),
            source_height: AtomicI32::new(0),
            output_width: AtomicI32::new(0),
            output_height: AtomicI32::new(0),
            fps_bits: AtomicU64::new(30.0f64.to_bits()),
            bitrate_kbps: AtomicI32::new(8_000),
            link_kbps: AtomicI32::new(0),
            vbv_multiplier_milli: AtomicI32::new(1_500),
            rate_dirty: AtomicBool::new(false),
            tunables: Mutex::new(None),
            tunables_dirty: AtomicBool::new(false),
            input: input_tx,
            input_rx: Mutex::new(Some(input_rx)),
        })
    }

    /// The receiving end of the input queue, taken once by the capture
    /// thread that owns the drain.
    pub fn take_input(&self) -> Option<std::sync::mpsc::Receiver<VncInput>> {
        self.input_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Seed the shared controls with the values the session was opened with.
    fn seed(&self, settings: &CaptureSettings) {
        self.fps_bits
            .store(settings.target_fps.to_bits(), Ordering::Relaxed);
        self.bitrate_kbps
            .store(settings.video_bitrate_kbps, Ordering::Relaxed);
        self.vbv_multiplier_milli.store(
            (settings.video_vbv_multiplier * 1000.0).round() as i32,
            Ordering::Relaxed,
        );
        self.link_kbps
            .store(settings.video_link_kbps, Ordering::Relaxed);
        self.rate_dirty.store(false, Ordering::Release);
        self.tunables_dirty.store(false, Ordering::Release);
    }

    /// Record the framebuffer geometry on the controls and the report.
    fn record_geometry(&self, width: u16, height: u16) {
        crate::report::source_dimensions(i32::from(width), i32::from(height));
        crate::report::output_dimensions(i32::from(width), i32::from(height));
        self.source_width.store(i32::from(width), Ordering::Relaxed);
        self.source_height
            .store(i32::from(height), Ordering::Relaxed);
        self.output_width.store(i32::from(width), Ordering::Relaxed);
        self.output_height
            .store(i32::from(height), Ordering::Relaxed);
    }

    /// The pending tunables, taking them so a dirty flag never replays a
    /// payload already applied.
    fn take_tunables(&self) -> Option<crate::LiveTunables> {
        let payload = {
            let mut guard = self.tunables.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if payload.is_some() {
            self.tunables_dirty.store(false, Ordering::Release);
        }
        payload
    }
}

// ── The live capture's input target ──────────────────────────────────────────

/// The one live VNC capture's input queue, published when its connection is
/// proven and withdrawn when that same capture stops. The session's input
/// layer reads it (`live_input`) and routes keys and pointer into the RFB
/// event stream instead of the local injector while a VNC backend streams.
///
/// Keyed by the controls' identity, so a stop of a superseded capture never
/// withdraws a newer capture's queue: clearing checks the pointer first.
static LIVE_INPUT: Mutex<Option<(Arc<Controls>, std::sync::mpsc::Sender<VncInput>)>> =
    Mutex::new(None);

/// Publish `controls`' input queue as the live VNC input target, replacing
/// any earlier one (last-wins, the session's VNC takeover rule).
pub fn set_live_input(controls: &Arc<Controls>) {
    let mut slot = LIVE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some((controls.clone(), controls.input.clone()));
}

/// Withdraw the input target, but only when it is still `controls`' — a
/// newer capture that published meanwhile keeps its queue.
pub fn clear_live_input(controls: &Arc<Controls>) {
    let mut slot = LIVE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
    let matches = slot
        .as_ref()
        .is_some_and(|(live, _)| Arc::ptr_eq(live, controls));
    if matches {
        *slot = None;
    }
}

/// The live VNC capture's input queue, or None while a local capture runs.
pub fn live_input() -> Option<std::sync::mpsc::Sender<VncInput>> {
    let slot = LIVE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref().map(|(_, tx)| tx.clone())
}

// ── Transport: plain TCP and a minimal RFC 6455 WebSocket client ─────────────

/// One byte source the RFB protocol reads a message framing from.
enum Transport {
    Tcp(TcpStream),
    /// A WebSocket whose payload bytes are exactly the RFB stream. Only
    /// `ws://` is served: `wss://` needs a TLS stack this module does not carry.
    Ws(WsClient),
}

impl Transport {
    fn connect(url: &str) -> Result<Self, String> {
        if let Some(rest) = url.strip_prefix("tcp://") {
            let stream = tcp_connect(rest)?;
            return Ok(Self::Tcp(stream));
        }
        if let Some(rest) = url.strip_prefix("ws://") {
            let client = WsClient::connect(rest)?;
            return Ok(Self::Ws(client));
        }
        Err(format!(
            "unsupported VNC URL {url:?}: use tcp://host:port or ws://host:port/path \
             (wss:// needs a TLS stack the VNC source does not carry)"
        ))
    }

    /// One protocol byte, blocking. Setup-time reads use this; the main loop
    /// reads through [`Transport::read_poll`] instead.
    fn read_exact_blocking(&mut self, buf: &mut [u8]) -> Result<(), String> {
        match self {
            Self::Tcp(stream) => stream.read_exact(buf).map_err(|e| format!("VNC read: {e}")),
            Self::Ws(ws) => ws.read_exact_blocking(buf),
        }
    }

    fn write_all_blocking(&mut self, buf: &[u8]) -> Result<(), String> {
        match self {
            Self::Tcp(stream) => stream.write_all(buf).map_err(|e| format!("VNC write: {e}")),
            Self::Ws(ws) => ws.write_all_blocking(buf),
        }
    }

    /// Switch to the main loop's polling mode: reads become nonblocking.
    fn into_polling(mut self) -> Result<Self, String> {
        match &mut self {
            Self::Tcp(stream) => {
                stream
                    .set_nonblocking(true)
                    .map_err(|e| format!("VNC nonblocking: {e}"))?;
            }
            Self::Ws(ws) => ws
                .stream
                .set_nonblocking(true)
                .map_err(|e| format!("VNC nonblocking: {e}"))?,
        }
        Ok(self)
    }

    /// Read what arrived without blocking: `Ok(n)` payload bytes (possibly
    /// fewer than asked), `Ok(0)` an orderly close, `Err(WouldBlock)` nothing
    /// yet, other errors fatal.
    fn read_poll(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(out),
            Self::Ws(ws) => ws.read_poll(out),
        }
    }

    /// Send one RFB message. The stream is nonblocking by now, but a write
    /// this small never blocks on a sane socket buffer, and a short write is
    /// retried around `WouldBlock` up to a bounded spin.
    fn write_all_polling(&mut self, buf: &[u8]) -> Result<(), String> {
        match self {
            Self::Tcp(stream) => write_all_nonblocking(stream, buf),
            Self::Ws(ws) => {
                let frame = ws.build_frame(buf);
                write_all_nonblocking(&mut ws.stream, &frame)
            }
        }
    }

    fn shutdown(&mut self) {
        match self {
            Self::Tcp(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            Self::Ws(ws) => {
                // A close frame is a courtesy: the peer's FIN follows or the
                // drop does the job.
                let frame = ws.build_close_frame();
                let _ = write_all_nonblocking(&mut ws.stream, &frame);
                let _ = ws.stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

fn tcp_connect(host_port: &str) -> Result<TcpStream, String> {
    let (host, port) = host_port
        .rsplit_once(':')
        .ok_or_else(|| format!("VNC URL {host_port:?} has no :port"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| format!("VNC port {port:?} is not a number"))?;
    TcpStream::connect((host, port)).map_err(|e| format!("connect {host}:{port}: {e}"))
}

/// Bounded nonblocking write: a socket buffer that is genuinely full spins on
/// `WouldBlock` with a 1 ms breather rather than failing the stream.
fn write_all_nonblocking(stream: &mut TcpStream, mut buf: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !buf.is_empty() {
        match stream.write(buf) {
            Ok(0) => return Err("VNC write: socket closed".to_string()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Err("VNC write: the socket stayed full for 5 s".to_string());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(format!("VNC write: {e}")),
        }
    }
    Ok(())
}

/// A minimal RFC 6455 client: handshake over a blocking stream, then framed
/// binary reads/writes on the same socket. Only what this RFB client needs is
/// implemented — client frames are always masked binary frames, server frames
/// may be binary or control — and the `Sec-WebSocket-Accept` proof is not
/// verified, which RFC 6455 §4.1 leaves to the client and a wrong accept on
/// the loopback bridge would still fail at the first RFB byte.
struct WsClient {
    stream: TcpStream,
    /// Payload bytes decoded from frames but not yet handed to the reader.
    pending: Vec<u8>,
    /// Bytes of a frame header read so far; the socket nonblocking, a
    /// header can straddle poll rounds and is resumed from here.
    header: Vec<u8>,
    /// A frame whose payload is still arriving: its opcode, its total
    /// payload length, and the bytes accumulated so far.
    partial: Option<(u8, usize, Vec<u8>)>,
}

impl WsClient {
    /// Connect, upgrade, and leave the socket blocking for the caller's
    /// setup reads.
    fn connect(host_port_path: &str) -> Result<Self, String> {
        let (host_port, path) = match host_port_path.split_once('/') {
            Some((hp, p)) => (hp, format!("/{p}")),
            None => (host_port_path, "/".to_string()),
        };
        let mut stream = tcp_connect(host_port)?;
        // Sec-WebSocket-Key: 16 bytes. The value's job is uniqueness, not
        // security — entropy from the clock and the process id.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seed = nanos ^ (u128::from(std::process::id()) << 64);
        let mut key = [0u8; 16];
        for (i, slot) in key.iter_mut().enumerate() {
            *slot = seed
                .wrapping_mul(0x9E3779B97F4A7C15)
                .wrapping_shr(i as u32 * 5) as u8;
        }
        let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);
        let request = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key_b64}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("websocket handshake: {e}"))?;
        // Read the response head, byte by byte, to stop exactly at the CRLFCRLF.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream
                .read_exact(&mut byte)
                .map_err(|e| format!("websocket handshake: {e}"))?;
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
            if head.len() > 16 * 1024 {
                return Err("websocket handshake: response head exceeds 16 KiB".to_string());
            }
        }
        let head = String::from_utf8_lossy(&head);
        let mut lines = head.lines();
        let status = lines.next().unwrap_or("");
        if !status.contains(" 101 ") {
            return Err(format!(
                "websocket handshake: the server answered {status:?} — not an upgrade \
                 (check the URL path and any auth the bridge requires)"
            ));
        }
        Ok(Self {
            stream,
            pending: Vec::new(),
            header: Vec::new(),
            partial: None,
        })
    }

    /// Blocking read of exactly `buf` — the setup path, before polling mode.
    fn read_exact_blocking(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut filled = 0usize;
        while filled < buf.len() {
            if self.pending.is_empty() {
                self.pending = self.next_frame_payload_blocking()?;
                continue;
            }
            let take = (buf.len() - filled).min(self.pending.len());
            buf[filled..filled + take].copy_from_slice(&self.pending[..take]);
            self.pending.drain(..take);
            filled += take;
        }
        Ok(())
    }

    /// The next binary frame's payload, blocking until one arrives. Control
    /// frames are answered inline; text and close frames end the stream.
    fn next_frame_payload_blocking(&mut self) -> Result<Vec<u8>, String> {
        loop {
            let mut header = [0u8; 2];
            self.stream
                .read_exact(&mut header)
                .map_err(|e| format!("websocket read: {e}"))?;
            let opcode = header[0] & 0x0F;
            let mut len = (header[1] & 0x7F) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("websocket read: {e}"))?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("websocket read: {e}"))?;
                len = u64::from_be_bytes(ext) as usize;
            }
            // Server frames are unmasked (RFC 6455 §5.1); a masked one is a
            // protocol error and a mask slot this client does not parse.
            if header[1] & 0x80 != 0 {
                return Err("websocket read: the server sent a masked frame".to_string());
            }
            match opcode {
                0x2 | 0x0 => {
                    let mut payload = vec![0u8; len];
                    self.stream
                        .read_exact(&mut payload)
                        .map_err(|e| format!("websocket read: {e}"))?;
                    return Ok(payload);
                }
                0x9 => {
                    // Ping: the answer is a masked pong with the same payload.
                    let mut payload = vec![0u8; len];
                    self.stream
                        .read_exact(&mut payload)
                        .map_err(|e| format!("websocket read: {e}"))?;
                    self.send_frame(0xA, &payload)?;
                }
                0x8 => return Err("websocket closed by the server".to_string()),
                other => return Err(format!("websocket frame opcode {other} is not served")),
            }
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let frame = Self::encode_frame(opcode, payload);
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("websocket write: {e}"))
    }

    fn write_all_blocking(&mut self, buf: &[u8]) -> Result<(), String> {
        self.send_frame(0x2, buf)
    }

    /// One client frame: FIN + opcode, the masked length, a mask from the
    /// key seed, and the payload XORed with it.
    fn encode_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let mask: [u8; 4] = [0x1B, 0x3C, 0x5E, 0x7D];
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i % 4]);
        }
        frame
    }

    fn build_frame(&self, payload: &[u8]) -> Vec<u8> {
        Self::encode_frame(0x2, payload)
    }

    fn build_close_frame(&self) -> Vec<u8> {
        Self::encode_frame(0x8, &[])
    }

    /// Nonblocking payload read for the main loop.
    ///
    /// A frame may straddle poll rounds — the socket nonblocking, a big RFB
    /// update arrives over several TCP segments — so the reader keeps its
    /// place: header bytes in `header`, a half-read payload in `partial`,
    /// and a `WouldBlock` anywhere in between simply resumes next round.
    /// The caller never sees the seams.
    fn read_poll(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // Payload decoded earlier feeds the caller first.
        let take = out.len().min(self.pending.len());
        if take > 0 {
            out[..take].copy_from_slice(&self.pending[..take]);
            self.pending.drain(..take);
            return Ok(take);
        }
        loop {
            // Finish the header: 2 bytes plus the extended length when the
            // base length is 126/127.
            let mut byte = [0u8; 1];
            while self.header.len() < 2 {
                match self.stream.read(&mut byte) {
                    Ok(0) => return Ok(0),
                    Ok(_) => self.header.push(byte[0]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(e),
                    Err(e) => return Err(e),
                }
            }
            let base_len = (self.header[1] & 0x7F) as usize;
            let ext_bytes = match base_len {
                126 => 2,
                127 => 8,
                _ => 0,
            };
            while self.header.len() < 2 + ext_bytes {
                match self.stream.read(&mut byte) {
                    Ok(0) => return Ok(0),
                    Ok(_) => self.header.push(byte[0]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(e),
                    Err(e) => return Err(e),
                }
            }
            if self.header[1] & 0x80 != 0 {
                return Err(io::Error::other("the server sent a masked frame"));
            }
            let opcode = self.header[0] & 0x0F;
            let len = match base_len {
                126 => u16::from_be_bytes([self.header[2], self.header[3]]) as usize,
                127 => u64::from_be_bytes(self.header[2..10].try_into().unwrap()) as usize,
                _ => base_len,
            };
            self.header.clear();
            if self.partial.is_none() {
                self.partial = Some((opcode, len, Vec::with_capacity(len)));
            }
            // Fill the payload as far as the socket lets us this round,
            // appending behind what earlier rounds parked.
            {
                let partial = self.partial.as_mut().unwrap();
                while partial.2.len() < partial.1 {
                    let start = partial.2.len();
                    partial.2.resize(partial.1, 0);
                    match self.stream.read(&mut partial.2[start..]) {
                        Ok(0) => return Ok(0),
                        Ok(n) => partial.2.truncate(start + n),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(e),
                        Err(e) => return Err(e),
                    }
                }
            }
            let (frame_opcode, payload) = match self.partial.take() {
                Some((opcode, _, buf)) => (opcode, buf),
                None => return Err(io::Error::other("frame state vanished")),
            };
            match frame_opcode {
                0x2 | 0x0 => {
                    self.pending = payload;
                    if self.pending.is_empty() {
                        continue;
                    }
                    let take = out.len().min(self.pending.len());
                    out[..take].copy_from_slice(&self.pending[..take]);
                    self.pending.drain(..take);
                    return Ok(take);
                }
                0x9 => {
                    // Ping: answer with a masked pong carrying the same
                    // payload, then keep reading for the data frame.
                    self.send_frame(0xA, &payload).map_err(io::Error::other)?;
                }
                0x8 => return Ok(0),
                other => {
                    return Err(io::Error::other(format!(
                        "websocket frame opcode {other} is not served"
                    )));
                }
            }
        }
    }
}

// ── RFB protocol ─────────────────────────────────────────────────────────────

/// What the handshake learned about the remote framebuffer.
pub struct ServerInit {
    pub width: u16,
    pub height: u16,
}

/// RFB version exchange: read the server's line, answer 3.8.
///
/// Anything under 3.8 is refused honestly — the security-result message the
/// rest of the handshake depends on is 3.8's, and a 3.3 server would skip it
/// and desynchronize the read loop.
const CLIENT_VERSION: &[u8; 12] = b"RFB 003.008\n";

fn read_version(transport: &mut Transport) -> Result<(), String> {
    let mut line = [0u8; 12];
    transport.read_exact_blocking(&mut line)?;
    if &line[..4] != b"RFB " {
        return Err(format!(
            "VNC: the server greeted with {:?}, not an RFB version line",
            String::from_utf8_lossy(&line)
        ));
    }
    let minor: u8 = std::str::from_utf8(&line[8..11])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if minor < 8 {
        return Err(format!(
            "VNC: the server speaks RFB 3.{minor}; this client needs 3.8 or newer"
        ));
    }
    Ok(())
}

/// Security negotiation: pick `None` (type 1), refuse VNC DES auth honestly.
///
/// A password-protected server can be reached once DES challenge/response is worth
/// the dependency.
fn negotiate_security(transport: &mut Transport) -> Result<(), String> {
    let mut count = [0u8; 1];
    transport.read_exact_blocking(&mut count)?;
    if count[0] == 0 {
        // A failure reason follows: u32 length + text.
        let mut len = [0u8; 4];
        transport.read_exact_blocking(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        let mut reason = vec![0u8; len];
        transport.read_exact_blocking(&mut reason)?;
        return Err(format!(
            "VNC: the server refused the handshake: {}",
            String::from_utf8_lossy(&reason)
        ));
    }
    let mut types = vec![0u8; count[0] as usize];
    transport.read_exact_blocking(&mut types)?;
    if !types.contains(&1) {
        return Err(
            "VNC: the server offers no None security type (its types are \
             password-authenticated; this client does not carry VNC DES auth)"
                .to_string(),
        );
    }
    transport.write_all_blocking(&[1])?;
    // 3.8 answers every security choice with a result.
    let mut result = [0u8; 4];
    transport.read_exact_blocking(&mut result)?;
    if result != [0, 0, 0, 0] {
        return Err("VNC: the server rejected the None security choice".to_string());
    }
    Ok(())
}

/// The pixel format this client sets: 32bpp little-endian, depth 24, shifts
/// blue 0 / green 8 / red 16 — byte order B, G, R, pad, exactly the packed
/// BGRA the shared pipeline takes without a swizzle.
///
/// The 16-byte RFB pixel-format struct itself: bits-per-pixel, depth, the
/// big-endian flag (RFC 6143 §7.4: non-zero means multi-byte pixels are
/// big-endian, so little-endian is 0), the true-colour flag, then the three
/// maxes as U16 big-endian (RFB's multi-byte order), the three shifts, and
/// three padding bytes. With the flag set a conforming server (QEMU) sends
/// R, G, B, pad instead, and every channel but green comes out swapped.
fn pixel_format() -> [u8; 16] {
    let mut format = [0u8; 16];
    format[0] = 32; // bits per pixel
    format[1] = 24; // depth
    format[2] = 0; // big-endian flag: 0 = little-endian pixel values
    format[3] = 1; // true colour
    format[5] = 255; // red max (U16 big-endian, low half)
    format[7] = 255; // green max
    format[9] = 255; // blue max
    format[10] = 16; // red shift
    format[11] = 8; // green shift
    format[12] = 0; // blue shift
    format
}

/// The consumer of cursor images this backend feeds, registered from
/// `ScreenCapture::set_cursor_sink` on every platform. Read per cursor rect,
/// so a registration before or after capture start both land; `None`
/// withdraws it, exactly as the compositor slots do.
static CURSOR_SINK: Mutex<Option<Arc<dyn CursorSink>>> = Mutex::new(None);

/// Register this backend's cursor sink; `None` withdraws it.
pub(crate) fn set_cursor_sink(sink: Option<Arc<dyn CursorSink>>) {
    if let Ok(mut held) = CURSOR_SINK.lock() {
        *held = sink;
    }
}

/// One cursor rect's pixels and bitmask as straight-alpha RGBA: the pixels
/// arrive in the format this client set (BGRA quads), the mask's row-major
/// MSB-first bits say which of them are opaque.
fn cursor_rgba(pixels: &[u8], mask: &[u8], width: usize, height: usize) -> Vec<u8> {
    let row_bytes = width.div_ceil(8);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let at = (y * width + x) * 4;
            let (b, g, r) = (
                pixels.get(at).copied().unwrap_or(0),
                pixels.get(at + 1).copied().unwrap_or(0),
                pixels.get(at + 2).copied().unwrap_or(0),
            );
            let byte = y * row_bytes + x / 8;
            let opaque = mask
                .get(byte)
                .is_some_and(|bits| bits & (1 << (7 - x % 8)) != 0);
            rgba.extend_from_slice(&[r, g, b, u8::from(opaque) * 255]);
        }
    }
    rgba
}

/// Hand one decoded cursor rect to the registered sink as a PNG cursor
/// image, its hotspot from the rect header. No sink, no conversion: the
/// shape only matters where someone draws it.
fn emit_cursor(rect: &Rect, pixels: &[u8], mask: &[u8]) {
    let sink = CURSOR_SINK.lock().ok().and_then(|held| held.clone());
    let Some(sink) = sink else { return };
    let (width, height) = (rect.w as usize, rect.h as usize);
    let rgba = cursor_rgba(pixels, mask, width, height);
    if let Ok(png) =
        crate::computer_use::encode_png_rgba(&rgba, u32::from(rect.w), u32::from(rect.h))
    {
        sink.cursor(CursorImage {
            kind: "png",
            png,
            hot_x: i32::from(rect.x),
            hot_y: i32::from(rect.y),
        });
    }
}

/// The RFB messages this client sends.
mod client_message {
    /// `SetPixelFormat` (type 0): type byte, three padding bytes, and the
    /// 16-byte pixel format — 20 octets as the protocol fixes the length.
    pub fn set_pixel_format() -> Vec<u8> {
        let mut msg = Vec::with_capacity(20);
        msg.push(0);
        msg.extend_from_slice(&[0, 0, 0]);
        msg.extend_from_slice(&super::pixel_format());
        msg
    }

    /// `SetEncodings` (type 2): ZRLE (16) first so damage travels compressed,
    /// then Raw (0) and CopyRect (1) for pixels, the DesktopSize pseudo
    /// encoding (-223) so a guest's resolution change arrives as a resize
    /// event instead of a stream of garbage rows, and the Cursor pseudo
    /// encoding (-239) so the guest's pointer shape arrives as cursor rects
    /// the client draws itself, at its own pointer position, with no frame
    /// latency.
    pub fn set_encodings() -> Vec<u8> {
        let mut msg = Vec::with_capacity(24);
        msg.push(2);
        msg.push(0); // padding
        msg.extend_from_slice(&5u16.to_be_bytes());
        msg.extend_from_slice(&16i32.to_be_bytes());
        msg.extend_from_slice(&0i32.to_be_bytes());
        msg.extend_from_slice(&1i32.to_be_bytes());
        msg.extend_from_slice(&(-223i32).to_be_bytes());
        msg.extend_from_slice(&(-239i32).to_be_bytes());
        msg
    }

    /// `FramebufferUpdateRequest` (type 3): `incremental` false re-sends the
    /// whole framebuffer (a resize or a reconnect asks for this once), true
    /// only the damage since the last answer.
    pub fn framebuffer_update_request(incremental: bool, width: u16, height: u16) -> Vec<u8> {
        let mut msg = Vec::with_capacity(10);
        msg.push(3);
        msg.push(u8::from(incremental));
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&width.to_be_bytes());
        msg.extend_from_slice(&height.to_be_bytes());
        msg
    }

    /// `KeyEvent` (type 4).
    pub fn key_event(keysym: u32, down: bool) -> Vec<u8> {
        let mut msg = Vec::with_capacity(8);
        msg.push(4);
        msg.push(u8::from(down));
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&keysym.to_be_bytes());
        msg
    }

    /// `PointerEvent` (type 5).
    pub fn pointer_event(x: u16, y: u16, mask: u8) -> Vec<u8> {
        let mut msg = Vec::with_capacity(6);
        msg.push(5);
        msg.push(mask);
        msg.extend_from_slice(&x.to_be_bytes());
        msg.extend_from_slice(&y.to_be_bytes());
        msg
    }
}

/// The server's `ServerInit`: its framebuffer size, and the name it calls
/// itself (read and discarded — the report carries the namespace elsewhere).
fn read_server_init(transport: &mut Transport) -> Result<ServerInit, String> {
    let mut head = [0u8; 24];
    transport.read_exact_blocking(&mut head)?;
    let width = u16::from_be_bytes([head[0], head[1]]);
    let height = u16::from_be_bytes([head[2], head[3]]);
    let name_len = u32::from_be_bytes([head[20], head[21], head[22], head[23]]) as usize;
    if name_len > 4096 {
        return Err(format!(
            "VNC: the desktop name length {name_len} is implausible"
        ));
    }
    let mut name = vec![0u8; name_len];
    transport.read_exact_blocking(&mut name)?;
    Ok(ServerInit { width, height })
}

// ── Encoder: the shared software pipeline over decoded BGRA ──────────────────

/// The H.264 session a VNC capture encodes through.
///
/// A sibling of the WGC software path (`windows::software`) without the
/// D3D11 staging: an RFB decode is already tightly packed BGRA on the CPU,
/// so the pipeline takes it directly. No rescaling — the console's value is
/// the machine's own pixels, and a scale knob can join when the stream's
/// settings page wants one.
struct Encoder {
    pipeline: X11Pipeline,
    width: usize,
    height: usize,
}

impl Encoder {
    fn new(width: u16, height: u16, settings: &CaptureSettings) -> Self {
        let mut settings = settings.clone();
        // The shared pipeline is forced to its software H.264 rung: it would
        // otherwise try a GPU path that has no texture to encode here.
        settings.use_cpu = true;
        settings.codec = Codec::H264;
        settings.width = i32::from(width);
        settings.height = i32::from(height);
        Self {
            pipeline: X11Pipeline::new_with_backend(settings, "VNC"),
            width: width as usize,
            height: height as usize,
        }
    }

    fn renumber_from(&mut self, next_frame: u16) {
        self.pipeline.renumber_from(next_frame);
    }

    fn update_rate(&mut self, bitrate_kbps: i32, vbv_multiplier: f64, fps: f64) {
        self.pipeline.update_rate(bitrate_kbps, vbv_multiplier, fps);
    }

    fn set_link_rate(&mut self, kbps: i32) {
        self.pipeline.set_link_rate(kbps);
    }

    fn update_tunables(&mut self, tunables: &crate::LiveTunables) {
        self.pipeline.update_tunables(tunables);
    }

    /// Encode the whole framebuffer. The pipeline applies its own scheduled
    /// GOP and decides whether an otherwise-static frame needs sending.
    fn encode(&mut self, framebuffer: &[u8], force_idr: bool) -> Vec<EncodedStripe> {
        if force_idr {
            self.pipeline.request_idr();
        }
        self.pipeline.process(framebuffer, self.width * 4)
    }
}

// ── The capture loop ─────────────────────────────────────────────────────────

/// How long without a damage update marks a stall worth repairing.
const STALL_QUIET: Duration = Duration::from_secs(1);
/// The least interval between two stall-repair forced requests.
const FORCE_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// How long without any update forces a repair even without recent activity.
const FAILSAFE_QUIET: Duration = Duration::from_secs(15);

/// Whether a stalled update stream should be repaired with one
/// non-incremental request: the server discards a queued update job when
/// the guest replaces its display surface (a secure-desktop switch does),
/// losing that update while the client's one incremental request is
/// already consumed, so the client waits forever for a frame the server
/// will never send. A forced request re-dirties the whole area and heals
/// it. Arming on a burst of updates or on input keeps an idle, static
/// screen from paying for full frames; the failsafe bounds the worst case.
fn stall_force_due(
    last_damage: Instant,
    last_force: Option<Instant>,
    burst_armed: bool,
    input_armed: bool,
    now: Instant,
) -> bool {
    let quiet_for = now.duration_since(last_damage);
    let since_force = last_force.map(|t| now.duration_since(t));
    let failsafe = quiet_for >= FAILSAFE_QUIET && since_force.is_none_or(|d| d >= FAILSAFE_QUIET);
    let armed = quiet_for >= STALL_QUIET
        && (burst_armed || input_armed)
        && since_force.is_none_or(|d| d >= FORCE_MIN_INTERVAL);
    failsafe || armed
}

/// Run the VNC capture: dial `settings.vnc_url`, decode its framebuffer
/// updates into BGRA, and encode them into [`EncodedStripe`]s handed to
/// `on_frame`, until `controls.stop`.
///
/// This is the body of the capture thread `start_vnc_capture` spawns, with
/// the same contract as `windows::run_capture`: signal `started` once the
/// pipeline is live (`Err` where it came up short), then produce frames until
/// the stop flag or the connection dies.
pub fn run_capture<F>(
    settings: CaptureSettings,
    controls: Arc<Controls>,
    started: std::sync::mpsc::Sender<Result<(), String>>,
    mut on_frame: F,
) -> Result<(), String>
where
    F: FnMut(Vec<EncodedStripe>),
{
    let _report = crate::report::enter(&controls.report);
    let url = settings.vnc_url.clone();
    println!("[VNC] Connecting to {url}");

    // Setup runs blocking: the handshake is a fixed number of round trips.
    let mut transport = Transport::connect(&url)?;
    handshake(&mut transport, &settings)?;

    // ClientInit (shared = 1) precedes ServerInit in RFB: the server waits for it before
    // sending the framebuffer size. Sharing keeps updates coming while another viewer is
    // attached, which a second window on the same console is free to do.
    transport
        .write_all_blocking(&[1])
        .map_err(|e| format!("VNC ClientInit write: {e}"))?;
    let init = read_server_init(&mut transport)?;
    transport
        .write_all_blocking(&client_message::set_pixel_format())
        .map_err(|e| format!("VNC SetPixelFormat write: {e}"))?;
    transport
        .write_all_blocking(&client_message::set_encodings())
        .map_err(|e| format!("VNC SetEncodings write: {e}"))?;
    transport
        .write_all_blocking(&client_message::framebuffer_update_request(
            false,
            init.width,
            init.height,
        ))
        .map_err(|e| format!("VNC update request write: {e}"))?;

    let mut encoder = Encoder::new(init.width, init.height, &settings);
    let mut framebuffer = vec![0u8; init.width as usize * init.height as usize * 4];
    controls.seed(&settings);
    controls.record_geometry(init.width, init.height);
    let mut pending_tunables = None;

    let kbps = settings.video_bitrate_kbps;
    println!(
        "[VNC] Capture started: {}x{} framebuffer from {url}, software H264, CBR {kbps}",
        init.width, init.height
    );
    let _ = started.send(Ok(()));

    let mut transport = transport.into_polling()?;
    let mut reader = FrameReader::new(init.width as usize, init.height as usize);
    let mut dirty = false;
    let mut period = Duration::from_secs_f64(1.0 / settings.target_fps.max(1.0));
    let mut next_frame = Instant::now();
    let mut idle;
    let input_rx = controls
        .take_input()
        .ok_or_else(|| "the VNC input queue is already being drained".to_string())?;
    // Stall repair state (see `stall_force_due`): a burst of damage updates
    // or any input arms one forced request if damage updates then stop
    // arriving. Cursor-only updates do not count: the pointer moving over a
    // frozen screen must not defer the repair.
    let mut last_damage = Instant::now();
    let mut last_force: Option<Instant> = None;
    let mut recent_updates: std::collections::VecDeque<Instant> = std::collections::VecDeque::new();
    let mut burst_armed = false;
    let mut input_armed = false;

    loop {
        if controls.stop.load(Ordering::Relaxed) {
            break;
        }

        // Input first: a keypress the user typed reaches the guest before
        // any network wait, the property the single-thread poll loop exists
        // for.
        while let Ok(event) = input_rx.try_recv() {
            let message = match event {
                VncInput::Key { keysym, down } => client_message::key_event(keysym, down),
                VncInput::Pointer { x, y, mask } => client_message::pointer_event(x, y, mask),
            };
            transport.write_all_polling(&message)?;
            input_armed = true;
        }

        // Live rate changes, exactly as the Windows capture applies them.
        if controls.rate_dirty.load(Ordering::Acquire) {
            let fps = f64::from_bits(controls.fps_bits.load(Ordering::Relaxed)).max(1.0);
            period = Duration::from_secs_f64(1.0 / fps);
            let vbv = f64::from(controls.vbv_multiplier_milli.load(Ordering::Relaxed)) / 1000.0;
            encoder.update_rate(controls.bitrate_kbps.load(Ordering::Relaxed), vbv, fps);
            controls.rate_dirty.store(false, Ordering::Release);
        }
        if controls.tunables_dirty.load(Ordering::Acquire) {
            pending_tunables = controls.take_tunables();
        }
        if let Some(tunables) = pending_tunables.take() {
            encoder.update_tunables(&tunables);
        }

        // Network: read whatever arrived and parse whole messages out of it.
        match transport.read_poll(reader.space()) {
            Ok(0) => return Err("the VNC server closed the connection".to_string()),
            Ok(n) => {
                idle = false;
                reader.filled(n);
                for message in reader.messages()? {
                    match message {
                        ServerMessage::FramebufferUpdate { rects } => {
                            let mut damage = false;
                            for decoded in rects {
                                match decoded {
                                    DecodedRect::Pixels { rect, pixels } => {
                                        blit(
                                            &mut framebuffer,
                                            reader.width,
                                            reader.height,
                                            rect,
                                            &pixels,
                                        )?;
                                        dirty = true;
                                        damage = true;
                                    }
                                    DecodedRect::DesktopSize { w, h } => {
                                        println!(
                                            "[VNC] Framebuffer resized to {w}x{h}; re-encoding at the new size"
                                        );
                                        framebuffer = vec![0u8; w as usize * h as usize * 4];
                                        encoder = Encoder::new(w, h, &settings);
                                        reader = FrameReader::new(w as usize, h as usize);
                                        controls.record_geometry(w, h);
                                        dirty = true;
                                        damage = true;
                                        transport.write_all_polling(
                                            &client_message::framebuffer_update_request(
                                                false, w, h,
                                            ),
                                        )?;
                                    }
                                    DecodedRect::Cursor { rect, pixels, mask } => {
                                        emit_cursor(&rect, &pixels, &mask);
                                    }
                                    DecodedRect::CopyRect { rect, src_x, src_y } => {
                                        copy_rect(
                                            &mut framebuffer,
                                            reader.width,
                                            reader.height,
                                            rect,
                                            src_x,
                                            src_y,
                                        )?;
                                        dirty = true;
                                        damage = true;
                                    }
                                }
                            }
                            if damage {
                                last_damage = Instant::now();
                                recent_updates.push_back(last_damage);
                                while recent_updates
                                    .front()
                                    .is_some_and(|t| last_damage.duration_since(*t) > STALL_QUIET)
                                {
                                    recent_updates.pop_front();
                                }
                                if recent_updates.len() >= 3 {
                                    burst_armed = true;
                                }
                            }
                            // Ask for the next round the moment this one is
                            // consumed: the server pushes only changes, so
                            // this is the continuous-update pattern classic
                            // clients use, not a poll flood.
                            transport.write_all_polling(
                                &client_message::framebuffer_update_request(
                                    true,
                                    reader.width as u16,
                                    reader.height as u16,
                                ),
                            )?;
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => idle = true,
            Err(e) => return Err(format!("VNC read: {e}")),
        }

        // Stall repair: one non-incremental request when updates stop after
        // activity (see `stall_force_due`), rate-limited inside it.
        let now = Instant::now();
        if stall_force_due(last_damage, last_force, burst_armed, input_armed, now) {
            println!(
                "[VNC] No framebuffer damage for {}s; requesting a full frame",
                now.duration_since(last_damage).as_secs()
            );
            transport.write_all_polling(&client_message::framebuffer_update_request(
                false,
                reader.width as u16,
                reader.height as u16,
            ))?;
            last_force = Some(now);
            burst_armed = false;
            input_armed = false;
            recent_updates.clear();
        }

        // Encode on the frame pace: an update decodes immediately, the
        // encoder sees it at most once per period, and a still screen sends
        // nothing.
        let force_idr = controls.force_idr.swap(false, Ordering::Relaxed);
        if dirty || force_idr {
            let now = Instant::now();
            if now >= next_frame {
                next_frame = now + period;
                dirty = false;
                let stripes = encoder.encode(&framebuffer, force_idr);
                if !stripes.is_empty() {
                    on_frame(stripes);
                }
            }
        }

        // The idle breather: 1 ms keeps the loop responsive to input and
        // rate changes while costing nothing on a still screen.
        if idle {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    transport.shutdown();
    println!("[VNC] Capture stopped");
    Ok(())
}

/// The full RFB handshake: version, security, and nothing else — the client
/// messages follow in `run_capture`, where the shared flag and the pixel
/// format order themselves around `ServerInit`.
fn handshake(transport: &mut Transport, _settings: &CaptureSettings) -> Result<(), String> {
    read_version(transport)?;
    transport.write_all_blocking(CLIENT_VERSION)?;
    negotiate_security(transport)?;
    Ok(())
}

/// A parsed RFB server-to-client message this client serves.
enum ServerMessage {
    /// One `FramebufferUpdate`: every rect decoded. Only Raw and CopyRect
    /// rects and the DesktopSize and Cursor pseudo rects arrive — the
    /// encodings list asked for exactly those, and anything else is a server
    /// bug worth refusing loudly.
    FramebufferUpdate { rects: Vec<DecodedRect> },
}

/// One RFB rectangle: its position and size in framebuffer pixels, the
/// geometry the head of every rect in a `FramebufferUpdate` carries.
struct Rect {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
}

enum DecodedRect {
    /// Raw pixel data for one rect: its `w*h` BGRA quads, ready to blit.
    Pixels { rect: Rect, pixels: Vec<u8> },
    /// The DesktopSize pseudo rect: the framebuffer changed size, no pixels.
    DesktopSize { w: u16, h: u16 },
    /// One Cursor pseudo rect: the header's x/y are the hotspot, w/h the
    /// cursor's size, then `w*h` BGRA pixels and the `ceil(w/8)*h`-byte mask.
    Cursor {
        rect: Rect,
        pixels: Vec<u8>,
        mask: Vec<u8>,
    },
    /// One CopyRect rect: copy the `rect`-sized block at (`src_x`, `src_y`)
    /// in the framebuffer to the rect's own position — a moved window or a
    /// scrolled pane as four payload bytes instead of the pixels again.
    CopyRect { rect: Rect, src_x: u16, src_y: u16 },
}

/// The incremental message reader: bytes accumulate until whole RFB messages
/// can be parsed out of them, whatever way the network chose to split them.
struct FrameReader {
    buf: Vec<u8>,
    consumed: usize,
    width: usize,
    height: usize,
    /// The one zlib stream every ZRLE rect of this connection continues,
    /// created lazily at the first ZRLE rect and fed rect by rect: the
    /// encoder sync-flushes per rect but never resets the stream.
    zlib: Option<flate2::Decompress>,
}

impl FrameReader {
    fn new(width: usize, height: usize) -> Self {
        Self {
            buf: Vec::new(),
            consumed: 0,
            width,
            height,
            zlib: None,
        }
    }

    /// Writeable space at the end of the buffer, grown when the last read
    /// used all of it. A full read does not mean a full message: unparsed bytes
    /// stay in place until `messages` finds the end of their RFB update.
    fn space(&mut self) -> &mut [u8] {
        if self.consumed == 0 {
            self.buf.clear();
        }
        let need = 64 * 1024;
        if self.buf.len() < self.consumed + need {
            self.buf.resize(self.consumed + need, 0);
        }
        &mut self.buf[self.consumed..]
    }

    fn filled(&mut self, n: usize) {
        self.consumed += n;
    }

    /// Parse every whole message buffered so far, leaving the tail.
    fn messages(&mut self) -> Result<Vec<ServerMessage>, String> {
        let mut out = Vec::new();
        let data = &self.buf[..self.consumed];
        let mut at = 0usize;
        while at < data.len() {
            let remaining = &data[at..];
            if remaining.is_empty() {
                break;
            }
            match remaining[0] {
                0 => {
                    // FramebufferUpdate: 1 pad, u16 nrects, then rects.
                    if remaining.len() < 4 {
                        break;
                    }
                    let nrects = u16::from_be_bytes([remaining[2], remaining[3]]) as usize;
                    // Completeness scan first, with no side effects: a ZRLE
                    // rect advances the connection's one zlib stream, so
                    // decoding one rect and then finding a later rect still
                    // in flight would decode it twice on the retry.
                    {
                        let mut scan_at = 4usize;
                        let mut complete = true;
                        for _ in 0..nrects {
                            if remaining.len() < scan_at + 12 {
                                complete = false;
                                break;
                            }
                            let head = &remaining[scan_at..scan_at + 12];
                            let (w, h) = (
                                u16::from_be_bytes([head[4], head[5]]),
                                u16::from_be_bytes([head[6], head[7]]),
                            );
                            let encoding =
                                i32::from_be_bytes([head[8], head[9], head[10], head[11]]);
                            let payload = match encoding {
                                -223 => 0,
                                -239 => {
                                    if w > 1024 || h > 1024 {
                                        return Err(format!(
                                            "VNC: cursor {w}x{h} exceeds the largest cursor \
                                             this client accepts"
                                        ));
                                    }
                                    let (cw, ch) = (w as usize, h as usize);
                                    cw * ch * 4 + cw.div_ceil(8) * ch
                                }
                                1 => 4,
                                16 => {
                                    if remaining.len() < scan_at + 16 {
                                        complete = false;
                                        break;
                                    }
                                    4 + u32::from_be_bytes([
                                        remaining[scan_at + 12],
                                        remaining[scan_at + 13],
                                        remaining[scan_at + 14],
                                        remaining[scan_at + 15],
                                    ]) as usize
                                }
                                0 => w as usize * h as usize * 4,
                                other => {
                                    return Err(format!(
                                        "VNC: the server sent encoding {other}, which this \
                                         client did not request (it asks for ZRLE, Raw, and CopyRect)"
                                    ));
                                }
                            };
                            if remaining.len() < scan_at + 12 + payload {
                                complete = false;
                                break;
                            }
                            scan_at += 12 + payload;
                        }
                        if !complete {
                            break;
                        }
                    }
                    let mut rects = Vec::with_capacity(nrects);
                    let mut at_rect = 4usize;
                    let mut complete = true;
                    for _ in 0..nrects {
                        // Rect head: x, y, w, h, encoding = 12 bytes.
                        if remaining.len() < at_rect + 12 {
                            complete = false;
                            break;
                        }
                        let head = &remaining[at_rect..at_rect + 12];
                        let (x, y) = (
                            u16::from_be_bytes([head[0], head[1]]),
                            u16::from_be_bytes([head[2], head[3]]),
                        );
                        let (w, h) = (
                            u16::from_be_bytes([head[4], head[5]]),
                            u16::from_be_bytes([head[6], head[7]]),
                        );
                        let encoding = i32::from_be_bytes([head[8], head[9], head[10], head[11]]);
                        if encoding == -223 {
                            // DesktopSize: no payload.
                            rects.push(DecodedRect::DesktopSize { w, h });
                            at_rect += 12;
                            continue;
                        }
                        if encoding == -239 {
                            // Cursor: hotspot in the header, then the pixels
                            // and the bitmask. A cursor larger than this is a
                            // server bug (or a desync), never a client crash.
                            if w > 1024 || h > 1024 {
                                return Err(format!(
                                    "VNC: cursor {w}x{h} exceeds the largest cursor \
                                     this client accepts"
                                ));
                            }
                            let (cw, ch) = (w as usize, h as usize);
                            let bytes = cw * ch * 4 + cw.div_ceil(8) * ch;
                            if remaining.len() < at_rect + 12 + bytes {
                                complete = false;
                                break;
                            }
                            let at = at_rect + 12;
                            rects.push(DecodedRect::Cursor {
                                rect: Rect { x, y, w, h },
                                pixels: remaining[at..at + cw * ch * 4].to_vec(),
                                mask: remaining[at + cw * ch * 4..at + bytes].to_vec(),
                            });
                            at_rect += 12 + bytes;
                            continue;
                        }
                        if encoding == 1 {
                            // CopyRect: source x/y follow the header.
                            if remaining.len() < at_rect + 12 + 4 {
                                complete = false;
                                break;
                            }
                            let src = &remaining[at_rect + 12..at_rect + 16];
                            rects.push(DecodedRect::CopyRect {
                                rect: Rect { x, y, w, h },
                                src_x: u16::from_be_bytes([src[0], src[1]]),
                                src_y: u16::from_be_bytes([src[2], src[3]]),
                            });
                            at_rect += 12 + 4;
                            continue;
                        }
                        if encoding == 16 {
                            // ZRLE: a U32 compressed length, then that many
                            // bytes of the connection's one zlib stream (the
                            // encoder sync-flushes per rect but the stream
                            // itself continues across rects).
                            if remaining.len() < at_rect + 16 {
                                complete = false;
                                break;
                            }
                            let len = u32::from_be_bytes([
                                remaining[at_rect + 12],
                                remaining[at_rect + 13],
                                remaining[at_rect + 14],
                                remaining[at_rect + 15],
                            ]) as usize;
                            if remaining.len() < at_rect + 16 + len {
                                complete = false;
                                break;
                            }
                            let input = &remaining[at_rect + 16..at_rect + 16 + len];
                            // The segment is fully buffered (its length
                            // precedes it), so inflate it whole first; empty
                            // None calls afterwards drain any last block the
                            // encoder held back. (A Sync push here would
                            // disturb the persistent stream for the next rect.)
                            let mut plain = Vec::new();
                            let mut consumed = 0usize;
                            let dz = self
                                .zlib
                                .get_or_insert_with(|| flate2::Decompress::new(true));
                            // Feed the stream through a fixed scratch window:
                            // decompress_vec will not emit a sync-flushed
                            // segment at all, and a too-small window errors,
                            // where the same calls at 32 KiB (what flate2's
                            // ZlibDecoder uses) produce the whole segment.
                            let mut scratch = vec![0u8; 32 * 1024];
                            // Decompress the whole segment first, then parse
                            // tiles once: re-parsing after every chunk makes a
                            // full-frame rect quadratic in its tile count.
                            while consumed < input.len() {
                                let (before_in, before_out) = (dz.total_in(), dz.total_out());
                                let status = dz
                                    .decompress(
                                        &input[consumed..],
                                        &mut scratch,
                                        flate2::FlushDecompress::None,
                                    )
                                    .map_err(|e| format!("VNC: ZRLE inflate failed: {e}"))?;
                                consumed += (dz.total_in() - before_in) as usize;
                                let produced = (dz.total_out() - before_out) as usize;
                                plain.extend_from_slice(&scratch[..produced]);
                                if status == flate2::Status::StreamEnd {
                                    break;
                                }
                                if dz.total_in() == before_in && produced == 0 {
                                    break;
                                }
                            }
                            let pixels = loop {
                                if let Some(pixels) =
                                    try_decode_zrle_tiles(&plain, w as usize, h as usize)?
                                {
                                    break pixels;
                                }
                                let before_out = dz.total_out();
                                dz.decompress(&[], &mut scratch, flate2::FlushDecompress::None)
                                    .map_err(|e| format!("VNC: ZRLE inflate failed: {e}"))?;
                                let produced = (dz.total_out() - before_out) as usize;
                                plain.extend_from_slice(&scratch[..produced]);
                                if produced == 0 {
                                    return Err("VNC: ZRLE rect truncated".to_string());
                                }
                            };
                            rects.push(DecodedRect::Pixels {
                                rect: Rect { x, y, w, h },
                                pixels,
                            });
                            at_rect += 16 + len;
                            continue;
                        }
                        if encoding != 0 {
                            return Err(format!(
                                "VNC: the server sent encoding {encoding}, which this \
                                 client did not request (it asks for ZRLE, Raw, and CopyRect)"
                            ));
                        }
                        let bytes = w as usize * h as usize * 4;
                        if remaining.len() < at_rect + 12 + bytes {
                            complete = false;
                            break;
                        }
                        let pixels = remaining[at_rect + 12..at_rect + 12 + bytes].to_vec();
                        rects.push(DecodedRect::Pixels {
                            rect: Rect { x, y, w, h },
                            pixels,
                        });
                        at_rect += 12 + bytes;
                    }
                    if !complete {
                        break;
                    }
                    out.push(ServerMessage::FramebufferUpdate { rects });
                    at += at_rect;
                }
                other => {
                    return Err(format!(
                        "VNC: the server sent message type {other}, which this client \
                         did not ask for"
                    ));
                }
            }
        }
        // Move the unparsed tail to the front.
        self.buf.copy_within(at..self.consumed, 0);
        self.consumed -= at;
        Ok(out)
    }
}

/// Blit one raw rect into the framebuffer. A rect running past the
/// framebuffer is a server bug (or a resize race) — clipped, never a panic.
fn blit(
    framebuffer: &mut [u8],
    fb_width: usize,
    fb_height: usize,
    rect: Rect,
    pixels: &[u8],
) -> Result<(), String> {
    let (x, y, w, h) = (
        rect.x as usize,
        rect.y as usize,
        rect.w as usize,
        rect.h as usize,
    );
    if x >= fb_width || y >= fb_height {
        return Err(format!(
            "VNC: a rect at {x},{y} falls outside the {fb_width}x{fb_height} framebuffer"
        ));
    }
    let width = w.min(fb_width - x);
    let height = h.min(fb_height - y);
    let row_bytes = width * 4;
    for row in 0..height {
        let source = &pixels[row * w * 4..row * w * 4 + row_bytes];
        let target_start = (y + row) * fb_width * 4 + x * 4;
        framebuffer[target_start..target_start + row_bytes].copy_from_slice(source);
    }
    Ok(())
}

/// Copy one framebuffer block onto another position, for a CopyRect rect.
/// Clipped like [`blit`], and staged through a scratch copy so overlapping
/// source and destination cannot smear each other row by row.
fn copy_rect(
    framebuffer: &mut [u8],
    fb_width: usize,
    fb_height: usize,
    rect: Rect,
    src_x: u16,
    src_y: u16,
) -> Result<(), String> {
    let (dx, dy) = (rect.x as usize, rect.y as usize);
    let (sx, sy) = (src_x as usize, src_y as usize);
    if dx >= fb_width || dy >= fb_height || sx >= fb_width || sy >= fb_height {
        return Err(format!(
            "VNC: a copy from ({sx},{sy}) to ({dx},{dy}) falls outside the \
             {fb_width}x{fb_height} framebuffer"
        ));
    }
    let width = (rect.w as usize).min(fb_width - sx).min(fb_width - dx);
    let height = (rect.h as usize).min(fb_height - sy).min(fb_height - dy);
    if width == 0 || height == 0 {
        return Ok(());
    }
    let row = width * 4;
    let mut staged = Vec::with_capacity(row * height);
    for r in 0..height {
        let at = ((sy + r) * fb_width + sx) * 4;
        staged.extend_from_slice(&framebuffer[at..at + row]);
    }
    for r in 0..height {
        let at = ((dy + r) * fb_width + dx) * 4;
        framebuffer[at..at + row].copy_from_slice(&staged[r * row..r * row + row]);
    }
    Ok(())
}

/// Whether `plain[at..]` holds `n` more bytes.
fn zrle_need(plain: &[u8], at: usize, n: usize) -> bool {
    plain.len() >= at + n
}

/// Decode one ZRLE rect's decompressed bytes into BGRA quads, tile by tile
/// (64×64, edges smaller), following TigerVNC's decoder: a mode byte whose
/// low seven bits size the palette (three bytes per entry in this client's
/// little-endian 24-bit format) and whose top bit selects RLE over packed
/// indices; a one-colour palette fills the tile outright. `Ok(None)` where
/// the bytes end mid-rect — the caller decompresses more and retries.
fn try_decode_zrle_tiles(
    plain: &[u8],
    width: usize,
    height: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut pixels = vec![0u8; width * height * 4];
    let mut at = 0usize;
    for ty in (0..height).step_by(64) {
        let th = (height - ty).min(64);
        for tx in (0..width).step_by(64) {
            let tw = (width - tx).min(64);
            let put = |pixels: &mut [u8], col: usize, row: usize, bgra: [u8; 4]| {
                let o = ((ty + row) * width + tx + col) * 4;
                pixels[o..o + 4].copy_from_slice(&bgra);
            };
            let Some(mode) = plain.get(at).copied() else {
                return Ok(None);
            };
            at += 1;
            let rle = mode & 128 != 0;
            let pal_size = (mode & 127) as usize;
            if !zrle_need(plain, at, pal_size * 3) {
                return Ok(None);
            }
            let mut palette = Vec::with_capacity(pal_size);
            for _ in 0..pal_size {
                palette.push([plain[at], plain[at + 1], plain[at + 2], 0]);
                at += 3;
            }
            if pal_size == 1 {
                for row in 0..th {
                    for col in 0..tw {
                        put(&mut pixels, col, row, palette[0]);
                    }
                }
                continue;
            }
            if !rle {
                if pal_size == 0 {
                    if !zrle_need(plain, at, tw * th * 3) {
                        return Ok(None);
                    }
                    for row in 0..th {
                        for col in 0..tw {
                            let bgra = [plain[at], plain[at + 1], plain[at + 2], 0];
                            at += 3;
                            put(&mut pixels, col, row, bgra);
                        }
                    }
                } else {
                    let bppp: i32 = if pal_size > 16 {
                        8
                    } else if pal_size > 4 {
                        4
                    } else if pal_size > 2 {
                        2
                    } else {
                        1
                    };
                    for row in 0..th {
                        let (mut byte, mut nbits) = (0u8, 0i32);
                        for col in 0..tw {
                            if nbits == 0 {
                                if !zrle_need(plain, at, 1) {
                                    return Ok(None);
                                }
                                byte = plain[at];
                                at += 1;
                                nbits = 8;
                            }
                            nbits -= bppp;
                            let index =
                                ((u16::from(byte) >> nbits) & ((1u16 << bppp) - 1) & 127) as usize;
                            let bgra = palette.get(index).copied().unwrap_or([0, 0, 0, 0]);
                            put(&mut pixels, col, row, bgra);
                        }
                    }
                }
            } else {
                let total = tw * th;
                let mut filled = 0usize;
                while filled < total {
                    let (bgra, len) = if pal_size == 0 {
                        if !zrle_need(plain, at, 3) {
                            return Ok(None);
                        }
                        let bgra = [plain[at], plain[at + 1], plain[at + 2], 0];
                        at += 3;
                        let mut len = 1usize;
                        loop {
                            if !zrle_need(plain, at, 1) {
                                return Ok(None);
                            }
                            let b = plain[at];
                            at += 1;
                            len += b as usize;
                            if b != 255 {
                                break;
                            }
                        }
                        (bgra, len)
                    } else {
                        if !zrle_need(plain, at, 1) {
                            return Ok(None);
                        }
                        let mut index = plain[at] as usize;
                        at += 1;
                        let mut len = 1usize;
                        if index & 128 != 0 {
                            loop {
                                if !zrle_need(plain, at, 1) {
                                    return Ok(None);
                                }
                                let b = plain[at];
                                at += 1;
                                len += b as usize;
                                if b != 255 {
                                    break;
                                }
                            }
                        }
                        index &= 127;
                        (palette.get(index).copied().unwrap_or([0, 0, 0, 0]), len)
                    };
                    if filled + len > total {
                        return Err("VNC: ZRLE run overflows its tile".to_string());
                    }
                    for _ in 0..len {
                        put(&mut pixels, filled % tw, filled / tw, bgra);
                        filled += 1;
                    }
                }
            }
        }
    }
    Ok(Some(pixels))
}

/// Decode one ZRLE rect's decompressed bytes, refusing a truncated rect:
/// the whole-message form the reader's callers that already hold every byte
/// of the rect use.
fn decode_zrle_tiles(plain: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    try_decode_zrle_tiles(plain, width, height)?
        .ok_or_else(|| "VNC: ZRLE rect truncated".to_string())
}

/// Convenience for tests: the handshake + setup a client performs against a
/// scripted server, as one call.
#[cfg(test)]
fn connect_and_setup(stream: TcpStream, width: u16, height: u16) -> Result<(), String> {
    let mut transport = Transport::Tcp(stream);
    read_version(&mut transport)?;
    transport.write_all_blocking(CLIENT_VERSION)?;
    negotiate_security(&mut transport)?;
    transport.write_all_blocking(&[1])?; // ClientInit precedes ServerInit
    read_server_init(&mut transport)?;
    transport.write_all_blocking(&client_message::set_pixel_format())?;
    transport.write_all_blocking(&client_message::set_encodings())?;
    transport.write_all_blocking(&client_message::framebuffer_update_request(
        false, width, height,
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted VNC server for one test: performs the 3.8 handshake with a
    /// None security type, announces a framebuffer, and hands the caller the
    /// accepted stream plus what the client sent after setup.
    struct ScriptedServer {
        handle: std::thread::JoinHandle<std::io::Result<TcpStream>>,
    }

    impl ScriptedServer {
        fn spawn(width: u16, height: u16) -> (Self, TcpStream) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept()?;
                stream.set_nodelay(true).ok();
                // Version: the server greets first, then reads the client's.
                stream.write_all(b"RFB 003.008\n")?;
                let mut greeting = [0u8; 12];
                stream.read_exact(&mut greeting)?;
                assert_eq!(&greeting[..4], b"RFB ");
                // Security: exactly None.
                stream.write_all(&[1, 1])?;
                let mut chosen = [0u8; 1];
                stream.read_exact(&mut chosen)?;
                assert_eq!(chosen[0], 1);
                stream.write_all(&[0, 0, 0, 0])?;
                // ClientInit precedes ServerInit in RFB; the server holds its framebuffer
                // description until the client says whether it will share the console.
                let mut shared = [0u8; 1];
                stream.read_exact(&mut shared)?;
                assert_eq!(shared[0], 1);
                let mut init = Vec::new();
                init.extend_from_slice(&width.to_be_bytes());
                init.extend_from_slice(&height.to_be_bytes());
                init.extend_from_slice(&pixel_format());
                let name = b"test";
                init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                init.extend_from_slice(name);
                stream.write_all(&init)?;
                Ok(stream)
            });
            let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            (Self { handle }, stream)
        }

        fn join(self) -> std::io::Result<TcpStream> {
            self.handle.join().expect("server thread")
        }
    }

    #[test]
    fn handshake_and_setup_complete_the_rfb_exchange() {
        let (server, client) = ScriptedServer::spawn(64, 48);
        connect_and_setup(client, 64, 48).expect("client setup");
        let mut server = server.join().expect("server");
        // SetPixelFormat (20 bytes): type, 3 pad, then the format struct.
        let mut msg = [0u8; 20];
        server.read_exact(&mut msg).expect("SetPixelFormat");
        assert_eq!(msg[0], 0);
        assert_eq!(msg[4], 32, "bits per pixel");
        assert_eq!(msg[5], 24, "depth");
        assert_eq!(msg[6], 0, "big-endian flag: little-endian pixel values");
        assert_eq!(msg[9], 255, "red max");
        assert_eq!(msg[11], 255, "green max");
        assert_eq!(msg[14], 16, "red shift");
        // SetEncodings (5 encodings).
        let mut msg = [0u8; 24];
        server.read_exact(&mut msg).expect("SetEncodings");
        assert_eq!(msg[0], 2);
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]), 5);
        let mut encodings = [
            i32::from_be_bytes([msg[4], msg[5], msg[6], msg[7]]),
            i32::from_be_bytes([msg[8], msg[9], msg[10], msg[11]]),
            i32::from_be_bytes([msg[12], msg[13], msg[14], msg[15]]),
            i32::from_be_bytes([msg[16], msg[17], msg[18], msg[19]]),
            i32::from_be_bytes([msg[20], msg[21], msg[22], msg[23]]),
        ];
        encodings.sort_unstable();
        assert_eq!(
            encodings,
            [-239, -223, 0, 1, 16],
            "the encodings list is Cursor, DesktopSize, Raw, CopyRect, and ZRLE"
        );
        // Non-incremental update request.
        let mut msg = [0u8; 10];
        server.read_exact(&mut msg).expect("FBUR");
        assert_eq!(msg[0], 3);
        assert_eq!(msg[1], 0);
    }

    #[test]
    fn key_and_pointer_events_use_the_rfb_wire_encoding() {
        assert_eq!(
            client_message::key_event(0xffe3, true),
            [4, 1, 0, 0, 0, 0, 0xff, 0xe3]
        );
        assert_eq!(
            client_message::key_event(0xffe3, false),
            [4, 0, 0, 0, 0, 0, 0xff, 0xe3]
        );
        assert_eq!(
            client_message::pointer_event(536, 557, 1),
            [5, 1, 0x02, 0x18, 0x02, 0x2d]
        );
        assert_eq!(
            client_message::pointer_event(536, 557, 0),
            [5, 0, 0x02, 0x18, 0x02, 0x2d]
        );
    }

    #[test]
    fn raw_rects_decode_into_the_framebuffer() {
        let mut framebuffer = vec![0u8; 8 * 4 * 4];
        // One 3x2 rect at 2,1 of BGRA quads.
        let mut pixels = Vec::new();
        for i in 0..3 * 2 {
            pixels.extend_from_slice(&[(i * 7) as u8, 0, 0, 255]);
        }
        blit(
            &mut framebuffer,
            8,
            4,
            Rect {
                x: 2,
                y: 1,
                w: 3,
                h: 2,
            },
            &pixels,
        )
        .expect("blit");
        assert_eq!(framebuffer[8 * 4 + 2 * 4], 0, "first pixel's blue");
        assert_eq!(framebuffer[8 * 4 + 2 * 4 + 3], 255, "first pixel's pad");
        assert_eq!(framebuffer[2 * 8 * 4 + 4 * 4], 5 * 7, "last pixel's blue");
        // A rect running past the edge is clipped, not a panic.
        blit(
            &mut framebuffer,
            8,
            4,
            Rect {
                x: 6,
                y: 3,
                w: 8,
                h: 8,
            },
            &vec![9u8; 8 * 8 * 4],
        )
        .expect("clipped blit");
        assert_eq!(framebuffer[3 * 8 * 4 + 6 * 4], 9);
        assert_eq!(framebuffer[3 * 8 * 4 + 7 * 4], 9);
    }

    #[test]
    fn a_partial_update_waits_for_its_tail_and_a_full_one_parses() {
        let mut reader = FrameReader::new(4, 4);
        // One 2x1 raw rect at 0,0: header + 8 bytes of pixels.
        let mut update = vec![0u8, 0, 0, 1];
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&2u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&0i32.to_be_bytes());
        update.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

        // Split the update in half across two reads.
        let (head, tail) = update.split_at(update.len() / 2);
        let space = reader.space();
        space[..head.len()].copy_from_slice(head);
        reader.filled(head.len());
        assert!(
            reader.messages().expect("parse").is_empty(),
            "half an update parses to nothing"
        );
        let space = reader.space();
        space[..tail.len()].copy_from_slice(tail);
        reader.filled(tail.len());
        let messages = reader.messages().expect("parse");
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => {
                assert_eq!(rects.len(), 1);
                match &rects[0] {
                    DecodedRect::Pixels { rect, pixels } => {
                        assert_eq!((rect.x, rect.y, rect.w, rect.h), (0, 0, 2, 1));
                        assert_eq!(pixels, &[1, 2, 3, 4, 5, 6, 7, 8]);
                    }
                    _ => panic!("expected a pixel rect"),
                }
            }
        }
    }

    #[test]
    fn a_cursor_rect_parses_with_its_hotspot_pixels_and_mask() {
        let mut reader = FrameReader::new(4, 4);
        // One 2x1 cursor rect: hotspot (5, 7), encoding -239, 8 pixel bytes,
        // one mask byte with only the leftmost pixel opaque.
        let mut update = vec![0u8, 0, 0, 1];
        for value in [5u16, 7, 2, 1] {
            update.extend_from_slice(&value.to_be_bytes());
        }
        update.extend_from_slice(&(-239i32).to_be_bytes());
        update.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        update.push(0x80);
        let space = reader.space();
        space[..update.len()].copy_from_slice(&update);
        reader.filled(update.len());
        let messages = reader.messages().expect("parse");
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => match &rects[0] {
                DecodedRect::Cursor { rect, pixels, mask } => {
                    assert_eq!((rect.x, rect.y, rect.w, rect.h), (5, 7, 2, 1));
                    assert_eq!(pixels, &[1, 2, 3, 4, 5, 6, 7, 8]);
                    assert_eq!(mask, &[0x80]);
                }
                _ => panic!("expected a cursor rect"),
            },
        }
    }

    #[test]
    fn a_cursor_converts_bgra_and_mask_to_straight_rgba() {
        // Two BGRA pixels; mask 0x80 keeps only the first opaque.
        let rgba = cursor_rgba(&[10, 20, 30, 255, 40, 50, 60, 255], &[0x80], 2, 1);
        assert_eq!(rgba, [30, 20, 10, 255, 60, 50, 40, 0]);
    }

    #[test]
    fn a_copyrect_parses_and_copies_without_smearing() {
        let mut reader = FrameReader::new(4, 4);
        let mut update = vec![0u8, 0, 0, 1];
        for value in [1u16, 1, 2, 2] {
            update.extend_from_slice(&value.to_be_bytes());
        }
        update.extend_from_slice(&1i32.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        let space = reader.space();
        space[..update.len()].copy_from_slice(&update);
        reader.filled(update.len());
        let messages = reader.messages().expect("parse");
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => match &rects[0] {
                DecodedRect::CopyRect { rect, src_x, src_y } => {
                    assert_eq!((rect.x, rect.y, rect.w, rect.h), (1, 1, 2, 2));
                    assert_eq!((*src_x, *src_y), (0, 0));
                }
                _ => panic!("expected a copyrect"),
            },
        }
        // Each pixel quad holds its row-major index in every byte but pad.
        let mut framebuffer = vec![0u8; 4 * 4 * 4];
        for (i, px) in framebuffer.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = i as u8;
            px[1] = i as u8;
            px[2] = i as u8;
            px[3] = 255;
        }
        copy_rect(
            &mut framebuffer,
            4,
            4,
            Rect {
                x: 1,
                y: 1,
                w: 2,
                h: 2,
            },
            0,
            0,
        )
        .expect("copy");
        let at = |x: usize, y: usize| framebuffer[(y * 4 + x) * 4];
        assert_eq!(at(1, 1), 0);
        assert_eq!(at(2, 1), 1);
        assert_eq!(at(1, 2), 4);
        assert_eq!(at(2, 2), 5);
    }

    #[test]
    fn zrle_tiles_decode_solid_packed_and_rle() {
        // Solid: mode 1, one palette colour fills the 2x2 tile.
        assert_eq!(
            decode_zrle_tiles(&[1, 1, 2, 3], 2, 2).expect("solid"),
            [1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 0]
        );
        // Packed palette: mode 2, two colours, one bit per pixel, MSB first
        // per row: row 0 indices 01 -> 0x40, row 1 indices 10 -> 0x80.
        assert_eq!(
            decode_zrle_tiles(&[2, 10, 20, 30, 40, 50, 60, 0x40, 0x80], 2, 2).expect("packed"),
            [10, 20, 30, 0, 40, 50, 60, 0, 40, 50, 60, 0, 10, 20, 30, 0]
        );
        // Plain RLE: mode 128, one run of length 1+3 over the whole tile.
        assert_eq!(
            decode_zrle_tiles(&[128, 9, 8, 7, 3], 2, 2).expect("plain rle"),
            [9, 8, 7, 0, 9, 8, 7, 0, 9, 8, 7, 0, 9, 8, 7, 0]
        );
        // Palette RLE: mode 130 (rle, 2 colours), run marker 0x81, length 3.
        assert_eq!(
            decode_zrle_tiles(&[130, 10, 20, 30, 40, 50, 60, 0x81, 3], 2, 2).expect("palette rle"),
            [40, 50, 60, 0, 40, 50, 60, 0, 40, 50, 60, 0, 40, 50, 60, 0]
        );
        // Packed palette at eight bits per index (17 colours): one index
        // byte per pixel, including the shift that overflows in u8.
        let mut wide = vec![17u8];
        for i in 0..17u8 {
            wide.extend_from_slice(&[i, i + 100, i + 200]);
        }
        wide.extend_from_slice(&[0, 16]);
        assert_eq!(
            decode_zrle_tiles(&wide, 2, 1).expect("packed wide"),
            [0, 100, 200, 0, 16, 116, 216, 0]
        );
    }

    #[test]
    fn zrle_rects_share_one_zlib_stream_across_rects() {
        use flate2::{Compression, write::ZlibEncoder};
        use std::io::Write as _;
        // One compressor for both rects, sync-flushed between them: the wire
        // shape QEMU produces per rect.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[1, 10, 20, 30]).expect("write solid");
        enc.flush().expect("flush solid");
        let seg1 = enc.get_ref().clone();
        enc.write_all(&[0, 1, 2, 3, 4, 5, 6]).expect("write raw");
        enc.flush().expect("flush raw");
        let seg2 = enc.get_ref()[seg1.len()..].to_vec();
        assert!(
            !seg1.is_empty() && !seg2.is_empty(),
            "sync flush emits per rect"
        );
        let mut update = vec![0u8, 0, 0, 2];
        for (y, seg) in [(0u16, &seg1), (1u16, &seg2)] {
            for value in [0u16, y, 2, 1] {
                update.extend_from_slice(&value.to_be_bytes());
            }
            update.extend_from_slice(&16i32.to_be_bytes());
            update.extend_from_slice(&(seg.len() as u32).to_be_bytes());
            update.extend_from_slice(seg);
        }
        let mut reader = FrameReader::new(2, 2);
        let space = reader.space();
        space[..update.len()].copy_from_slice(&update);
        reader.filled(update.len());
        let messages = reader.messages().expect("parse");
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => {
                assert_eq!(rects.len(), 2);
                match &rects[0] {
                    DecodedRect::Pixels { pixels, .. } => {
                        assert_eq!(pixels, &[10, 20, 30, 0, 10, 20, 30, 0]);
                    }
                    _ => panic!("expected pixel rects"),
                }
                match &rects[1] {
                    DecodedRect::Pixels { pixels, .. } => {
                        assert_eq!(pixels, &[1, 2, 3, 0, 4, 5, 6, 0]);
                    }
                    _ => panic!("expected pixel rects"),
                }
            }
        }
    }

    #[test]
    fn a_zrle_rect_survives_a_split_inside_its_update() {
        use flate2::{Compression, write::ZlibEncoder};
        use std::io::Write as _;
        // Two ZRLE rects on one stream (the QEMU wire shape), split across
        // reads inside the second rect: the first read must not decompress
        // the first segment, or the retry decompresses it twice and the
        // shared stream desynchronizes.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[1, 10, 20, 30]).expect("write solid");
        enc.flush().expect("flush solid");
        let seg1 = enc.get_ref().clone();
        enc.write_all(&[0, 1, 2, 3, 4, 5, 6]).expect("write raw");
        enc.flush().expect("flush raw");
        let seg2 = enc.get_ref()[seg1.len()..].to_vec();
        let mut update = vec![0u8, 0, 0, 2];
        for (y, seg) in [(0u16, &seg1), (1u16, &seg2)] {
            for value in [0u16, y, 2, 1] {
                update.extend_from_slice(&value.to_be_bytes());
            }
            update.extend_from_slice(&16i32.to_be_bytes());
            update.extend_from_slice(&(seg.len() as u32).to_be_bytes());
            update.extend_from_slice(seg);
        }
        // Split inside the second rect's segment.
        let split = update.len() - 2;
        let (head, tail) = update.split_at(split);
        let mut reader = FrameReader::new(2, 2);
        let space = reader.space();
        space[..head.len()].copy_from_slice(head);
        reader.filled(head.len());
        assert!(
            reader.messages().expect("parse head").is_empty(),
            "half an update parses to nothing"
        );
        let space = reader.space();
        space[..tail.len()].copy_from_slice(tail);
        reader.filled(tail.len());
        let messages = reader.messages().expect("parse whole");
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => {
                assert_eq!(rects.len(), 2);
                match &rects[0] {
                    DecodedRect::Pixels { pixels, .. } => {
                        assert_eq!(pixels, &[10, 20, 30, 0, 10, 20, 30, 0]);
                    }
                    _ => panic!("expected pixel rects"),
                }
                match &rects[1] {
                    DecodedRect::Pixels { pixels, .. } => {
                        assert_eq!(pixels, &[1, 2, 3, 0, 4, 5, 6, 0]);
                    }
                    _ => panic!("expected pixel rects"),
                }
            }
        }
    }

    #[test]
    fn a_stall_after_activity_is_repaired_once_and_rate_limited() {
        let now = Instant::now();
        let at = |ago: Duration| now - ago;
        // Quiet for a second after a burst: repair.
        assert!(stall_force_due(
            at(Duration::from_secs(2)),
            None,
            true,
            false,
            now
        ));
        // Quiet for a second with no burst and no input: an idle screen is
        // left alone.
        assert!(!stall_force_due(
            at(Duration::from_secs(2)),
            None,
            false,
            false,
            now
        ));
        // Input arms the same repair.
        assert!(stall_force_due(
            at(Duration::from_secs(2)),
            None,
            false,
            true,
            now
        ));
        // Still receiving updates: no repair however armed.
        assert!(!stall_force_due(
            at(Duration::from_millis(200)),
            None,
            true,
            true,
            now
        ));
        // A repair just went out: rate-limited even though still quiet.
        assert!(!stall_force_due(
            at(Duration::from_secs(2)),
            Some(at(Duration::from_secs(2))),
            true,
            true,
            now
        ));
        // Fifteen quiet seconds force a repair with nothing armed.
        assert!(stall_force_due(
            at(Duration::from_secs(20)),
            None,
            false,
            false,
            now
        ));
    }

    #[test]
    fn a_full_read_does_not_discard_an_unfinished_update() {
        let mut reader = FrameReader::new(128, 128);
        let mut update = vec![0u8, 0, 0, 1];
        for value in [0u16, 0, 128, 128] {
            update.extend_from_slice(&value.to_be_bytes());
        }
        update.extend_from_slice(&0i32.to_be_bytes());
        let pixel_bytes = 128 * 128 * 4;
        update.resize(update.len() + pixel_bytes, 0x5a);

        let (head, tail) = update.split_at(64 * 1024);
        let space = reader.space();
        space[..head.len()].copy_from_slice(head);
        reader.filled(head.len());
        assert!(reader.messages().expect("partial update").is_empty());
        let space = reader.space();
        space[..tail.len()].copy_from_slice(tail);
        reader.filled(tail.len());
        let messages = reader
            .messages()
            .expect("the full read preserved the unfinished update");
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => {
                assert_eq!(rects.len(), 1);
                match &rects[0] {
                    DecodedRect::Pixels { rect, pixels } => {
                        assert_eq!((rect.x, rect.y, rect.w, rect.h), (0, 0, 128, 128));
                        assert_eq!(pixels.len(), pixel_bytes);
                        assert!(pixels.iter().all(|byte| *byte == 0x5a));
                    }
                    _ => panic!("expected a pixel rect"),
                }
            }
        }
    }

    #[test]
    fn a_white_vnc_frame_stays_white_through_h264_encoding() {
        const WIDTH: u16 = 64;
        const HEIGHT: u16 = 64;
        let mut settings = CaptureSettings {
            width: i32::from(WIDTH),
            height: i32::from(HEIGHT),
            codec: Codec::H264,
            video_bitrate_kbps: 8_000,
            target_fps: 60.0,
            ..Default::default()
        };
        settings.use_cpu = true;
        let mut encoder = Encoder::new(WIDTH, HEIGHT, &settings);
        let source = vec![u8::MAX; WIDTH as usize * HEIGHT as usize * 4];
        let frames = encoder.encode(&source, true);
        assert!(!frames.is_empty());
        use crate::encoders::codec::VIDEO_HEADER_LEN;
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let mut decoder = VideoDecoder::new(Codec::H264).expect("decoder");
        for frame in frames {
            assert!(
                decoder
                    .decode(&frame.data[VIDEO_HEADER_LEN..])
                    .expect("decode")
            );
        }
        let shown = decoder.frame().expect("decoded frame");
        let mut total = 0usize;
        for y in 0..usize::from(HEIGHT) {
            let start = y * shown.y_stride;
            let row = &shown.y[start..start + usize::from(WIDTH)];
            total += row.iter().map(|value| usize::from(*value)).sum::<usize>();
        }
        let mean = total / (usize::from(WIDTH) * usize::from(HEIGHT));
        assert!(
            mean > 100,
            "the white framebuffer decoded with mean luma {mean}"
        );
    }

    #[test]
    fn a_desktop_size_rect_resizes_without_pixels() {
        let mut reader = FrameReader::new(4, 4);
        let mut update = vec![0u8, 0, 0, 1];
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&80u16.to_be_bytes());
        update.extend_from_slice(&60u16.to_be_bytes());
        update.extend_from_slice(&(-223i32).to_be_bytes());
        let space = reader.space();
        space[..update.len()].copy_from_slice(&update);
        reader.filled(update.len());
        let messages = reader.messages().expect("parse");
        match &messages[0] {
            ServerMessage::FramebufferUpdate { rects } => match &rects[0] {
                DecodedRect::DesktopSize { w, h } => assert_eq!((*w, *h), (80, 60)),
                _ => panic!("expected a desktop size"),
            },
        }
    }

    #[test]
    fn an_unrequested_encoding_is_refused_not_decoded() {
        let mut reader = FrameReader::new(4, 4);
        // A 2x1 rect with encoding 5 (Hextile), which was never requested.
        let mut update = vec![0u8, 0, 0, 1];
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&0u16.to_be_bytes());
        update.extend_from_slice(&2u16.to_be_bytes());
        update.extend_from_slice(&1u16.to_be_bytes());
        update.extend_from_slice(&5i32.to_be_bytes());
        update.extend_from_slice(&[0u8; 8]);
        let space = reader.space();
        space[..update.len()].copy_from_slice(&update);
        reader.filled(update.len());
        assert!(reader.messages().is_err(), "Hextile is refused loudly");
    }

    #[test]
    fn websocket_frames_round_trip_masked_out_and_plain_in() {
        // A fake ws server: answer the upgrade, send one binary frame, read
        // the client's masked frame back.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept()?;
            use std::io::{Read, Write};
            // The client's upgrade request head, read and discarded: the
            // frames the test checks come after it on the same stream.
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                stream.read_exact(&mut byte)?;
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\n\
                  Upgrade: websocket\r\n\
                  Connection: Upgrade\r\n\
                  Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
                  \r\n",
            )?;
            // One FIN binary frame, unmasked, payload "hello".
            stream.write_all(&[0x82, 0x05, b'h', b'e', b'l', b'l', b'o'])?;
            // Read the client's frame: header, then the masked payload.
            let mut header = [0u8; 2];
            stream.read_exact(&mut header)?;
            assert_eq!(header[0] & 0x0F, 0x2, "binary frame");
            assert!(header[1] & 0x80 != 0, "client frames are masked");
            let len = (header[1] & 0x7F) as usize;
            let mut mask = [0u8; 4];
            stream.read_exact(&mut mask)?;
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload)?;
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
            assert_eq!(payload, b"ping");
            Ok::<(), std::io::Error>(())
        });
        let mut ws =
            WsClient::connect(&format!("127.0.0.1:{port}/console/vnc")).expect("ws connect");
        let mut out = [0u8; 16];
        let n = ws.read_poll(&mut out).expect("read");
        assert_eq!(&out[..n], b"hello");
        let frame = ws.build_frame(b"ping");
        ws.stream.write_all(&frame).expect("write");
        server.join().expect("server thread").expect("server io");
    }

    #[test]
    fn unsupported_url_schemes_are_refused_honestly() {
        assert!(Transport::connect("https://host/vnc").is_err());
        assert!(Transport::connect("no-scheme").is_err());
        assert!(Transport::connect("tcp://no-port").is_err());
    }
}
