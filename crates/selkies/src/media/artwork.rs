/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The picture of what the session's player plays, made safe for a page to show.
//!
//! A player names its artwork by an address (`mpris:artUrl`): a web one, a file it wrote, or the
//! picture itself as a `data:` URL. The name is the session application's to choose, and where a
//! browser's integration passes on what a web page declared, that page's, so the address never
//! reaches the client: [`load`] reads it here, and what is served is a new image of its pixels
//! alone, scaled to [`SIDE`] at most, under the hash of its bytes
//! (`GET /api/media/artwork/{id}`, for controllers).
//!
//! What the address may make the server do is bounded. A web address is fetched with one plain
//! GET that carries nothing of the session, following [`REDIRECTS`] redirects at most, none to
//! another scheme. Any host will do, a media server on the local network as well: the session's
//! applications reach the same ones by themselves, and whoever named the address is not told what
//! came of it. A file is read only where it is a regular one. Either is cut off at [`MAX_BYTES`]
//! and [`TIMEOUT`], and a picture is decoded only within [`MAX_DIMENSION`] and [`MAX_DECODED`].
//! One file is read at a time and one picture decoded: either runs on once begun, though its
//! track is gone, so the ones that came meanwhile wait, and those given up never begin. Whatever
//! fails leaves the track without artwork.

use std::io::{Cursor, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use tokio::sync::Semaphore;
use url::Url;

/// The longest side of the picture served: what the system's media controls ask for.
const SIDE: u32 = 512;
/// The most bytes read of a picture.
pub(super) const MAX_BYTES: usize = 10 * 1024 * 1024;
/// The longest side of a picture that is decoded, and the most memory that may take: a square of
/// that side with transparency.
const MAX_DIMENSION: u32 = 4096;
const MAX_DECODED: u64 = 64 * 1024 * 1024;
/// How long reading one may take in all.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The redirects followed; cover archives answer with one or two.
const REDIRECTS: usize = 3;
const JPEG_QUALITY: u8 = 88;

/// The one file, or application's picture, read and the one picture decoded at a time, apart, so
/// a file system that hangs keeps no picture from the web from being shown.
pub(super) static READING: Semaphore = Semaphore::const_new(1);
static DECODING: Semaphore = Semaphore::const_new(1);

/// A picture as it is served.
#[derive(Debug)]
pub struct Picture {
    /// The hash of `bytes`, which names it in its address.
    pub id: String,
    pub mime: &'static str,
    pub bytes: Bytes,
}

/// Read the picture at `address`, or say why there is none.
pub async fn load(address: &str) -> Result<Picture, String> {
    tokio::time::timeout(TIMEOUT, async {
        let data = read(address).await?;
        render_bytes(data).await
    })
    .await
    .map_err(|_| "it took too long".to_string())?
}

/// The picture as it is served, from the bytes of a file of it.
pub(super) async fn render_bytes(data: Bytes) -> Result<Picture, String> {
    one_at_a_time(&DECODING, move || render(&data))
        .await?
        .map_err(|e| e.to_string())
}

/// Run `work` on a blocking thread once the one before it, under the same `turn`, has ended. It
/// holds its turn itself: given up on, it still ends on its own, while one that waits never
/// begins.
pub(super) async fn one_at_a_time<T: Send + 'static>(
    turn: &'static Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let held = turn.acquire().await.map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _held = held;
        work()
    })
    .await
    .map_err(|e| e.to_string())
}

/// The bytes at `address`, by its scheme.
async fn read(address: &str) -> Result<Bytes, String> {
    let url = Url::parse(address).map_err(|e| e.to_string())?;
    match url.scheme() {
        "http" | "https" => fetch(url).await,
        "file" => {
            let path = url.to_file_path().map_err(|()| "no local path")?;
            one_at_a_time(&READING, move || read_file(path))
                .await?
                .map_err(|e| e.to_string())
        }
        "data" => inline(url.path()),
        other => Err(format!("no picture is read over {other}")),
    }
}

/// The bytes of a base64 `data:` URL, `body` being what follows its scheme.
fn inline(body: &str) -> Result<Bytes, String> {
    let (_, data) = body
        .split_once(";base64,")
        .ok_or("the data is not base64")?;
    if data.len() / 4 * 3 > MAX_BYTES {
        return Err("it is too large".into());
    }
    let data = percent_encoding::percent_decode_str(data).collect::<Vec<u8>>();
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map(Bytes::from)
        .map_err(|e| e.to_string())
}

