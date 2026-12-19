// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! D-Bus client SASL handshake with `EXTERNAL` and `DBUS_COOKIE_SHA1` fallback.
//!
//! `zbus` 6 supports only `EXTERNAL` and `ANONYMOUS`. Across separate Linux container PID
//! namespaces (for example a VM container running GLib >= 2.84 alongside a sidecar container),
//! `SO_PEERCRED` PID/UID mismatches cause QEMU's GDBus server to reject `EXTERNAL` and offer
//! `DBUS_COOKIE_SHA1` using a shared keyring directory (`G_DBUS_COOKIE_SHA1_KEYRING_DIR`).
//!
//! Performing the SASL exchange here and handing the authenticated `UnixStream` + server `Guid`
//! to `zbus::connection::Builder::authenticated_socket` keeps `Cargo.toml` dependency-free while
//! supporting both same-namespace `EXTERNAL` and cross-container `DBUS_COOKIE_SHA1` seamlessly.

use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, Shutdown, recvmsg, sendmsg, shutdown,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::UnixStream;
use tokio::time::timeout;
use zbus::Guid;
use zbus::connection::socket::{ReadHalf, Socket, Split, WriteHalf};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const COOKIE_RETRY_WINDOW: Duration = Duration::from_secs(2);
const COOKIE_RETRY_STEP: Duration = Duration::from_millis(50);
const MAX_LINE_BYTES: usize = 4096;

/// A pre-authenticated Tokio Unix stream implementing `zbus::connection::Socket` with `SCM_RIGHTS`
/// file-descriptor passing.
#[derive(Debug)]
pub struct AuthenticatedUnixSocket(UnixStream);

impl Socket for AuthenticatedUnixSocket {
    type ReadHalf = UnixReadHalf;
    type WriteHalf = UnixWriteHalf;

    fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf> {
        let shared = Arc::new(self.0);
        Split::new(UnixReadHalf(Arc::clone(&shared)), UnixWriteHalf(shared))
    }
}

/// Read half of [`AuthenticatedUnixSocket`].
#[derive(Debug)]
pub struct UnixReadHalf(Arc<UnixStream>);

impl ReadHalf for UnixReadHalf {
    fn recvmsg<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        buf: &'life1 mut [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<(usize, Vec<OwnedFd>)>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.0
                .async_io(Interest::READABLE, || {
                    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
                    let mut control = RecvAncillaryBuffer::new(&mut space);
                    let mut iov = [IoSliceMut::new(buf)];
                    #[cfg(not(target_vendor = "apple"))]
                    let flags = RecvFlags::CMSG_CLOEXEC;
                    #[cfg(target_vendor = "apple")]
                    let flags = RecvFlags::empty();
                    let msg = recvmsg(self.0.as_fd(), &mut iov, &mut control, flags)
                        .map_err(io::Error::from)?;
                    let mut fds: Vec<OwnedFd> = Vec::new();
                    for cmsg in control.drain() {
                        if let RecvAncillaryMessage::ScmRights(iter) = cmsg {
                            for fd in iter {
                                #[cfg(target_vendor = "apple")]
                                let _ = rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC);
                                fds.push(fd);
                            }
                        }
                    }
                    Ok((msg.bytes, fds))
                })
                .await
        })
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// Write half of [`AuthenticatedUnixSocket`].
#[derive(Debug)]
pub struct UnixWriteHalf(Arc<UnixStream>);

