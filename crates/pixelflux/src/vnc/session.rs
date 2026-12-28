/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session with the server: connect, shake hands, and read what it sends for as long as the
//! capture runs, connecting again when the connection is lost.
//!
//! A server that cannot be reached is a machine that is not up yet, one that restarts, or a network
//! that comes back. So it is tried again for as long as the capture runs, the first connection as
//! any later one: half a second apart at first and up to [`MAX_BACKOFF`], the wait starting over
//! once a connection held for a while, with the last picture on screen where there was one. A
//! refusal that would be the same every time ([`Failure::Login`], [`Failure::Certificate`],
//! [`Failure::Refused`]) ends the capture with the server's reason, which is the start's answer
//! where it is the first. So does a server that turns
//! the client away before a connection ever stood ([`Failure::TurnedAway`]): it may hold the
//! address off for passwords it refused before, and an attempt nobody asked for would add to them.
//! Once one stood, the login was right, and the server is only busy.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::clipboard::{self, Told};
use super::framebuffer::Framebuffer;
use super::handshake::{self, Credentials, Demand, Failure, Init};
use super::message::{self, After, Event, Reader};
use super::transport::{Both, Incoming, Outgoing, Target};
use super::writer::{self, Outbound, Peer};
use super::{Controls, Pointer, Spaced, Trouble, cursor, lock};

/// The first wait before connecting again, doubled by each failure.
pub const MIN_BACKOFF: Duration = Duration::from_millis(500);
/// The longest wait before connecting again.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long a connection has to hold for the wait to start over.
const SETTLED: Duration = Duration::from_secs(10);
/// How many changes within [`BUSY_WINDOW`] make a picture that is changing.
const BUSY_CHANGES: usize = 3;
const BUSY_WINDOW: Duration = Duration::from_secs(1);