/// Read a regular file; opened so that a pipe or a device in its place blocks nothing.
fn read_file(path: PathBuf) -> std::io::Result<Bytes> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("it is no regular file"));
    }
    let limit = u64::try_from(MAX_BYTES).unwrap_or(u64::MAX);
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() > MAX_BYTES {
        return Err(std::io::Error::other("it is too large"));
    }
    Ok(data.into())
}

/// Fetch a picture, following [`REDIRECTS`] redirects at most.
async fn fetch(mut url: Url) -> Result<Bytes, String> {
    let client = tokio::task::spawn_blocking(crate::http::client::shared)
        .await
        .map_err(|e| e.to_string())??;
    for _ in 0..=REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("a redirect to {}", url.scheme()));
        }
        let uri: http::Uri = url
            .as_str()
            .parse()
            .map_err(|e: http::uri::InvalidUri| e.to_string())?;
        let response = client.get(uri).await.map_err(|e| {
            let cause = std::error::Error::source(&e).map(ToString::to_string);
            cause.unwrap_or_else(|| e.to_string())
        })?;
        let status = response.status();
        if status.is_redirection() {
            let to = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|to| to.to_str().ok())
                .ok_or("a redirect to nowhere")?;
            url = url.join(to).map_err(|e| e.to_string())?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("the host answered {status}"));
        }
        return Limited::new(response.into_body(), MAX_BYTES)
            .collect()
            .await
            .map(|body| body.to_bytes())
            .map_err(|e| e.to_string());
    }
    Err("too many redirects".into())
}

