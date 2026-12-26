/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A stream on one of the adapter's encoders: opened, tried, and fed.

use std::time::Duration;

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFTransform, MFT_FRIENDLY_NAME_Attribute,
};

use super::headers::Headers;
use super::library::Library;
use super::nv12::Converter;
use super::rate::{self, Rate};
use super::transform::{Stream, Transform, coded};
use crate::CaptureSettings;
use crate::capturer::fit::Size;
use crate::encoders::codec::{Codec, FRAME_KEY, Hardware, VIDEO_HEADER_LEN, push_video_header};
use crate::encoders::reference::Reference;
use crate::encoders::session::check_host_frame;
use crate::encoders::software_fullcolor;
use crate::windows::texture;

/// How long the encoder may take over a picture, far past what any takes and short of what a
/// viewer calls a hang.
const LONGEST: Duration = Duration::from_millis(500);
/// How long it may take over its first, for which some set up their engine.
const LONGEST_FIRST: Duration = Duration::from_secs(3);

/// The codecs the adapter's driver brings encoders of, in the order they are probed.
const CODECS: [Codec; 3] = [Codec::H264, Codec::H265, Codec::Av1];

/// Whether the adapter `luid` has a hardware encoder of any codec here, none of which is opened.
pub(crate) fn offered(luid: LUID) -> bool {
    Library::get().is_ok_and(|library| {
        CODECS
            .iter()
            .filter_map(|&codec| coded(codec))
            .any(|(subtype, _)| {
                library
                    .encoders(subtype, luid)
                    .is_ok_and(|found| !found.is_empty())
            })
    })
}

/// The codecs a stream comes up in on `device`, whose adapter is `luid` of `vendor`: each is
/// opened and tried as a session is.
///
/// # Errors
/// None does, and why.
pub(crate) fn probe_codecs(
    device: &ID3D11Device,
    luid: LUID,
    vendor: u32,
) -> Result<Vec<Codec>, String> {
    let mut refused = Vec::new();
    let served: Vec<Codec> = CODECS
        .into_iter()
        .filter(|&codec| {
            let settings = CaptureSettings {
                width: 1280,
                height: 720,
                codec,
                video_cbr_mode: true,
                ..Default::default()
            };
            MediaFoundationEncoder::new(&settings, device, luid, vendor)
                .map_err(|e| refused.push(format!("{}: {e}", codec.display())))
                .is_ok()
        })
        .collect();
    if served.is_empty() {
        return Err(refused.join("; "));
    }
    for why in refused {
        crate::log::debug!("[pixelflux] Media Foundation {why}.");
    }
    Ok(served)
}

/// What the encoder `activate` makes calls itself.
fn name_of(activate: &IMFActivate) -> String {
    let mut name = [0; 128];
    // SAFETY: the call writes no more than the room it is told of.
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None) } {
        Ok(()) => crate::windows::text(&name),
        Err(_) => "an unnamed encoder".into(),
    }
}

/// A transform that proved itself, and the headers it writes.
pub(super) struct Proven {
    pub transform: Transform,
    pub headers: Headers,
}

/// Open the transform `make` makes for `stream` and have it code `blank` twice, each a key frame.
///
/// # Errors
/// It refuses the stream, or is none a live picture can go through.
pub(super) fn prove(
    library: &'static Library,
    transform: IMFTransform,
    manager: Option<&IMFDXGIDeviceManager>,
    stream: &Stream,
    blank: &IMFMediaBuffer,
) -> Result<Proven, String> {
    let mut proven = Proven {
        transform: Transform::open(library, transform, manager, stream)?,
        headers: Headers::new(stream.codec),
    };
    for (count, wait) in [LONGEST_FIRST, LONGEST].into_iter().enumerate() {
        if count > 0
            && let Some(quantizer) = stream.quantizer
        {
            proven.transform.set_quantizer(quantizer)?;
        }
        let (_, kind) = proven.code(blank, stream, count as u64, true, wait)?;
        if kind != FRAME_KEY {
            return Err("the encoder codes no key frame when asked".into());
        }
    }
    Ok(proven)
}

impl Proven {
    /// The `count`th picture's unit as it goes out, and its frame kind.
    pub fn code(
        &mut self,
        picture: &IMFMediaBuffer,
        stream: &Stream,
        count: u64,
        key: bool,
        wait: Duration,
    ) -> Result<(Vec<u8>, u8), String> {
        let (time, next) = (stream.rate.time(count), stream.rate.time(count + 1));
        let unit = self
            .transform
            .code(picture, (time, next - time), key, wait)?;
        if count == 0
            && stream.codec != Codec::Av1
            && let Some(told) = self.transform.told()
        {
            self.headers.learn(&told);
        }
        self.headers.complete(unit)
    }
}