impl WriteHalf for UnixWriteHalf {
    fn sendmsg<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 mut self,
        buffer: &'life1 [u8],
        fds: &'life2 [BorrowedFd<'life3>],
    ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.0
                .async_io(Interest::WRITABLE, || {
                    let iov = [IoSlice::new(buffer)];
                    if fds.is_empty() {
                        let mut control = SendAncillaryBuffer::default();
                        sendmsg(self.0.as_fd(), &iov, &mut control, SendFlags::empty())
                            .map_err(io::Error::from)
                    } else {
                        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
                        let mut control = SendAncillaryBuffer::new(&mut space);
                        if !control.push(SendAncillaryMessage::ScmRights(fds)) {
                            return Err(io::Error::other("ancillary FD buffer too small"));
                        }
                        sendmsg(self.0.as_fd(), &iov, &mut control, SendFlags::empty())
                            .map_err(io::Error::from)
                    }
                })
                .await
        })
    }

    fn close<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { shutdown(self.0.as_fd(), Shutdown::Write).map_err(io::Error::from) })
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// Authenticates a connected Unix stream against a D-Bus P2P server, trying `EXTERNAL` first and
/// falling back to `DBUS_COOKIE_SHA1` when the server advertises it.
///
/// # Errors
///
/// Returns an error if the socket cannot be switched to non-blocking mode, the handshake times
/// out, or both `EXTERNAL` and `DBUS_COOKIE_SHA1` fail.
pub async fn authenticate_p2p_stream(
    stream: StdUnixStream,
) -> Result<(AuthenticatedUnixSocket, Guid<'static>), String> {
    stream
        .set_nonblocking(true)
        .map_err(|error| format!("set nonblocking on D-Bus socket: {error}"))?;
    let stream =
        UnixStream::from_std(stream).map_err(|error| format!("adopt D-Bus UnixStream: {error}"))?;
    authenticate_tokio_stream(stream).await
}

/// Authenticates a Tokio `UnixStream` against a D-Bus P2P server, returning the authenticated
/// socket and server GUID ready for `zbus::connection::Builder::authenticated_socket`.
///
/// # Errors
///
/// Returns an error if the SASL exchange fails or times out.
pub async fn authenticate_tokio_stream(
    stream: UnixStream,
) -> Result<(AuthenticatedUnixSocket, Guid<'static>), String> {
    authenticate_tokio_stream_with_keyring(stream, None).await
}

async fn authenticate_tokio_stream_with_keyring(
    stream: UnixStream,
    keyring_override: Option<&Path>,
) -> Result<(AuthenticatedUnixSocket, Guid<'static>), String> {
    let mut reader = BufReader::new(stream);
    let guid = timeout(
        HANDSHAKE_TIMEOUT,
        sasl_exchange(&mut reader, keyring_override),
    )
    .await
    .map_err(|_| "D-Bus SASL handshake timed out".to_owned())??;
    if !reader.buffer().is_empty() {
        return Err("unexpected unread bytes buffered after D-Bus SASL BEGIN".to_owned());
    }
    Ok((AuthenticatedUnixSocket(reader.into_inner()), guid))
}

async fn sasl_exchange(
    reader: &mut BufReader<UnixStream>,
    keyring_override: Option<&Path>,
) -> Result<Guid<'static>, String> {
    let uid = rustix::process::getuid().as_raw();
    let uid_hex = hex_encode(uid.to_string().as_bytes());
    let external = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
    reader
        .get_mut()
        .write_all(external.as_bytes())
        .await
        .map_err(|error| format!("write AUTH EXTERNAL: {error}"))?;

    let line = read_crlf_line(reader).await?;
    let guid = if let Some(rest) = line.strip_prefix("OK ") {
        parse_guid(rest)?
    } else if line.starts_with("REJECTED") && line.contains("DBUS_COOKIE_SHA1") {
        authenticate_cookie_sha1(reader, uid, keyring_override).await?
    } else {
        return Err(format!("D-Bus AUTH EXTERNAL rejected: {line}"));
    };

    reader
        .get_mut()
        .write_all(b"NEGOTIATE_UNIX_FD\r\n")
        .await
        .map_err(|error| format!("write NEGOTIATE_UNIX_FD: {error}"))?;
    let fd_reply = read_crlf_line(reader).await?;
    if fd_reply != "AGREE_UNIX_FD" {
        return Err(format!(
            "D-Bus peer rejected NEGOTIATE_UNIX_FD (required for QEMU fd passing): {fd_reply}"
        ));
    }

    reader
        .get_mut()
        .write_all(b"BEGIN\r\n")
        .await
        .map_err(|error| format!("write BEGIN: {error}"))?;
    Ok(guid)
}

