// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Reads the browser's camera from the Selkies webcam socket.
//!
//! The server answers a connection with the ring's configuration and its memfd. One byte back
//! makes the client a reader, which is woken by a byte for every frame and which, under the
//! `demand` policy, is what a page is asked for its camera for. A ring slot is a seqlock: its
//! sequence number is odd while a frame is written to it.

use std::fs::File;
use std::io::{Error, IoSliceMut, Result};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use tokio::io::Interest;
use tokio::net::UnixStream;

const MAGIC: u32 = u32::from_le_bytes(*b"SWKC");
const VERSION: u32 = 1;
const CONFIG_SIZE: usize = 64;
const LATEST_SLOT: u64 = 48;
const LATEST_FRAME: u64 = 56;
const MJPEG: u32 = u32::from_le_bytes(*b"MJPG");
/// The largest slot accepted, twice what a 4096x2160 camera takes.
const MAX_SLOT: u32 = 36 * 1024 * 1024;

/// What the virtual camera delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub width: u16,
    pub height: u16,
    /// Time between two frames, in units of 100 ns.
    pub interval: u32,
    /// The most bytes one frame takes.
    pub frame_size: u32,
}

/// Where the ring keeps its slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    slots: u32,
    slot_size: u32,
    data: u32,
    control: u32,
    control_stride: u32,
}

/// One connection to the webcam socket.
#[derive(Debug)]
pub struct Webcam {
    path: PathBuf,
    socket: UnixStream,
    ring: File,
    layout: Layout,
    format: Format,
    seen: u64,
}

impl Webcam {
    /// Connects without becoming a reader.
    ///
    /// # Errors
    ///
    /// Fails where no server listens, or where its camera does not deliver MJPEG.
    pub async fn connect(path: &Path) -> Result<Self> {
        let socket = UnixStream::connect(path).await?;
        let mut config = [0; CONFIG_SIZE];
        let (length, ring) = loop {
            socket.readable().await?;
            match socket.try_io(Interest::READABLE, || receive(&socket, &mut config)) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                received => break received?,
            }
        };
        let ring = ring.filter(|_| length == CONFIG_SIZE);
        let ring = ring.ok_or_else(|| Error::other("the webcam socket sent no ring"))?;
        let (format, layout) = parse(&config).map_err(Error::other)?;
        let mut webcam = Self {
            path: path.to_owned(),
            socket,
            ring,
            layout,
            format,
            seen: 0,
        };
        webcam.skip()?;
        Ok(webcam)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Passes over what the ring holds, which may be a picture of the last time the camera was on.
    fn skip(&mut self) -> Result<()> {
        self.seen = u64::from_le_bytes(self.at(LATEST_FRAME)?);
        Ok(())
    }

    /// Becomes a reader, of what comes from now on.
    ///
    /// # Errors
    ///
    /// Fails where the server is gone.
    pub fn start(&mut self) -> Result<()> {
        self.skip()?;
        self.socket.try_write(&[1]).map(|_| ())
    }

    /// Stops being a reader, for which the protocol knows only a new connection. It takes as long
    /// as the server does to answer that.
    ///
    /// # Errors
    ///
    /// Fails where the server is gone, or came back with another camera.
    pub async fn stop(self) -> Result<Self> {
        let Self {
            path,
            socket,
            format,
            ..
        } = self;
        drop(socket);
        let fresh = Self::connect(&path).await?;
        if fresh.format != format {
            return Err(Error::other("the camera changed"));
        }
        Ok(fresh)
    }

    /// Waits for a frame newer than the last. Dropping the future loses none.
    ///
    /// # Errors
    ///
    /// Fails where the server is gone.
    pub async fn frame(&mut self) -> Result<Vec<u8>> {
        let mut doorbells = [0; 64];
        loop {
            if let Some(frame) = self.newest()? {
                return Ok(frame);
            }
            self.socket.readable().await?;
            match self.socket.try_read(&mut doorbells) {
                Ok(0) => return Err(Error::other("the webcam server closed")),
                Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => return Err(error),
                _ => {}
            }
        }
    }

