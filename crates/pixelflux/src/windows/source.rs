/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One open capture of a monitor: the way in that the system gives, the adapter it runs on, and
//! what its pictures go through.
//!
//! The ways are tried in order: Windows.Graphics.Capture, whose frames come to any adapter and
//! which tells when the monitor is gone; Desktop Duplication, which works where the first is
//! missing or refused; GDI, which reads the screen anywhere.
//! `PIXELFLUX_WINDOWS_CAPTURE` names the one to use alone, as `wgc`, `dda`, or `gdi`. While Windows
//! shows a desktop of its own, the pictures of who may capture that come first (`secure`).

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIFactory1, IDXGIOutput6};
use windows::core::Interface;

use super::adapters::{self, Gpu, Listed};
use super::dda::Dda;
use super::gdi::Gdi;
use super::monitors::{self, Monitor};
use super::secure::{Order, secure};
use super::stage::{Reads, Stage};
use super::wgc::{self, Wgc};
use crate::CaptureSettings;
use crate::capturer::adapters::{Wanted, choose};
use crate::capturer::fit::{Geometry, Size, fit};
use crate::capturer::{Capturer, Lost, Payload};
use crate::encoders::overlay::Marked;
use crate::encoders::{Codec, FrameSource};
use crate::geometry::{Physical, Rectangle};
use crate::pipeline::X11Pipeline;

/// A way to capture a monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Wgc,
    Dda,
    Gdi,
}

const WAYS: [(Way, &str); 3] = [(Way::Wgc, "wgc"), (Way::Dda, "dda"), (Way::Gdi, "gdi")];

/// The ways to try, starting `skipped` after the first; the one `named`, alone, where it is one.
fn ways(named: &str, skipped: usize) -> Vec<Way> {
    let named = named.to_ascii_lowercase();
    if let Some((way, _)) = WAYS.iter().find(|(_, name)| *name == named) {
        return vec![*way];
    }
    let from = skipped % WAYS.len();
    WAYS[from..]
        .iter()
        .chain(&WAYS[..from])
        .map(|w| w.0)
        .collect()
}

/// An open capture.
pub(super) struct Source {
    pub capturer: Box<dyn Capturer>,
    pub geometry: Geometry,
    pub monitor: Monitor,
    /// The adapter that captures; `None` where GDI reads the screen.
    pub gpu: Option<Gpu>,
    /// The adapter that encodes, -1 for the CPU.
    pub encode: i32,
    /// Why no picture reaches an encoder where it was composed, if so.
    pub carried: Option<String>,
    /// The ways that were refused before this one, and why.
    pub declined: Vec<(&'static str, String)>,
    stage: Option<Stage>,
    marked: Marked,
    /// Goes stale with the adapters; `None` where the system has none and GDI captures.
    factory: Option<IDXGIFactory1>,
    white: Option<f32>,
}

/// What a way in is opened with.
struct Ask<'a> {
    monitor: &'a Monitor,
    listed: &'a [Listed],
    /// The SDR white of an HDR desktop.
    white: Option<f32>,
    /// The adapter Windows.Graphics.Capture is to capture on.
    adapter: Option<i32>,
    /// A device to go on with, where it is still the one to capture on.
    kept: Option<&'a Gpu>,
    /// Whether the stream has shown a picture before.
    shown: bool,
    cursor: bool,
    /// The size a picture of a size is streamed at.
    fit: &'a dyn Fn(Size) -> Geometry,
}

/// What one way in gave.
struct Opened {
    capturer: Box<dyn Capturer>,
    stage: Option<Stage>,
    gpu: Option<Gpu>,
    geometry: Geometry,
}