async fn authenticate_cookie_sha1(
    reader: &mut BufReader<UnixStream>,
    uid: u32,
    keyring_override: Option<&Path>,
) -> Result<Guid<'static>, String> {
    // GLib's `gdbusauthmechanismsha1.c` expects the hex-encoded decimal UID string.
    let uid_hex = hex_encode(uid.to_string().as_bytes());
    let cmd = format!("AUTH DBUS_COOKIE_SHA1 {uid_hex}\r\n");
    reader
        .get_mut()
        .write_all(cmd.as_bytes())
        .await
        .map_err(|error| format!("write AUTH DBUS_COOKIE_SHA1: {error}"))?;

    let challenge_line = read_crlf_line(reader).await?;
    let Some(challenge_hex) = challenge_line.strip_prefix("DATA ") else {
        return Err(format!(
            "D-Bus DBUS_COOKIE_SHA1 failed (expected DATA): {challenge_line}"
        ));
    };
    let challenge_bytes = hex_decode(challenge_hex.trim())?;
    let challenge = String::from_utf8(challenge_bytes)
        .map_err(|error| format!("invalid UTF-8 in DBUS_COOKIE_SHA1 challenge: {error}"))?;
    let mut parts = challenge.split_whitespace();
    let (Some(context), Some(cookie_id), Some(server_challenge), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!(
            "malformed DBUS_COOKIE_SHA1 challenge: {challenge:?}"
        ));
    };
    if context.contains('/') || context.contains('\\') || context.contains("..") {
        return Err(format!("unsafe DBUS_COOKIE_SHA1 context: {context:?}"));
    }

    let cookie = read_keyring_cookie(context, cookie_id, keyring_override).await?;
    let client_challenge = make_client_challenge(uid);
    let digest = sha1_hex(format!("{server_challenge}:{client_challenge}:{cookie}").as_bytes());
    let response_hex = hex_encode(format!("{client_challenge} {digest}").as_bytes());
    let data_cmd = format!("DATA {response_hex}\r\n");
    reader
        .get_mut()
        .write_all(data_cmd.as_bytes())
        .await
        .map_err(|error| format!("write DBUS_COOKIE_SHA1 DATA: {error}"))?;

    let ok_line = read_crlf_line(reader).await?;
    let Some(rest) = ok_line.strip_prefix("OK ") else {
        return Err(format!("D-Bus DBUS_COOKIE_SHA1 rejected: {ok_line}"));
    };
    parse_guid(rest)
}

fn keyring_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = std::env::var("G_DBUS_COOKIE_SHA1_KEYRING_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".dbus-keyrings"));
    }
    Err("neither G_DBUS_COOKIE_SHA1_KEYRING_DIR nor HOME is set for DBUS_COOKIE_SHA1".to_owned())
}

async fn read_keyring_cookie(
    context: &str,
    cookie_id: &str,
    keyring_override: Option<&Path>,
) -> Result<String, String> {
    let dir = match keyring_override {
        Some(path) => path.to_path_buf(),
        None => keyring_dir()?,
    };
    let path = dir.join(context);
    let deadline = Instant::now() + COOKIE_RETRY_WINDOW;
    loop {
        if let Some(cookie) = lookup_cookie_in_file(&path, cookie_id)? {
            return Ok(cookie);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "cookie id {cookie_id:?} not found in DBUS_COOKIE_SHA1 keyring {}",
                path.display()
            ));
        }
        tokio::time::sleep(COOKIE_RETRY_STEP).await;
    }
}

fn lookup_cookie_in_file(path: &Path, cookie_id: &str) -> Result<Option<String>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "read DBUS_COOKIE_SHA1 keyring {}: {error}",
                path.display()
            ));
        }
    };
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(id), Some(_timestamp), Some(cookie)) =
            (fields.next(), fields.next(), fields.next())
            && id == cookie_id
        {
            return Ok(Some(cookie.to_owned()));
        }
    }
    Ok(None)
}

fn make_client_challenge(uid: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seed = format!("{pid}:{uid}:{nanos}");
    sha1_hex(seed.as_bytes())
}