    /// The newest frame, unless it was read before or is overwritten under the read: then
    /// another doorbell follows.
    fn newest(&mut self) -> Result<Option<Vec<u8>>> {
        let number = u64::from_le_bytes(self.at(LATEST_FRAME)?);
        let slot = u32::from_le_bytes(self.at(LATEST_SLOT)?);
        if number == self.seen || slot >= self.layout.slots {
            return Ok(None);
        }
        let Layout {
            slot_size,
            data,
            control,
            control_stride,
            ..
        } = self.layout;
        let place = |start: u32, size: u32| u64::from(start) + u64::from(slot) * u64::from(size);
        let control = place(control, control_stride);
        let sequence: [u8; 4] = self.at(control)?;
        let used = u32::from_le_bytes(self.at(control + 4)?);
        if sequence[0] & 1 != 0 || used == 0 || used > slot_size {
            return Ok(None);
        }
        let mut frame = vec![0; used as usize];
        self.ring
            .read_exact_at(&mut frame, place(data, slot_size))?;
        if self.at::<4>(control)? != sequence {
            return Ok(None);
        }
        self.seen = number;
        Ok(Some(frame))
    }

    fn at<const N: usize>(&self, offset: u64) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.ring.read_exact_at(&mut bytes, offset)?;
        Ok(bytes)
    }
}

fn receive(socket: &UnixStream, config: &mut [u8]) -> Result<(usize, Option<File>)> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    #[cfg(target_os = "linux")]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = RecvFlags::empty();
    let received = recvmsg(
        socket.as_fd(),
        &mut [IoSliceMut::new(config)],
        &mut control,
        flags,
    )?;
    let ring = control.drain().find_map(|message| match message {
        RecvAncillaryMessage::ScmRights(mut descriptors) => descriptors.next(),
        _ => None,
    });
    Ok((received.bytes, ring.map(File::from)))
}