/// A stream of one codec and size.
pub struct MediaFoundationEncoder {
    /// `None` once it failed, until the caller opens another session.
    running: Option<Proven>,
    /// What the encoder reaches the device through.
    _manager: IMFDXGIDeviceManager,
    stream: Stream,
    converter: Converter,
    /// The texture host frames are uploaded into, and whether it is an R,G,B,A one.
    upload: Option<(ID3D11Texture2D, bool)>,
    library: &'static Library,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter: (LUID, u32),
    name: String,
    /// The session was asked for a constant quality, which its encoder does not have.
    fell_to_rate: bool,
    /// The next picture is the first of its stream.
    first: bool,
    /// The pictures coded so far.
    count: u64,
    last_size: Option<usize>,
    /// The caller frames the stream itself.
    omit_headers: bool,
}

// SAFETY: a session is driven by one thread at a time, and the device, its textures, and the
// encoder are free of any thread.
unsafe impl Send for MediaFoundationEncoder {}

impl MediaFoundationEncoder {
    /// Open a stream at the size, codec, and rate of `settings` on `device`, whose adapter is
    /// `luid` of `vendor`.
    ///
    /// # Errors
    /// No encoder of the adapter's takes the stream, and why. A 4:4:4 request is refused where the
    /// software encoder codes one, as none of these does.
    pub(crate) fn new(
        settings: &CaptureSettings,
        device: &ID3D11Device,
        luid: LUID,
        vendor: u32,
    ) -> Result<Self, String> {
        let side = |length: i32| u32::try_from(length).ok().filter(|n| *n > 0 && n % 2 == 0);
        let (Some(width), Some(height)) = (side(settings.width), side(settings.height)) else {
            return Err(format!(
                "no 4:2:0 picture is {}x{}",
                settings.width, settings.height
            ));
        };
        if settings.video_fullcolor && software_fullcolor(settings.codec) {
            return Err("it codes 4:2:0 alone".into());
        }
        let library = Library::get()?;
        let size = Size { width, height };
        let mut converter = Converter::new(device, size)?;
        // SAFETY: the call returns the device's own context.
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("the device has no context: {e}"))?;
        let engine = rate::engine(vendor);
        let opened = open(
            settings,
            library,
            device,
            luid,
            size,
            engine,
            &mut converter,
        )?;
        Ok(Self {
            running: Some(opened.proven),
            _manager: opened.manager,
            fell_to_rate: opened.stream.quantizer.is_none() && !settings.video_cbr_mode,
            stream: opened.stream,
            converter,
            upload: None,
            library,
            device: device.clone(),
            context,
            adapter: (luid, vendor),
            name: opened.name,
            first: true,
            count: 2,
            last_size: None,
            omit_headers: settings.omit_stripe_headers,
        })
    }

    /// Start the stream over in place, for what the encoder does not change as it runs.
    fn reopen(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        // Let go of first: an engine may have one session to give.
        self.running = None;
        let opened = open(
            settings,
            self.library,
            &self.device,
            self.adapter.0,
            self.stream.size,
            rate::engine(self.adapter.1),
            &mut self.converter,
        )?;
        self.running = Some(opened.proven);
        self._manager = opened.manager;
        self.stream = opened.stream;
        self.name = opened.name;
        self.first = true;
        self.count = 2;
        Ok(())
    }

    /// Encode `texture`, B,G,R,A of the stream's size on the session's device, at the quantizer
    /// `crf` selects or the stream's rate, as a key frame where `force_idr`, behind the wire's
    /// header, which names the picture `frame_number`.
    ///
    /// # Errors
    /// The picture was not coded. Where the encoder itself failed, every later call fails too,
    /// until the session is opened again.
    pub(crate) fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let running = self
            .running
            .as_mut()
            .ok_or("the Media Foundation encoder failed before")?;
        let picture = self.converter.convert(texture)?;
        let picture = self
            .library
            .surface(picture)
            .map_err(|e| format!("the picture cannot be handed to the encoder: {e}"))?;
        if let Some(quantizer) = &mut self.stream.quantizer {
            let asked = rate::quantizer(self.stream.codec, rate::engine(self.adapter.1), crf);
            if asked != *quantizer {
                running.transform.set_quantizer(asked)?;
                *quantizer = asked;
            }
        }
        let key = force_idr || self.first;
        let coded = running.code(&picture, &self.stream, self.count, key, LONGEST);
        self.count += 1;
        match coded {
            Ok((unit, kind)) => {
                self.first = false;
                self.last_size = Some(unit.len());
                if self.omit_headers {
                    return Ok(unit);
                }
                let mut framed = Vec::with_capacity(VIDEO_HEADER_LEN + unit.len());
                let Size { width, height } = self.stream.size;
                push_video_header(
                    &mut framed,
                    self.stream.codec,
                    kind,
                    frame_number as u16,
                    0,
                    width as u16,
                    height as u16,
                    self.last_reference(),
                );
                framed.extend_from_slice(&unit);
                Ok(framed)
            }
            Err(e) => {
                self.running = None;
                Err(e)
            }
        }
    }

    /// [`Self::encode`] for packed rows in memory, `rgba` naming their byte order.
    ///
    /// # Errors
    /// As there, and a frame shorter than the stream's size.
    pub fn encode_host(
        &mut self,
        pixels: &[u8],
        stride: usize,
        rgba: bool,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let Size { width, height } = self.stream.size;
        check_host_frame(pixels, stride, width as usize, height as usize)?;
        let upload = match self.upload.take() {
            Some((upload, order)) if order == rgba => upload,
            _ => texture(
                &self.device,
                self.stream.size,
                if rgba {
                    DXGI_FORMAT_R8G8B8A8_UNORM
                } else {
                    DXGI_FORMAT_B8G8R8A8_UNORM
                },
                D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
            )?,
        };
        // SAFETY: the rows span the texture, which was checked above.
        unsafe {
            self.context.UpdateSubresource(
                &upload,
                0,
                None,
                pixels.as_ptr().cast(),
                stride as u32,
                0,
            );
        }
        let coded = self.encode(&upload, frame_number, crf, force_idr);
        self.upload = Some((upload, rgba));
        coded
    }

    /// Apply a live change of the bitrate, the buffer, or the frame rate. An encoder that takes
    /// none as it runs starts its stream over.
    ///
    /// # Errors
    /// The stream did not come up again.
    pub fn reconfigure_rate(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        let Some(rate) = self.stream.rate.changed(settings) else {
            return Ok(());
        };
        let Some(running) = &self.running else {
            return Err("the Media Foundation encoder failed before".into());
        };
        if self.stream.quantizer.is_some() {
            self.stream.rate = rate;
            return Ok(());
        }
        match running.transform.set_rate(&rate, false) {
            Ok(()) => {
                self.stream.rate = rate;
                Ok(())
            }
            Err(e) => {
                crate::log::debug!("[pixelflux] {e} as it runs; its stream starts over.");
                self.reopen(settings)
            }
        }
    }

    pub fn codec(&self) -> Codec {
        self.stream.codec
    }

    /// The encoder's own name, and what drives it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the stream runs at a constant rate, which it also does where its encoder has no
    /// constant quality.
    pub fn is_cbr(&self) -> bool {
        self.stream.quantizer.is_none()
    }

    /// Whether the session runs at a constant rate though asked for a constant quality.
    pub fn fell_to_rate(&self) -> bool {
        self.fell_to_rate
    }

    /// The bytes of the last picture's unit.
    pub fn last_size(&self) -> Option<usize> {
        self.last_size
    }

    /// Never: the pictures are 4:2:0 at limited range.
    pub fn is_fullcolor(&self) -> bool {
        false
    }

    pub fn is_full_range(&self) -> bool {
        false
    }

    /// The encoder names no picture it predicts from.
    pub fn last_reference(&self) -> Reference {
        Reference::Untracked
    }

    /// Nothing can be left out of the predictions of an encoder that names none.
    pub fn invalidate_reference(&mut self, _frame_id: u16) -> bool {
        false
    }
}