fn parse_guid(raw: &str) -> Result<Guid<'static>, String> {
    Guid::try_from(raw.trim().to_owned())
        .map_err(|error| format!("invalid D-Bus server GUID {raw:?}: {error}"))
}

async fn read_crlf_line(reader: &mut BufReader<UnixStream>) -> Result<String, String> {
    let mut line = Vec::new();
    let mut total = 0;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| format!("read D-Bus SASL line: {error}"))?;
        if available.is_empty() {
            return Err("D-Bus peer closed connection during SASL handshake".to_owned());
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map_or(available.len(), |idx| idx + 1);
        total += take;
        if total > MAX_LINE_BYTES {
            return Err("D-Bus SASL line exceeds limit".to_owned());
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    let text = String::from_utf8(line)
        .map_err(|error| format!("invalid UTF-8 in D-Bus SASL line: {error}"))?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd-length hex string in D-Bus SASL data".to_owned());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(pair)
            .map_err(|error| format!("non-ASCII hex in D-Bus SASL data: {error}"))?;
        let byte = u8::from_str_radix(s, 16)
            .map_err(|error| format!("invalid hex byte {s:?} in D-Bus SASL data: {error}"))?;
        out.push(byte);
    }
    Ok(out)
}

/// Pure-Rust RFC 3174 SHA-1 used exclusively for D-Bus `DBUS_COOKIE_SHA1` SASL authentication.
fn sha1_hex(input: &[u8]) -> String {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = String::with_capacity(40);
    for word in h {
        let _ = write!(out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};

    #[test]
    fn sha1_matches_rfc3174_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[tokio::test]
    async fn external_rejected_falls_back_to_dbus_cookie_sha1() {
        let dir = tempfile::tempdir().unwrap();
        let context = "org_freedesktop_general";
        let cookie_id = "7";
        let cookie_secret = "deadbeef0123456789abcdef";
        std::fs::write(
            dir.path().join(context),
            format!("{cookie_id} 1700000000 {cookie_secret}\n"),
        )
        .unwrap();

        let (client_std, server_std) = StdUnixStream::pair().unwrap();
        let expected_guid = "0123456789abcdef0123456789abcdef";
        let server_challenge = "serverchallenge1234";

        let server = std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(server_std);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("\0AUTH EXTERNAL "));
            reader
                .get_mut()
                .write_all(b"REJECTED EXTERNAL DBUS_COOKIE_SHA1\r\n")
                .unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let expected_uid_hex =
                hex_encode(rustix::process::getuid().as_raw().to_string().as_bytes());
            assert_eq!(
                line.trim(),
                format!("AUTH DBUS_COOKIE_SHA1 {expected_uid_hex}")
            );
            let challenge_hex =
                hex_encode(format!("{context} {cookie_id} {server_challenge}").as_bytes());
            reader
                .get_mut()
                .write_all(format!("DATA {challenge_hex}\r\n").as_bytes())
                .unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let resp_hex = line.trim().strip_prefix("DATA ").unwrap();
            let resp = String::from_utf8(hex_decode(resp_hex).unwrap()).unwrap();
            let mut parts = resp.split_whitespace();
            let client_challenge = parts.next().unwrap();
            let digest = parts.next().unwrap();
            assert_eq!(
                digest,
                sha1_hex(
                    format!("{server_challenge}:{client_challenge}:{cookie_secret}").as_bytes()
                )
            );
            reader
                .get_mut()
                .write_all(format!("OK {expected_guid}\r\n").as_bytes())
                .unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "NEGOTIATE_UNIX_FD");
            reader.get_mut().write_all(b"AGREE_UNIX_FD\r\n").unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "BEGIN");
        });

        client_std.set_nonblocking(true).unwrap();
        let client_tokio = UnixStream::from_std(client_std).unwrap();
        let (_stream, guid) =
            authenticate_tokio_stream_with_keyring(client_tokio, Some(dir.path()))
                .await
                .unwrap();
        assert_eq!(guid.as_str(), expected_guid);
        server.join().unwrap();
    }
}