fn parse(config: &[u8; CONFIG_SIZE]) -> std::result::Result<(Format, Layout), String> {
    let word = |index: usize| {
        let at = index * 4;
        u32::from_le_bytes([config[at], config[at + 1], config[at + 2], config[at + 3]])
    };
    if (word(0), word(1)) != (MAGIC, VERSION) {
        return Err("the webcam socket speaks another protocol".to_owned());
    }
    if word(4) != MJPEG {
        return Err("the webcam needs SELKIES_WEBCAM_PIXEL_FORMAT=MJPEG".to_owned());
    }
    let side = |value: u32| u16::try_from(value).ok().filter(|side| *side > 0);
    let interval = (u64::from(word(6)) * 10_000_000)
        .checked_div(u64::from(word(5)))
        .and_then(|interval| u32::try_from(interval).ok())
        .filter(|interval| *interval > 0);
    let slot_size = Some(word(8)).filter(|size| (1..=MAX_SLOT).contains(size));
    let (Some(width), Some(height), Some(interval), Some(slot_size)) =
        (side(word(2)), side(word(3)), interval, slot_size)
    else {
        return Err("the webcam socket describes no usable camera".to_owned());
    };
    Ok((
        Format {
            width,
            height,
            interval,
            frame_size: slot_size,
        },
        Layout {
            slots: word(7),
            slot_size,
            data: word(9),
            control: word(10),
            control_stride: word(11),
        },
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::io::IoSlice;
    use std::time::Duration;
    use tokio::net::UnixListener;

    const SLOT: u32 = 4096;

    /// A webcam server of 64x48 pictures with a ring of two slots.
    pub(crate) struct Server {
        listener: UnixListener,
        ring: File,
        config: [u8; CONFIG_SIZE],
        frames: u64,
    }

    pub(crate) fn config(change: impl Fn(&mut [u32; 16])) -> [u8; CONFIG_SIZE] {
        let mut words = [
            MAGIC, VERSION, 64, 48, MJPEG, 30, 1, 2, SLOT, 4096, 128, 64, 0, 6144, 0, 0,
        ];
        change(&mut words);
        let mut config = [0; CONFIG_SIZE];
        for (bytes, word) in config.chunks_mut(4).zip(words) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        config
    }

    impl Server {
        pub(crate) fn new(path: &Path) -> Self {
            let ring = tempfile::tempfile().unwrap();
            ring.set_len(4096 + 2 * u64::from(SLOT)).unwrap();
            Self {
                listener: UnixListener::bind(path).unwrap(),
                ring,
                config: config(|_| {}),
                frames: 0,
            }
        }

        pub(crate) async fn accept(&self) -> UnixStream {
            let (client, _) = self.listener.accept().await.unwrap();
            client.writable().await.unwrap();
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            let descriptors = [self.ring.as_fd()];
            assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
            let config = [IoSlice::new(&self.config)];
            sendmsg(&client, &config, &mut control, SendFlags::empty()).unwrap();
            client
        }

        pub(crate) fn publish(&mut self, picture: &[u8]) {
            self.frames += 1;
            let slot = self.frames % 2;
            let control = 128 + slot * 64;
            let at = |bytes: &[u8], offset| self.ring.write_all_at(bytes, offset).unwrap();
            at(
                &u32::try_from(picture.len()).unwrap().to_le_bytes(),
                control + 4,
            );
            at(picture, 4096 + slot * u64::from(SLOT));
            at(&slot.to_le_bytes()[..4], LATEST_SLOT);
            at(&self.frames.to_le_bytes(), LATEST_FRAME);
        }
    }

    /// Whether `client` became a reader, which it says with one byte.
    pub(crate) async fn reads(client: &UnixStream) -> bool {
        let ready = tokio::time::timeout(Duration::from_millis(200), client.readable()).await;
        ready.is_ok() && matches!(client.try_read(&mut [0; 8]), Ok(1))
    }

    #[test]
    fn a_configuration_that_makes_no_camera_is_refused() {
        let (format, _) = parse(&config(|_| {})).unwrap();
        assert_eq!(
            format,
            Format {
                width: 64,
                height: 48,
                interval: 333_333,
                frame_size: SLOT,
            }
        );
        for (word, value) in [
            (0, 0),
            (1, 2),
            (2, 0),
            (3, 65_536),
            (4, u32::from_le_bytes(*b"YU12")),
            (5, 0),
            (6, 0),
            (6, u32::MAX),
            (8, 0),
            (8, u32::MAX),
        ] {
            let config = config(|words| words[word] = value);
            assert!(parse(&config).is_err(), "word {word} as {value}");
        }
    }

    #[tokio::test]
    async fn a_reader_gets_the_pictures_from_its_start_on() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cam.sock");
        let mut server = Server::new(&path);
        server.publish(b"of the last time");
        let (webcam, client) = tokio::join!(Webcam::connect(&path), server.accept());
        let mut webcam = webcam.unwrap();
        assert!(!reads(&client).await, "connecting is not reading");

        webcam.start().unwrap();
        assert!(reads(&client).await);
        let old = tokio::time::timeout(Duration::from_millis(50), webcam.frame()).await;
        assert!(old.is_err(), "{old:?}");
        server.publish(b"new");
        client.try_write(&[1]).unwrap();
        assert_eq!(webcam.frame().await.unwrap(), b"new");

        let (stopped, again) = tokio::join!(webcam.stop(), server.accept());
        let mut webcam = stopped.unwrap();
        client.readable().await.unwrap();
        let left = client.try_read(&mut [0; 8]);
        assert!(!matches!(left, Ok(1..)), "still a reader: {left:?}");
        drop(again);
        assert!(webcam.frame().await.is_err(), "the server is gone");
    }

    #[tokio::test]
    async fn a_ring_that_lies_yields_no_picture() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cam.sock");
        let mut server = Server::new(&path);
        let (webcam, _client) = tokio::join!(Webcam::connect(&path), server.accept());
        let mut webcam = webcam.unwrap();
        server.publish(b"picture");
        let at = |bytes: &[u8], offset| server.ring.write_all_at(bytes, offset).unwrap();
        at(&[1], 128 + 64);
        assert_eq!(webcam.newest().unwrap(), None, "a slot being written");
        at(&[2], 128 + 64);
        at(&u32::MAX.to_le_bytes(), 128 + 64 + 4);
        assert_eq!(webcam.newest().unwrap(), None, "more than a slot holds");
        at(&7_u32.to_le_bytes(), 128 + 64 + 4);
        at(&9_u32.to_le_bytes(), LATEST_SLOT);
        assert_eq!(webcam.newest().unwrap(), None, "a slot that is not there");
        at(&1_u32.to_le_bytes(), LATEST_SLOT);
        assert_eq!(webcam.newest().unwrap().unwrap(), b"picture");
    }
}