/// Run the session until the capture stops, telling `started` whether the first attempt was refused.
pub fn run(controls: &Arc<Controls>, target: &Target, started: &Sender<Result<(), String>>) {
    let _report = crate::report::enter(&controls.report);
    let mut backoff = MIN_BACKOFF;
    let mut established = false;
    let mut demand = controls.trust.demanded().then_some(Demand::Certificate);
    if demand.is_none() && !controls.username.is_empty() {
        demand = Some(Demand::Username);
    }
    while !controls.stopped() {
        let since = Instant::now();
        let failure = match connect(controls, target, demand) {
            Ok((from, to, init, fb)) => {
                // A weak login is for a server that has nothing better, as this one has.
                let weak = controls.weak_login && demand == Some(Demand::Username);
                if from.encrypted() && (demand.is_none() || weak) {
                    demand = Some(Demand::Before);
                }
                cursor::arrow(controls);
                println!(
                    "[VNC] Capturing {target} ({:?}), {}x{}",
                    init.name,
                    fb.width(),
                    fb.height()
                );
                controls.set_error(None);
                controls.set_trouble(None);
                // The last server's word on them, and this one gave none yet.
                controls.key_numbers.store(false, Ordering::Relaxed);
                *lock(&controls.pointer) = Pointer::default();
                // Open before the start is told, so what its caller sends at once is taken. The
                // encodings go first, with a request for every pixel.
                controls.outbox.open();
                controls.outbox.push(Outbound::Encodings);
                controls.ask_size(None);
                let _ = started.send(Ok(()));
                established = true;
                Failure::Lost(serve(controls, from, to, &init, fb))
            }
            Err(failure) => failure,
        };
        controls.outbox.cut();
        if controls.stopped() {
            break;
        }
        let why = format!("VNC server {target}: {}", failure.reason());
        let over = match failure {
            Failure::Lost(_) | Failure::Anonymous => false,
            Failure::TurnedAway(_) => !established,
            _ => true,
        };
        if over {
            controls.set_trouble(Some(Trouble::from(&failure)));
            eprintln!("[VNC] capture error: {why}");
            controls.fail(why.clone());
            let _ = started.send(Err(why));
            break;
        }
        if since.elapsed() >= SETTLED {
            backoff = MIN_BACKOFF;
        }
        eprintln!(
            "[VNC] {why}; connecting again in {:.1} s",
            backoff.as_secs_f64()
        );
        controls.set_error(Some(why));
        controls.set_trouble(Some(Trouble::Away));
        let _ = started.send(Ok(()));
        controls.rest(backoff);
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
    cursor::forget(controls);
}

/// A connection whose handshake is done, with what the server said in it.
type Opened = (Incoming, Outgoing, Init, Framebuffer);

/// Connect and shake hands, up to the server's first word on its framebuffer. A server whose
/// VeNCrypt this client cannot use is connected to again for what else it offers, since a security
/// type once picked is final; with a `demand` for encryption that is refused.
fn connect(
    controls: &Arc<Controls>,
    target: &Target,
    demand: Option<Demand>,
) -> Result<Opened, Failure> {
    match open(controls, target, demand, true) {
        Err(why @ Failure::Anonymous) => {
            if demand.is_none() {
                println!("[VNC] {}, so nothing is encrypted", why.reason());
            }
            open(controls, target, demand, false)
        }
        opened => opened,
    }
}

fn open(
    controls: &Arc<Controls>,
    target: &Target,
    demand: Option<Demand>,
    vencrypt: bool,
) -> Result<Opened, Failure> {
    let connection = target.connect(&controls.trust, |switch| {
        controls.outbox.hold(switch);
        // A stop between the last look and the hold found no connection to cut.
        if controls.stopped() {
            controls.outbox.cut();
        }
    })?;
    let pongs = controls.clone();
    let (mut from, mut to) = connection.split(move |payload| {
        if pongs.outbox.push(Outbound::Pong(payload.clone())) {
            Ok(())
        } else {
            Err(payload)
        }
    });
    let init = handshake::open(
        &mut Both {
            from: &mut from,
            to: &mut to,
            target,
            trust: &controls.trust,
        },
        &Credentials {
            username: &controls.username,
            password: controls.password.reveal(),
            encrypted: demand,
            vencrypt,
            weak_login: controls.weak_login,
        },
    )?;
    from.established();
    let fb = Framebuffer::new(init.width, init.height)?;
    Ok((from, to, init, fb))
}

/// Read the server's messages until the connection ends, and why it did, writing what the outbox
/// took since it was opened.
fn serve(
    controls: &Arc<Controls>,
    mut from: Incoming,
    mut to: Outgoing,
    init: &Init,
    fb: Framebuffer,
) -> String {
    let peer = Arc::new(Peer::named(&init.name));
    peer.set_size(fb.width(), fb.height());
    peer.changed_ns
        .store(crate::clock::now_ns(), Ordering::Relaxed);
    let mut first = message::set_pixel_format();
    if init.utf8_clipboard {
        peer.clipboard().utf8 = true;
        first.extend(clipboard::TAKES_UTF8);
    }
    if let Err(e) = std::io::Write::write_all(&mut to, &first) {
        return format!("write: {e}");
    }
    let writer = {
        let (controls, peer, heard) = (controls.clone(), peer.clone(), from.heard());
        thread::Builder::new()
            .name("vnc-writer".into())
            .spawn(move || {
                let draws_cursor = || !controls.capture_cursor.load(Ordering::Relaxed);
                writer::run(&controls.outbox, &mut to, &peer, heard, draws_cursor)
            })
    };
    let writer = match writer {
        Ok(writer) => writer,
        Err(e) => return format!("cannot start a thread: {e}"),
    };
    let ended = read(controls, &mut from, &peer, Reader::new(fb));
    controls.outbox.cut();
    // The writer's own reason came first where it has one: its cut is what ended the read.
    writer.join().ok().flatten().unwrap_or(ended)
}

/// Read messages into the framebuffer and publish it, up to the error that ends the connection.
fn read(controls: &Controls, from: &mut Incoming, peer: &Peer, mut reader: Reader) -> String {
    let mut changes: VecDeque<i64> = VecDeque::with_capacity(BUSY_CHANGES);
    let mut size = (reader.fb.width(), reader.fb.height());
    let mut said = Spaced::default();
    loop {
        if controls.stopped() {
            return "stopped".to_string();
        }
        let after = match reader.read(from, &mut |event| tell(controls, peer, event)) {
            Ok(after) => after,
            Err(why) => return why,
        };
        let After::Update { whole } = after else {
            continue;
        };
        let now_size = (reader.fb.width(), reader.fb.height());
        if now_size != size {
            if said.may(Instant::now()) {
                println!(
                    "[VNC] The server's framebuffer is {}x{} now, from {}x{}",
                    now_size.0, now_size.1, size.0, size.1
                );
            }
            size = now_size;
            peer.set_size(size.0, size.1);
            lock(&controls.pointer).fit(size);
            if peer.continuous() {
                controls.outbox.push(Outbound::Continuous);
            }
        }
        let coarse = reader.take_coarse_color();
        peer.updated(coarse, reader.complete)
            .map(|told| controls.outbox.push(told));
        // Asked for ahead of the publication, which may wait for the encoder: the server gets
        // to work meanwhile.
        controls.outbox.push(Outbound::Update { whole });
        if controls.screen.publish(&mut reader.fb) {
            let now = crate::clock::now_ns();
            peer.changed_ns.store(now, Ordering::Relaxed);
            if changes.len() == BUSY_CHANGES {
                changes.pop_front();
            }
            changes.push_back(now);
            let recent = changes[0] >= now - BUSY_WINDOW.as_nanos() as i64;
            if changes.len() == BUSY_CHANGES && recent {
                peer.busy.store(true, Ordering::Relaxed);
                peer.jpeg_again().map(|told| controls.outbox.push(told));
            }
        }
    }
}

/// Act on what a message brought besides pixels.
fn tell(controls: &Controls, peer: &Peer, event: Event) {
    match event {
        Event::Cursor(cursor) => {
            if !controls.stopped() {
                cursor::deliver(controls, &cursor);
            }
        }
        Event::PointerAt(x, y) => lock(&controls.pointer).told((x, y), Instant::now()),
        Event::Clipboard(Told::Word(word)) => {
            controls.outbox.push(Outbound::Clipboard(word));
        }
        Event::Clipboard(Told::Text(text)) => {
            peer.clipboard().forget();
            let sink = controls
                .clipboard
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(sink) = sink
                && !controls.stopped()
                && !crate::SHUTDOWN.load(Ordering::Relaxed)
            {
                sink.selection(vec![(super::TEXT_MIME.to_string(), text.into_bytes())]);
            }
        }
        Event::TakesSize(screen) => {
            if let Some(early) = peer.takes_size(screen) {
                controls.outbox.push(early);
            }
        }
        Event::SizeRefused(why) => {
            if peer.size_refused() {
                println!("[VNC] The server refused the size: {why}");
            }
        }
        Event::TakesKeyNumbers => {
            peer.key_numbers.store(true, Ordering::Relaxed);
            controls.key_numbers.store(true, Ordering::Relaxed);
        }
        Event::Fence(answer) => {
            for message in [answer.map(Outbound::Fence), peer.has_fences()] {
                message.map(|message| controls.outbox.push(message));
            }
        }
        Event::OnRequest => {
            if let Some(answer) = peer.on_request() {
                controls.outbox.push(answer);
            }
        }
    }
}
