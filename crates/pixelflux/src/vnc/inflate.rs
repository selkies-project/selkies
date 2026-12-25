/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The plain bytes of a rectangle sent through a zlib stream, for the encodings that have one
//! (`zrle`, `tight`): a stream lasts longer than a rectangle, whose data continues it.
//!
//! Nothing is inflated ahead of the decoder that asks for it: at most [`WINDOW`] plain bytes exist
//! at a time, and a rectangle whose data goes on past what was asked for is refused after
//! [`TRAILING`] bytes, so a few bytes that inflate to gigabytes cost neither memory nor time. The
//! compressed bytes behind the last one asked for still go through the stream, which the next
//! rectangle continues.

use std::io::Read;

use flate2::{Decompress, FlushDecompress};

/// The most plain bytes held at once.
const WINDOW: usize = 32 * 1024;
/// The most plain bytes asked for at a time.
pub const MOST: usize = WINDOW / 2;
/// The compressed bytes taken from the connection at a time.
const CHUNK: usize = 16 * 1024;
/// The plain bytes read past behind a rectangle's last before it is refused.
const TRAILING: usize = 16 * 1024;

/// The most compressed bytes taken for `plain` ones: room for a compressor that makes them more.
pub fn room_for(plain: u64) -> u64 {
    plain + plain / 8 + CHUNK as u64
}

/// The buffers rectangles are inflated through, one after the other.
pub struct Buffers {
    packed: Box<[u8]>,
    plain: Box<[u8]>,
}

impl Default for Buffers {
    fn default() -> Self {
        Self {
            packed: vec![0; CHUNK].into(),
            plain: vec![0; WINDOW].into(),
        }
    }
}

/// A zlib stream of the connection's.
pub struct Stream {
    state: Decompress,
    /// The encoding it belongs to, which its errors name.
    encoding: &'static str,
}

impl Stream {
    pub fn new(encoding: &'static str) -> Self {
        Self {
            state: Decompress::new(true),
            encoding,
        }
    }

    /// Start over, as the server's end does.
    pub fn reset(&mut self) {
        self.state.reset(true);
    }

    /// The plain bytes it gave so far.
    #[cfg(test)]
    pub fn given(&self) -> u64 {
        self.state.total_out()
    }
}

/// The plain data of one rectangle.
pub struct Plain<'a, R> {
    from: &'a mut R,
    /// The rectangle's compressed bytes still on the connection.
    left: usize,
    stream: &'a mut Stream,
    /// Compressed bytes taken from the connection, unread from `packed_at` to `packed_end`.
    packed: &'a mut [u8],
    packed_at: usize,
    packed_end: usize,
    /// Plain bytes, unread from `at` to `end`.
    plain: &'a mut [u8],
    at: usize,
    end: usize,
}

impl<'a, R: Read> Plain<'a, R> {
    /// The data in the next `length` bytes of the connection, which continue `stream`.
    pub fn new(
        from: &'a mut R,
        length: usize,
        stream: &'a mut Stream,
        buffers: &'a mut Buffers,
    ) -> Self {
        Self {
            from,
            left: length,
            stream,
            packed: &mut buffers.packed,
            packed_at: 0,
            packed_end: 0,
            plain: &mut buffers.plain,
            at: 0,
            end: 0,
        }
    }

    pub fn byte(&mut self) -> Result<u8, String> {
        self.bytes(1).map(|bytes| bytes[0])
    }

    /// The next `count` bytes, at most [`MOST`].
    #[inline]
    pub fn bytes(&mut self, count: usize) -> Result<&[u8], String> {
        if self.end - self.at < count {
            self.plain.copy_within(self.at..self.end, 0);
            self.end -= self.at;
            self.at = 0;
            while self.end < count {
                if !self.inflate()? {
                    return Err(format!(
                        "{}: a rectangle's data ends within its pixels",
                        self.stream.encoding
                    ));
                }
            }
        }
        self.at += count;
        Ok(&self.plain[self.at - count..self.at])
    }

    /// Inflate more plain bytes behind the ones held, which leave room for some; false once the
    /// rectangle's data gives no more.
    fn inflate(&mut self) -> Result<bool, String> {
        let encoding = self.stream.encoding;
        loop {
            if self.packed_at == self.packed_end && self.left > 0 {
                let room = self.left.min(self.packed.len());
                let read = self
                    .from
                    .read(&mut self.packed[..room])
                    .map_err(|e| format!("read: {e}"))?;
                if read == 0 {
                    return Err("the server closed the connection".to_string());
                }
                self.left -= read;
                (self.packed_at, self.packed_end) = (0, read);
            }
            let state = &mut self.stream.state;
            let (taken, given) = (state.total_in(), state.total_out());
            state
                .decompress(
                    &self.packed[self.packed_at..self.packed_end],
                    &mut self.plain[self.end..],
                    FlushDecompress::None,
                )
                .map_err(|e| format!("{encoding}: {e}"))?;
            let taken = (state.total_in() - taken) as usize;
            let given = (state.total_out() - given) as usize;
            self.packed_at += taken;
            self.end += given;
            if given > 0 {
                return Ok(true);
            }
            if self.packed_at < self.packed_end {
                if taken == 0 {
                    return Err(format!(
                        "{encoding}: data behind the end of the zlib stream"
                    ));
                }
            } else if self.left == 0 {
                return Ok(false);
            }
        }
    }

    /// Take the rest of the rectangle's compressed bytes through the stream.
    pub fn finish(mut self) -> Result<(), String> {
        let mut trailing = self.end - self.at;
        loop {
            (self.at, self.end) = (0, 0);
            if !self.inflate()? {
                return Ok(());
            }
            trailing += self.end;
            if trailing > TRAILING {
                return Err(format!(
                    "{}: a rectangle's data goes on past its last pixel",
                    self.stream.encoding
                ));
            }
        }
    }
}