/// An encoder that takes a stream, as it was opened.
struct Opened {
    proven: Proven,
    manager: IMFDXGIDeviceManager,
    stream: Stream,
    name: String,
}

/// Open the first encoder of the adapter `luid` that takes a stream of `settings` at `size`: at a
/// constant quality where that is asked for and the encoder has one, else at the bitrate.
fn open(
    settings: &CaptureSettings,
    library: &'static Library,
    device: &ID3D11Device,
    luid: LUID,
    size: Size,
    engine: Hardware,
    converter: &mut Converter,
) -> Result<Opened, String> {
    let codec = settings.codec;
    let (subtype, _) =
        coded(codec).ok_or_else(|| format!("Media Foundation codes no {}", codec.display()))?;
    let manager = library
        .device_manager(device)
        .map_err(|e| format!("the device cannot be shared with an encoder: {e}"))?;
    let black = texture(
        device,
        size,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
    )?;
    let blank = library
        .surface(converter.convert(&black)?)
        .map_err(|e| format!("a picture cannot be handed to an encoder: {e}"))?;
    let constant_rate = CaptureSettings {
        video_cbr_mode: true,
        ..settings.clone()
    };
    let bound = |qp| codec.hardware_quantizer_bound(engine, qp);
    let mut streams = vec![Stream {
        codec,
        size,
        rate: Rate::new(&constant_rate),
        quantizer: None,
        bounds: (bound(settings.video_min_qp), bound(settings.video_max_qp)),
    }];
    if !settings.video_cbr_mode {
        let crf = settings.video_crf.max(0) as u32;
        let quality = Stream {
            rate: Rate::new(settings),
            quantizer: Some(rate::quantizer(codec, engine, crf)),
            ..streams[0]
        };
        streams.insert(0, quality);
    }
    let mut refused = Vec::new();
    for stream in streams {
        // Listed again for each: an entry gives the encoder it made before, shut down as it is.
        let found = library
            .encoders(subtype, luid)
            .map_err(|e| format!("the encoders cannot be listed: {e}"))?;
        for activate in &found {
            let name = name_of(activate);
            // SAFETY: the call makes the encoder, which the session shuts down.
            let proven = unsafe { activate.ActivateObject::<IMFTransform>() }
                .map_err(|e| format!("it cannot be made: {e}"))
                .and_then(|made| prove(library, made, Some(&manager), &stream, &blank));
            match proven {
                Ok(proven) => {
                    return Ok(Opened {
                        proven,
                        manager,
                        stream,
                        name,
                    });
                }
                Err(e) => refused.push(format!("{name}: {e}")),
            }
        }
    }
    refused.dedup();
    Err(if refused.is_empty() {
        format!("the adapter has no {} encoder", codec.display())
    } else {
        refused.join("; ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoders::codec::{VIDEO_HEADER_LEN, unit_frame_type};
    use crate::encoders::{FrameSource, MEDIA_FOUNDATION};
    use crate::windows::adapters;
    use std::time::Instant;

    /// Every codec an adapter is said to serve through Media Foundation streams: a key frame
    /// first and where asked, none otherwise, each picture's unit before the next picture, and
    /// smaller units after the bitrate was cut.
    #[test]
    #[ignore = "requires an adapter with a hardware encoder"]
    fn gpu_media_foundation_streams_what_it_serves() {
        const FRAMES: u64 = 120;
        let (width, height) = (1920usize, 1080usize);
        let mut streamed = 0;
        for listed in adapters::list() {
            let index = listed.adapter.index;
            for (codec, backend, _) in adapters::probe(index).unwrap_or_default() {
                if backend != MEDIA_FOUNDATION {
                    continue;
                }
                let mut settings = CaptureSettings {
                    width: width as i32,
                    height: height as i32,
                    codec,
                    target_fps: 60.0,
                    video_bitrate_kbps: 20_000,
                    video_cbr_mode: true,
                    ..Default::default()
                };
                let host = FrameSource::Host { rgba: false };
                let (mut session, _) =
                    adapters::open_media_foundation(&settings, host, index).unwrap();
                let mut picture = vec![0u8; width * height * 4];
                let (mut before, mut after) = (0, 0);
                let begun = Instant::now();
                for count in 0..FRAMES {
                    if count == FRAMES / 2 {
                        settings.video_bitrate_kbps = 2_000;
                        session.reconfigure_rate(&settings).unwrap();
                    }
                    let mut noise = count as u32 | 1;
                    for value in picture.iter_mut().step_by(7) {
                        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        *value = (noise >> 24) as u8;
                    }
                    let asked = count == FRAMES / 4;
                    let unit = session
                        .encode_host(&picture, width * 4, false, count, 25, asked)
                        .unwrap();
                    let unit = &unit[VIDEO_HEADER_LEN..];
                    let key = unit_frame_type(codec, unit) == FRAME_KEY;
                    if count < FRAMES / 2 {
                        assert_eq!(key, count == 0 || asked, "{} at {count}", codec.display());
                        before += unit.len();
                    } else {
                        after += unit.len();
                    }
                }
                println!(
                    "{} on {}: {:.2} ms a picture, {before} bytes at 20 Mbit/s, {after} at 2",
                    codec.display(),
                    session.name(),
                    begun.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64
                );
                assert!(after < before / 2);
                streamed += 1;
            }
        }
        assert!(
            streamed > 0,
            "no adapter serves a codec through Media Foundation"
        );
    }
}
