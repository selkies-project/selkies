/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Compositor-independent description of a Linux DRM PRIME DMA-BUF frame.
//!
//! External GPU producers (Vulkan, OpenGL, GBM, V4L2, Wayland, DRI3) can describe an exported
//! DMA-BUF with [`DmabufDesc`] and pass it straight into [`super::FrameEncoder::encode_dmabuf_desc`]
//! or [`crate::AppPipeline::push_dmabuf`] without constructing a compositor-specific buffer type.

use std::os::fd::{AsRawFd, RawFd};

use smithay::backend::allocator::Buffer as _;
use smithay::backend::allocator::dmabuf::Dmabuf;

/// DRM FourCC `AR24`: 32-bit B,G,R,A bytes in little-endian memory.
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// DRM FourCC `XR24`: 32-bit B,G,R,X bytes in little-endian memory.
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// DRM FourCC `AB24`: 32-bit R,G,B,A bytes in little-endian memory.
pub const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
/// DRM FourCC `XB24`: 32-bit R,G,B,X bytes in little-endian memory.
pub const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;

/// Pitch-linear memory layout (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Unspecified or implicit layout (`DRM_FORMAT_MOD_INVALID`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// One memory plane of a Linux DRM PRIME DMA-BUF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmabufPlane {
    /// Borrowed DMA-BUF file descriptor, valid for the duration of the encode call.
    pub fd: RawFd,
    /// Byte offset from the start of the DMA-BUF object to this plane's first row.
    pub offset: u32,
    /// Row stride (pitch) in bytes.
    pub stride: u32,
}

/// Compositor-independent description of a Linux DRM PRIME DMA-BUF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufDesc {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// DRM FourCC pixel format code (for example [`DRM_FORMAT_ABGR8888`] for R,G,B,A bytes).
    pub drm_format: u32,
    /// DRM format modifier (for example [`DRM_FORMAT_MOD_LINEAR`]).
    pub modifier: u64,
    /// Up to four plane descriptors; only `&planes[..num_planes]` are active.
    pub planes: [DmabufPlane; 4],
    /// Number of active planes in `planes` (`1..=4`).
    pub num_planes: usize,
}

impl DmabufDesc {
    /// Construct a single-plane DMA-BUF description (the standard layout for linear or tiled
    /// packed 32-bit RGB buffers).
    #[must_use]
    pub const fn single_plane(
        width: u32,
        height: u32,
        drm_format: u32,
        modifier: u64,
        fd: RawFd,
        offset: u32,
        stride: u32,
    ) -> Self {
        let mut planes = [DmabufPlane {
            fd: -1,
            offset: 0,
            stride: 0,
        }; 4];
        planes[0] = DmabufPlane { fd, offset, stride };
        Self {
            width,
            height,
            drm_format,
            modifier,
            planes,
            num_planes: 1,
        }
    }

    /// The active planes of this DMA-BUF (`1..=4`).
    #[must_use]
    pub fn planes(&self) -> &[DmabufPlane] {
        let count = self.num_planes.min(self.planes.len());
        &self.planes[..count]
    }
}

impl From<&Dmabuf> for DmabufDesc {
    fn from(dmabuf: &Dmabuf) -> Self {
        let mut planes = [DmabufPlane {
            fd: -1,
            offset: 0,
            stride: 0,
        }; 4];
        let mut num_planes = 0usize;
        for ((handle, stride), offset) in dmabuf
            .handles()
            .zip(dmabuf.strides())
            .zip(dmabuf.offsets())
            .take(4)
        {
            planes[num_planes] = DmabufPlane {
                fd: handle.as_raw_fd(),
                offset,
                stride,
            };
            num_planes += 1;
        }
        let fmt = dmabuf.format();
        Self {
            width: dmabuf.width(),
            height: dmabuf.height(),
            drm_format: fmt.code as u32,
            modifier: u64::from(fmt.modifier),
            planes,
            num_planes,
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::allocator::{Fourcc, Modifier};

    use super::*;

    #[test]
    fn the_drm_codes_are_the_fourccs_the_compositor_names() {
        assert_eq!(DRM_FORMAT_ARGB8888, Fourcc::Argb8888 as u32);
        assert_eq!(DRM_FORMAT_XRGB8888, Fourcc::Xrgb8888 as u32);
        assert_eq!(DRM_FORMAT_ABGR8888, Fourcc::Abgr8888 as u32);
        assert_eq!(DRM_FORMAT_XBGR8888, Fourcc::Xbgr8888 as u32);
        assert_eq!(DRM_FORMAT_MOD_LINEAR, u64::from(Modifier::Linear));
        assert_eq!(DRM_FORMAT_MOD_INVALID, u64::from(Modifier::Invalid));
    }

    #[test]
    fn a_single_plane_description_lists_that_plane_alone() {
        let desc = DmabufDesc::single_plane(640, 480, DRM_FORMAT_ABGR8888, 0, 7, 64, 2560);
        assert_eq!(desc.planes().len(), 1);
        assert_eq!(
            desc.planes()[0],
            DmabufPlane {
                fd: 7,
                offset: 64,
                stride: 2560
            }
        );
    }

    #[test]
    fn a_plane_count_past_four_lists_four() {
        let mut desc = DmabufDesc::single_plane(2, 2, DRM_FORMAT_XRGB8888, 0, 3, 0, 8);
        desc.num_planes = 9;
        assert_eq!(desc.planes().len(), 4);
    }

    #[test]
    fn a_compositor_buffer_is_described_by_its_own_fields() {
        let memfd = std::fs::File::open("/dev/null")
            .map(std::os::fd::OwnedFd::from)
            .expect("a descriptor stands in for the buffer's");
        let mut builder = Dmabuf::builder(
            (320, 240),
            Fourcc::Xbgr8888,
            Modifier::Linear,
            smithay::backend::allocator::dmabuf::DmabufFlags::empty(),
        );
        builder.add_plane(memfd, 128, 1280);
        let dmabuf = builder.build().expect("a one-plane buffer");
        let desc = DmabufDesc::from(&dmabuf);
        assert_eq!((desc.width, desc.height), (320, 240));
        assert_eq!(desc.drm_format, DRM_FORMAT_XBGR8888);
        assert_eq!(desc.modifier, DRM_FORMAT_MOD_LINEAR);
        assert_eq!(desc.planes().len(), 1);
        let plane = desc.planes()[0];
        assert_eq!((plane.offset, plane.stride), (128, 1280));
        assert!(plane.fd >= 0);
    }
}