/// The SDR white of `monitor`, as a multiple of 80 nits, where its desktop is an HDR one.
fn hdr_white(listed: &[Listed], monitor: &Monitor) -> Option<f32> {
    let output: IDXGIOutput6 = adapters::output(listed, monitor)?.cast().ok()?;
    // SAFETY: the call fills the description it returns.
    let desc = unsafe { output.GetDesc1() }.ok()?;
    (desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
        .then(|| monitors::path(&monitor.device).map_or(1.0, |path| path.white))
}

/// Whether two rectangles are the same place.
fn same_place(a: &RECT, b: &RECT) -> bool {
    (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
}

impl Source {
    /// Open a capture of the monitor on the display `device`, on `kept` where that is still the
    /// adapter to capture on, trying the ways from the `skipped`th on. `shown` says that the
    /// stream has had a picture before.
    ///
    /// # Errors
    /// The monitor is not there, or no way captures it.
    pub fn open(
        settings: &CaptureSettings,
        device: &str,
        kept: Option<Gpu>,
        skipped: usize,
        shown: bool,
    ) -> Result<Self, String> {
        let monitor = monitors::on(device).ok_or_else(|| format!("{device} shows no monitor"))?;
        let factory = adapters::factory()?;
        let listed = adapters::list();
        let own = adapters::own(&listed, &monitor);
        let neutral: Vec<_> = listed.iter().map(|a| a.adapter.clone()).collect();
        let wanted = if settings.use_cpu {
            Wanted::Software
        } else {
            Wanted::of(settings.encode_node_index, &settings.auto_gpu)
        };
        let choice = choose(&neutral, own, wanted, |a| {
            adapters::encodes(a.index, settings.codec)
        });
        if let Some(refused) = &choice.refused {
            eprintln!("[Windows] The adapter asked for is not used: {refused}.");
        }
        let white = hdr_white(&listed, &monitor);
        let mut declined = Vec::new();
        let size = Size {
            width: monitor.width(),
            height: monitor.height(),
        };
        if let Some(secure) = secure() {
            let geometry = fit(settings, size);
            let order = Order {
                x: monitor.bounds.left,
                y: monitor.bounds.top,
                width: size.width,
                height: size.height,
                output_width: geometry.output.width,
                output_height: geometry.output.height,
                pointer: settings.capture_cursor,
            };
            match secure.show(order) {
                Ok(handed) => {
                    return Ok(Self {
                        capturer: Box::new(handed),
                        geometry,
                        monitor,
                        gpu: None,
                        encode: choice.encode,
                        carried: Some("another process captures".into()),
                        declined,
                        stage: None,
                        marked: Marked::new(settings),
                        factory: Some(factory),
                        white,
                    });
                }
                Err(why) => {
                    eprintln!("[Windows] The desktop Windows keeps for itself is not shown: {why}");
                    declined.push(("the secure-desktop helper", why));
                }
            }
        }
        let ask = Ask {
            monitor: &monitor,
            listed: &listed,
            white,
            adapter: choice.capture,
            kept: kept.as_ref(),
            shown,
            cursor: settings.capture_cursor,
            fit: &|size| fit(settings, size),
        };
        let named = std::env::var("PIXELFLUX_WINDOWS_CAPTURE").unwrap_or_default();
        for way in ways(&named, skipped) {
            let name = match way {
                Way::Wgc => wgc::PATH,
                Way::Dda => "Desktop Duplication",
                Way::Gdi => "GDI",
            };
            match Self::by(way, &ask) {
                Ok(Opened {
                    capturer,
                    stage,
                    gpu,
                    geometry,
                }) => {
                    let carried = choice.carried.clone().or_else(|| {
                        let on = gpu.as_ref().map(|g| g.adapter.index);
                        (on != Some(choice.encode))
                            .then(|| format!("{name} gives no texture on the encoder's adapter"))
                    });
                    return Ok(Self {
                        capturer,
                        geometry,
                        monitor,
                        gpu,
                        encode: choice.encode,
                        carried,
                        declined,
                        stage,
                        marked: Marked::new(settings),
                        factory: Some(factory),
                        white,
                    });
                }
                Err(why) => {
                    crate::log::debug!("[Windows] {name} is not used: {why}.");
                    declined.push((name, why));
                }
            }
        }
        Err(declined
            .iter()
            .map(|(name, why)| format!("{name}: {why}"))
            .collect::<Vec<_>>()
            .join("; "))
    }

    /// Open a capture of the monitor on the display `device` whose pictures are read from memory at
    /// the size `output`, for another process (`secure`), trying the ways that work on every
    /// desktop from the `skipped`th on: the one that draws the pointer first where `pointer`.
    ///
    /// # Errors
    /// The monitor is not there, or no way captures it.
    pub fn exact(
        device: &str,
        output: Size,
        pointer: bool,
        skipped: usize,
    ) -> Result<Self, String> {
        let monitor = monitors::on(device).ok_or_else(|| format!("{device} shows no monitor"))?;
        let factory = adapters::factory().ok();
        let listed = adapters::list();
        let white = hdr_white(&listed, &monitor);
        let mut ways = [Way::Dda, Way::Gdi];
        if pointer != (skipped % 2 == 1) {
            ways.reverse();
        }
        let ask = Ask {
            monitor: &monitor,
            listed: &listed,
            white,
            adapter: None,
            kept: None,
            shown: false,
            cursor: pointer,
            fit: &|source| Geometry { source, output },
        };
        let Opened {
            capturer,
            stage,
            gpu,
            geometry,
        } = Self::by(ways[0], &ask).or_else(|first| {
            Self::by(ways[1], &ask).map_err(|second| format!("{first}; {second}"))
        })?;
        Ok(Self {
            capturer,
            geometry,
            monitor,
            gpu,
            encode: -1,
            carried: None,
            declined: Vec::new(),
            stage,
            marked: Marked::new(&CaptureSettings::default()),
            factory,
            white,
        })
    }

    /// Open one way.
    fn by(way: Way, ask: &Ask<'_>) -> Result<Opened, String> {
        let Ask {
            monitor,
            listed,
            white,
            cursor,
            ..
        } = *ask;
        let on = |index: Option<i32>| match ask.kept {
            Some(gpu) if Some(gpu.adapter.index) == index && gpu.standing().is_ok() => {
                Ok(gpu.clone())
            }
            _ => Gpu::open(listed.iter().find(|a| Some(a.adapter.index) == index)),
        };
        let (capturer, gpu): (Box<dyn Capturer>, Gpu) = match way {
            Way::Wgc => {
                let gpu = on(ask.adapter)?;
                (Box::new(Wgc::open(&gpu, monitor, white, cursor)?), gpu)
            }
            Way::Dda => {
                let output =
                    adapters::output(listed, monitor).ok_or("no adapter lists the monitor")?;
                // SAFETY: the parent of an output is its adapter.
                let parent: IDXGIAdapter1 = unsafe { output.GetParent() }
                    .map_err(|e| format!("the output has no adapter: {e}"))?;
                let index = adapters::index_of(listed, parent);
                let gpu = on(index)?;
                (
                    Box::new(Dda::open(&gpu, &output, white, cursor, ask.shown)?),
                    gpu,
                )
            }
            Way::Gdi => {
                let geometry = (ask.fit)(Size {
                    width: monitor.width(),
                    height: monitor.height(),
                });
                let capturer = Box::new(Gdi::open(monitor, geometry, cursor)?);
                return Ok(Opened {
                    capturer,
                    stage: None,
                    gpu: None,
                    geometry,
                });
            }
        };
        let facts = capturer.facts();
        let geometry = (ask.fit)(Size {
            width: facts.width,
            height: facts.height,
        });
        let stage = Stage::new(&gpu, geometry, facts.hdr_white)?;
        Ok(Opened {
            capturer,
            stage: Some(stage),
            gpu: Some(gpu),
            geometry,
        })
    }

    /// Where the encoder's frames come from: the capture's textures where the adapter they lie on
    /// encodes, else memory.
    pub fn frames(&self, codec: Codec) -> FrameSource {
        match &self.gpu {
            Some(gpu)
                if gpu.adapter.index == self.encode
                    && codec != Codec::Jpeg
                    && adapters::encodes(self.encode, codec) =>
            {
                FrameSource::Texture {
                    device: gpu.device.as_raw(),
                }
            }
            _ => FrameSource::Host { rgba: false },
        }
    }

    /// Whether the source still stands, asked now and then: a monitor that shows nothing new says
    /// nothing of its own.
    ///
    /// # Errors
    /// Why it does not.
    pub fn check(&mut self) -> Result<(), Lost> {
        if let Some(gpu) = &self.gpu {
            gpu.standing().map_err(|reason| Lost {
                device: true,
                reason,
            })?;
        }
        let (bounds, device, _) = monitors::info(self.monitor.handle)
            .ok_or_else(|| Lost::source("the monitor is gone"))?;
        if device != self.monitor.device || !same_place(&bounds, &self.monitor.bounds) {
            return Err(Lost::source("the monitor moved or changed its mode"));
        }
        // A factory goes stale with the adapters, the outputs, and their color.
        // SAFETY: the call reads the factory's state.
        if let Some(factory) = &self.factory
            && !unsafe { factory.IsCurrent() }.as_bool()
        {
            self.factory = Some(adapters::factory().map_err(Lost::source)?);
            if self.white.is_some() != hdr_white(&adapters::list(), &self.monitor).is_some() {
                return Err(Lost::source("the monitor's HDR was switched"));
            }
            // The displays were arranged anew. The monitor may have been elsewhere since the last look
            // and be back, and this capture can go on showing the place in between.
            if self.capturer.facts().path == wgc::PATH {
                return Err(Lost::source("the displays were arranged anew"));
            }
        }
        if let Some(white) = self.white
            && monitors::path(&device).is_some_and(|path| path.white != white)
        {
            return Err(Lost::source("the brightness of SDR content was changed"));
        }
        Ok(())
    }

    /// The capture took a new picture.
    pub fn renew(&mut self) {
        if let Some(stage) = &mut self.stage {
            stage.renew();
        }
    }

    /// Put the watermark, where there is one, on the picture about to be coded, and add where that
    /// changes it to `changed`.
    ///
    /// # Errors
    /// The device does not draw it.
    pub fn place_mark(
        &mut self,
        changed: &mut Vec<Rectangle<i32, Physical>>,
    ) -> Result<(), String> {
        let Size { width, height } = self.geometry.output;
        let known = changed.len();
        self.marked
            .place((width as i32, height as i32), false, changed);
        match (self.marked.watermark(), &mut self.stage) {
            (Some(watermark), Some(stage)) => stage.mark(watermark, &changed[known..]),
            _ => Ok(()),
        }
    }

    /// The newest picture's rows, which a still screen's exact pixels are cut from.
    pub fn rows(&mut self) -> Option<(&[u8], usize)> {
        self.picture(Reads::Memory).ok()?.map(Payload::rows)
    }

    /// The newest picture as a session `reads` it; `None` before the first.
    ///
    /// # Errors
    /// The device drew or read it not.
    pub fn picture(&mut self, reads: Reads) -> Result<Option<Payload<'_>>, String> {
        let Some(picture) = self.capturer.picture() else {
            return Ok(None);
        };
        match (picture.payload, &mut self.stage) {
            (Payload::Texture(texture), Some(stage)) => {
                stage.payload(texture, picture.changed, reads).map(Some)
            }
            (Payload::Rows { data, stride, .. }, _) if self.marked.watermark().is_some() => {
                let Size { width, height } = self.geometry.output;
                let (width, height) = (width as i32, height as i32);
                // GDI does not tell where the screen changed.
                let whole = [Rectangle::new((0, 0).into(), (width, height).into())];
                let rows = self.marked.draw(data, stride, (width, height), &whole);
                Ok(Some(Payload::bgra(rows, stride)))
            }
            (payload, _) => Ok(Some(payload)),
        }
    }
}

/// Where `pipeline` reads its pictures.
pub(super) fn reads(pipeline: &X11Pipeline) -> Reads {
    match pipeline.source() {
        FrameSource::Texture { .. } => Reads::Texture,
        FrameSource::Host { .. } if pipeline.reads_by_dma() => Reads::PinnedMemory,
        FrameSource::Host { .. } => Reads::Memory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A named way is the only one tried, and one that gave no picture goes behind the others.
    #[test]
    fn the_ways_are_tried_in_order() {
        assert_eq!(ways("", 0), [Way::Wgc, Way::Dda, Way::Gdi]);
        assert_eq!(ways("other", 1), [Way::Dda, Way::Gdi, Way::Wgc]);
        assert_eq!(ways("", 5), [Way::Gdi, Way::Wgc, Way::Dda]);
        assert_eq!(ways("DDA", 2), [Way::Dda]);
    }
}