/// A new image of the pixels in `data`, upright and within [`SIDE`]: a JPEG, or a PNG where
/// some of it is transparent.
fn render(data: &[u8]) -> Result<Picture, image::ImageError> {
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut frame = DynamicImage::from_decoder(decoder)?;
    if frame.width() > SIDE || frame.height() > SIDE {
        frame = frame.resize(SIDE, SIDE, image::imageops::FilterType::CatmullRom);
    }
    frame.apply_orientation(orientation);
    let mut bytes = Vec::new();
    let mime = if frame.color().has_alpha() {
        DynamicImage::from(frame.to_rgba8())
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)?;
        "image/png"
    } else {
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
        frame.to_rgb8().write_with_encoder(encoder)?;
        "image/jpeg"
    };
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
    let id = hash.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Picture {
        id,
        mime,
        bytes: bytes.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn png(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 40, 40, alpha]));
        if alpha == 255 {
            DynamicImage::from(DynamicImage::from(pixels).to_rgb8())
                .write_to(&mut out, ImageFormat::Png)
        } else {
            pixels.write_to(&mut out, ImageFormat::Png)
        }
        .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_picture_is_a_new_image_within_its_side() {
        let picture = render(&png(2000, 1000, 255)).unwrap();
        assert_eq!(picture.mime, "image/jpeg");
        let seen = image::load_from_memory(&picture.bytes).unwrap();
        assert_eq!((seen.width(), seen.height()), (512, 256));
        assert_eq!(picture.id.len(), 32);
        let clear = render(&png(64, 64, 100)).unwrap();
        assert_eq!(clear.mime, "image/png");
        assert_ne!(clear.id, picture.id);
    }

    #[test]
    fn what_is_no_picture_or_too_large_a_one_is_refused() {
        assert!(render(b"<svg onload='x'/>").is_err());
        assert!(render(&png(MAX_DIMENSION + 1, 1, 255)).is_err());
        assert!(render(&png(MAX_DIMENSION, MAX_DIMENSION, 100)).is_ok());
    }

    #[tokio::test]
    async fn work_given_up_while_it_waits_never_begins() {
        static TURN: Semaphore = Semaphore::const_new(1);
        let begun = Arc::new(AtomicUsize::new(0));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let counted = begun.clone();
        let first = tokio::spawn(one_at_a_time(&TURN, move || {
            counted.fetch_add(1, SeqCst);
            let _ = held.recv();
        }));
        while begun.load(SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        for _ in 0..5 {
            let counted = begun.clone();
            let next = one_at_a_time(&TURN, move || counted.fetch_add(1, SeqCst));
            let waited = tokio::time::timeout(Duration::from_millis(20), next).await;
            assert!(waited.is_err(), "the one given up runs on");
        }
        release.send(()).unwrap();
        let last = one_at_a_time(&TURN, || "done").await;
        assert_eq!(last, Ok("done"));
        assert_eq!(begun.load(SeqCst), 1, "none of those given up began");
    }

    /// A web server on the loopback that gives each path its answer, one a connection.
    async fn serve(answers: Vec<(&'static str, Vec<u8>)>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split(' ').nth(1).unwrap();
                let (_, answer) = answers.iter().find(|(at, _)| *at == path).unwrap();
                // Whoever reads no more of it hangs up.
                let _ = stream.write_all(answer).await;
            }
        });
        address
    }

    fn redirect(to: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn a_web_address_is_fetched_through_its_redirects() {
        let cover = png(8, 8, 255);
        let mut found = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            cover.len()
        )
        .into_bytes();
        found.extend(&cover);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        std::fs::write(&path, &cover).unwrap();
        let file = Url::from_file_path(&path).unwrap();
        // The body goes on past what is read of it, and says no length.
        let mut endless = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        endless.resize(endless.len() + MAX_BYTES + 1, 0);
        let host = serve(vec![
            ("/cover", found),
            ("/endless", endless),
            ("/moved", redirect("/cover")),
            ("/round", redirect("/round")),
            ("/file", redirect(file.as_str())),
        ])
        .await;
        let picture = load(&format!("{host}/moved")).await.unwrap();
        assert_eq!(picture.id, render(&cover).unwrap().id);
        let round = load(&format!("{host}/round")).await.unwrap_err();
        assert_eq!(round, "too many redirects");
        let file = load(&format!("{host}/file")).await.unwrap_err();
        assert_eq!(file, "a redirect to file");
        let endless = load(&format!("{host}/endless")).await.unwrap_err();
        assert_eq!(endless, "length limit exceeded");
    }

    #[tokio::test]
    async fn a_file_and_a_data_address_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover art.png");
        std::fs::write(&path, png(8, 8, 255)).unwrap();
        let address = Url::from_file_path(&path).unwrap();
        let from_file = load(address.as_str()).await.unwrap();

        let data = base64::engine::general_purpose::STANDARD.encode(png(8, 8, 255));
        let inline = load(&format!("data:image/png;base64,{data}"))
            .await
            .unwrap();
        assert_eq!(inline.id, from_file.id);

        for other in ["ftp://example.com/a.png", "art.png"] {
            assert!(load(other).await.is_err(), "{other}");
        }
        #[cfg(unix)]
        {
            for other in ["file:///dev/zero", "file:///"] {
                assert!(load(other).await.is_err(), "{other}");
            }
            let pipe = dir.path().join("pipe");
            nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
            let address = Url::from_file_path(&pipe).unwrap();
            assert!(
                load(address.as_str()).await.is_err(),
                "a pipe is not waited on"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_is_followed_to_a_picture_and_to_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (cover, notes) = (dir.path().join("cover.png"), dir.path().join("notes.txt"));
        std::fs::write(&cover, png(8, 8, 255)).unwrap();
        std::fs::write(&notes, "no picture").unwrap();
        let link = async |to: &std::path::Path| {
            let link = dir.path().join("link.png");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(to, &link).unwrap();
            load(Url::from_file_path(&link).unwrap().as_str()).await
        };
        let picture = link(&cover).await.unwrap();
        assert_eq!(picture.id, render(&png(8, 8, 255)).unwrap().id);
        assert!(link(std::path::Path::new("/dev/zero")).await.is_err());
        assert!(link(&notes).await.is_err());
        let notes = Url::from_file_path(&notes).unwrap();
        assert!(load(notes.as_str()).await.is_err(), "nor without a link");
    }

    #[tokio::test]
    async fn a_picture_past_the_size_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        // A picture all the same, were the rest read.
        let mut large = png(8, 8, 255);
        large.resize(MAX_BYTES + 1, 0);
        std::fs::write(&path, &large).unwrap();
        let address = Url::from_file_path(&path).unwrap();
        let refused = load(address.as_str()).await.unwrap_err();
        assert_eq!(refused, "it is too large");
        let data = base64::engine::general_purpose::STANDARD.encode(&large);
        let address = format!("data:image/png;base64,{data}");
        assert_eq!(load(&address).await.unwrap_err(), "it is too large");

        large.truncate(MAX_BYTES);
        std::fs::write(&path, &large).unwrap();
        let address = Url::from_file_path(&path).unwrap();
        assert!(load(address.as_str()).await.is_ok(), "and up to it is not");
    }
}
