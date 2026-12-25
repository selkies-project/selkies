/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Zero-copy linear-memory display-list packer for the WebGL 2 browser renderer.
//!
//! [`PackedBatch`] lowers a [`selkies_ui::batch::UiFrame`] into one contiguous `Vec<i32>` word
//! stream alongside owned [`UiInstance`] records and texture upload byte buffers. A browser host
//! reads the packed header and tables directly from WebAssembly linear memory without JSON
//! serialization or intermediate copies:
//!
//! - Header (`9` `i32` words): `[instances_ptr, instance_count, clear_r, clear_g, clear_b,
//!   clear_a, call_count, upload_count, release_count]`
//! - Draw calls (`call_count * 8` `i32` words): `[first_instance, count, tex_id, has_clip,
//!   clip_x, clip_y, clip_w, clip_h]`
//! - Texture uploads (`upload_count * 8` `i32` words): `[tex_id, is_full, x, y, width, height,
//!   bpp, pixels_ptr]`
//! - Texture releases (`release_count` `i32` words): `[tex_id]`

use selkies_ui::batch::{
    UiCmd, UiFrame, UiInstance, UiTextureFormat, UiTextureId, UiTextureUpload,
};

/// Number of `i32` words in the [`PackedBatch`] header.
pub const HEADER_WORDS: usize = 9;

/// Number of `i32` words per coalesced draw call entry.
pub const DRAW_CALL_WORDS: usize = 8;

/// Number of `i32` words per texture upload entry.
pub const UPLOAD_WORDS: usize = 8;

/// Number of `i32` words per texture release entry.
pub const RELEASE_WORDS: usize = 1;

/// Coalesced instanced draw call metadata accumulated before serializing into [`PackedBatch::words`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DrawCall {
    first_instance: i32,
    count: i32,
    tex_id: UiTextureId,
    clip: Option<[i32; 4]>,
}

/// Owned linear-memory display-list buffer shared with a WebGL 2 host over WebAssembly memory.
///
/// Pointers encoded in [`PackedBatch::words`] (`instances_ptr` and each upload's `pixels_ptr`)
/// remain valid until the next call to [`PackedBatch::pack`] or until this `PackedBatch` is
/// dropped.
#[derive(Clone, Debug, Default)]
pub struct PackedBatch {
    instances: Vec<UiInstance>,
    words: Vec<i32>,
    upload_buffers: Vec<Vec<u8>>,
}

impl PackedBatch {
    /// Creates an empty [`PackedBatch`] with no allocated draw calls or buffers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Lowers `frame` into packed 80-byte [`UiInstance`] records and a flat `i32` command stream.
    ///
    /// Consecutive drawable commands sharing the same `(tex_id, clip_rect)` are coalesced into a
    /// single instanced draw call. Texture upload pixel payloads are cloned into owned buffers so
    /// their encoded linear-memory pointers stay valid until the next `pack` call.
    pub fn pack(&mut self, frame: &UiFrame) {
        self.instances.clear();
        self.words.clear();
        self.upload_buffers.clear();

        let mut clip_stack: Vec<[i32; 4]> = Vec::new();
        let mut calls: Vec<DrawCall> = Vec::new();

        for &cmd in &frame.cmds {
            match cmd {
                UiCmd::Clip { x, y, w, h } => {
                    clip_stack.push([
                        x.round() as i32,
                        y.round() as i32,
                        w.max(0.0).round() as i32,
                        h.max(0.0).round() as i32,
                    ]);
                }
                UiCmd::Unclip => {
                    clip_stack.pop();
                }
                UiCmd::Rect {
                    x,
                    y,
                    w,
                    h,
                    radius,
                    border_width,
                    fill,
                    border_color,
                } => {
                    let instance =
                        UiInstance::rect([x, y, w, h], radius, border_width, fill, border_color);
                    push_instance(
                        &mut self.instances,
                        &mut calls,
                        instance,
                        0,
                        clip_stack.last().copied(),
                    );
                }
                UiCmd::Image {
                    x,
                    y,
                    w,
                    h,
                    uv,
                    texture,
                    tint,
                    radius,
                } => {
                    let instance = UiInstance::image([x, y, w, h], uv, tint, radius);
                    push_instance(
                        &mut self.instances,
                        &mut calls,
                        instance,
                        texture,
                        clip_stack.last().copied(),
                    );
                }
                UiCmd::Glyph {
                    x,
                    y,
                    w,
                    h,
                    uv,
                    texture,
                    color,
                } => {
                    let instance = UiInstance::glyph([x, y, w, h], uv, color);
                    push_instance(
                        &mut self.instances,
                        &mut calls,
                        instance,
                        texture,
                        clip_stack.last().copied(),
                    );
                }
            }
        }

        // Own every upload buffer before capturing raw pointers so none can be invalidated.
        self.upload_buffers.reserve(frame.uploads.len());
        for upload in &frame.uploads {
            let pixels = match upload {
                UiTextureUpload::Full { pixels, .. } | UiTextureUpload::SubRect { pixels, .. } => {
                    pixels
                }
            };
            self.upload_buffers.push(pixels.clone());
        }

        let clear = frame.clear_color.unwrap_or([0.0; 4]);
        let clear_r = channel_to_u8_i32(clear[0]);
        let clear_g = channel_to_u8_i32(clear[1]);
        let clear_b = channel_to_u8_i32(clear[2]);
        let clear_a = channel_to_u8_i32(clear[3]);

        let instances_ptr = if self.instances.is_empty() {
            0
        } else {
            self.instances.as_ptr() as usize as i32
        };

        let total_words = HEADER_WORDS
            + calls.len() * DRAW_CALL_WORDS
            + frame.uploads.len() * UPLOAD_WORDS
            + frame.releases.len() * RELEASE_WORDS;
        self.words.reserve(total_words);

        // Header: 9 i32 words.
        self.words.extend_from_slice(&[
            instances_ptr,
            self.instances.len() as i32,
            clear_r,
            clear_g,
            clear_b,
            clear_a,
            calls.len() as i32,
            frame.uploads.len() as i32,
            frame.releases.len() as i32,
        ]);

        // Draw calls: 8 i32 words per call.
        for call in &calls {
            let (has_clip, clip_x, clip_y, clip_w, clip_h) = match call.clip {
                Some([cx, cy, cw, ch]) => (1, cx, cy, cw, ch),
                None => (0, 0, 0, 0, 0),
            };
            self.words.extend_from_slice(&[
                call.first_instance,
                call.count,
                call.tex_id as i32,
                has_clip,
                clip_x,
                clip_y,
                clip_w,
                clip_h,
            ]);
        }

        // Texture uploads: 8 i32 words per upload.
        for (upload, owned_buf) in frame.uploads.iter().zip(self.upload_buffers.iter()) {
            let pixels_ptr = if owned_buf.is_empty() {
                0
            } else {
                owned_buf.as_ptr() as usize as i32
            };
            match upload {
                UiTextureUpload::Full {
                    id,
                    width,
                    height,
                    format,
                    ..
                } => {
                    self.words.extend_from_slice(&[
                        *id as i32,
                        1,
                        0,
                        0,
                        *width as i32,
                        *height as i32,
                        format_bpp(*format),
                        pixels_ptr,
                    ]);
                }
                UiTextureUpload::SubRect {
                    id,
                    x,
                    y,
                    width,
                    height,
                    format,
                    ..
                } => {
                    self.words.extend_from_slice(&[
                        *id as i32,
                        0,
                        *x as i32,
                        *y as i32,
                        *width as i32,
                        *height as i32,
                        format_bpp(*format),
                        pixels_ptr,
                    ]);
                }
            }
        }

        // Texture releases: 1 i32 word per release.
        for &tex_id in &frame.releases {
            self.words.push(tex_id as i32);
        }
    }

    /// Returns a raw pointer to the packed `i32` header and tables, or null if never packed.
    pub fn words_ptr(&self) -> *const i32 {
        if self.words.is_empty() {
            std::ptr::null()
        } else {
            self.words.as_ptr()
        }
    }

    /// Returns the packed `i32` word slice (header, draw calls, texture uploads, and releases).
    pub fn words(&self) -> &[i32] {
        &self.words
    }

    /// Returns the packed 80-byte [`UiInstance`] slice referenced by header word 0.
    pub fn instances(&self) -> &[UiInstance] {
        &self.instances
    }

    /// Returns the retained upload pixel buffers referenced by each upload entry's `pixels_ptr`.
    pub fn upload_buffers(&self) -> &[Vec<u8>] {
        &self.upload_buffers
    }
}

/// Appends `instance` and coalesces it into the trailing [`DrawCall`] when `(tex_id, clip)` matches.
fn push_instance(
    instances: &mut Vec<UiInstance>,
    calls: &mut Vec<DrawCall>,
    instance: UiInstance,
    tex_id: UiTextureId,
    clip: Option<[i32; 4]>,
) {
    let first_instance = instances.len() as i32;
    instances.push(instance);

    if let Some(last) = calls.last_mut()
        && last.tex_id == tex_id
        && last.clip == clip
    {
        last.count += 1;
        return;
    }

    calls.push(DrawCall {
        first_instance,
        count: 1,
        tex_id,
        clip,
    });
}

/// Converts a normalized `[0.0, 1.0]` RGBA float channel to a rounded `0..=255` `i32`.
fn channel_to_u8_i32(channel: f32) -> i32 {
    if !channel.is_finite() {
        return 0;
    }
    (channel.clamp(0.0, 1.0) * 255.0).round() as i32
}

/// Returns bytes per pixel (`4` for `Rgba8`, `1` for `Alpha8`) for a [`UiTextureFormat`].
const fn format_bpp(format: UiTextureFormat) -> i32 {
    match format {
        UiTextureFormat::Rgba8 => 4,
        UiTextureFormat::Alpha8 => 1,
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::batch::UiGrad;

    use super::*;

    #[test]
    fn empty_frame_packs_zero_instances_and_nine_word_header() {
        let mut batch = PackedBatch::new();
        let frame = UiFrame::new();
        batch.pack(&frame);

        let w = batch.words();
        assert_eq!(w.len(), HEADER_WORDS);
        assert_eq!(w[0], 0);
        assert_eq!(w[1], 0);
        assert_eq!(&w[2..6], &[0, 0, 0, 0]);
        assert_eq!(w[6], 0);
        assert_eq!(w[7], 0);
        assert_eq!(w[8], 0);
        assert!(batch.instances().is_empty());
        assert!(batch.upload_buffers().is_empty());
    }

    #[test]
    fn coalesces_consecutive_matching_state_and_splits_on_clip_or_texture() {
        let mut frame = UiFrame::new();
        frame.clear_color = Some([-0.2, 0.5, 1.0, 1.5]);

        // Two untextured unclipped rects -> coalesced into call 0 (count 2).
        frame.push_rect(
            [0.0, 0.0, 100.0, 40.0],
            4.0,
            0.0,
            UiGrad::Solid([1.0, 0.0, 0.0, 1.0]),
            [0.0; 4],
        );
        frame.push_rect(
            [10.0, 50.0, 80.0, 20.0],
            2.0,
            1.0,
            UiGrad::LinearV([0.1, 0.2, 0.3, 1.0], [0.4, 0.5, 0.6, 1.0]),
            [1.0, 1.0, 1.0, 1.0],
        );

        // Clip outer -> two glyphs on texture 1 -> coalesced into call 1 (count 2).
        frame.push_clip(12.0, 24.0, 200.0, 120.0);
        frame.push_glyph(
            [20.0, 30.0, 8.0, 12.0],
            [0.0, 0.0, 0.1, 0.1],
            1,
            [1.0, 1.0, 1.0, 1.0],
        );
        frame.push_glyph(
            [30.0, 30.0, 8.0, 12.0],
            [0.1, 0.0, 0.2, 0.1],
            1,
            [1.0, 1.0, 1.0, 1.0],
        );

        // Nested clip -> image on texture 7 -> call 2 (count 1).
        frame.push_clip(20.0, 40.0, 64.0, 64.0);
        frame.push_image(
            [20.0, 40.0, 64.0, 64.0],
            [0.0, 0.0, 1.0, 1.0],
            7,
            [1.0, 1.0, 1.0, 1.0],
            6.0,
        );

        // Pop inner clip -> restores outer clip (12, 24, 200, 120) -> glyph on texture 1 -> call 3.
        frame.push_unclip();
        frame.push_glyph(
            [40.0, 30.0, 8.0, 12.0],
            [0.2, 0.0, 0.3, 0.1],
            1,
            [0.9, 0.9, 0.9, 1.0],
        );

        // Pop outer clip -> unclipped rect -> call 4.
        frame.push_unclip();
        frame.push_rect(
            [0.0, 0.0, 10.0, 10.0],
            0.0,
            0.0,
            UiGrad::Solid([0.0, 1.0, 0.0, 1.0]),
            [0.0; 4],
        );

        let mut batch = PackedBatch::new();
        batch.pack(&frame);

        let w = batch.words();
        assert_eq!(w[0], batch.instances().as_ptr() as usize as i32);
        assert_eq!(w[1], 7);
        assert_eq!(&w[2..6], &[0, 128, 255, 255]);
        assert_eq!(w[6], 5);
        assert_eq!(w[7], 0);
        assert_eq!(w[8], 0);
        assert_eq!(w.len(), HEADER_WORDS + 5 * DRAW_CALL_WORDS);

        // Call 0: 2 untextured unclipped rects.
        assert_eq!(&w[9..17], &[0, 2, 0, 0, 0, 0, 0, 0]);
        // Call 1: 2 glyphs on texture 1 with outer clip.
        assert_eq!(&w[17..25], &[2, 2, 1, 1, 12, 24, 200, 120]);
        // Call 2: 1 image on texture 7 with nested clip.
        assert_eq!(&w[25..33], &[4, 1, 7, 1, 20, 40, 64, 64]);
        // Call 3: 1 glyph on texture 1 with restored outer clip.
        assert_eq!(&w[33..41], &[5, 1, 1, 1, 12, 24, 200, 120]);
        // Call 4: 1 untextured unclipped rect.
        assert_eq!(&w[41..49], &[6, 1, 0, 0, 0, 0, 0, 0]);

        // Verify packed 80-byte instance payloads.
        assert_eq!(batch.instances()[0].params[0], UiInstance::KIND_RECT_SOLID);
        assert_eq!(
            batch.instances()[1].params[0],
            UiInstance::KIND_RECT_LINEAR_V
        );
        assert_eq!(batch.instances()[2].params[0], UiInstance::KIND_GLYPH);
        assert_eq!(batch.instances()[4].params[0], UiInstance::KIND_IMAGE);
        assert_eq!(batch.instances()[4].params[1], 6.0);
    }

    #[test]
    fn packs_full_and_subrect_texture_uploads_and_releases() {
        let mut frame = UiFrame::new();
        frame.upload_texture(UiTextureUpload::Full {
            id: 1,
            width: 2,
            height: 2,
            format: UiTextureFormat::Alpha8,
            pixels: vec![0, 64, 192, 255],
        });
        frame.upload_texture(UiTextureUpload::SubRect {
            id: 3,
            x: 4,
            y: 8,
            width: 1,
            height: 1,
            format: UiTextureFormat::Rgba8,
            pixels: vec![10, 20, 30, 255],
        });
        frame.release_texture(9);
        frame.release_texture(12);

        let mut batch = PackedBatch::new();
        batch.pack(&frame);

        let w = batch.words();
        assert_eq!(w[1], 0);
        assert_eq!(w[6], 0);
        assert_eq!(w[7], 2);
        assert_eq!(w[8], 2);
        assert_eq!(w.len(), HEADER_WORDS + 2 * UPLOAD_WORDS + 2 * RELEASE_WORDS);

        let upload0 = &w[9..17];
        assert_eq!(upload0[0], 1);
        assert_eq!(upload0[1], 1);
        assert_eq!(upload0[2], 0);
        assert_eq!(upload0[3], 0);
        assert_eq!(upload0[4], 2);
        assert_eq!(upload0[5], 2);
        assert_eq!(upload0[6], 1);
        assert_eq!(
            upload0[7],
            batch.upload_buffers()[0].as_ptr() as usize as i32
        );

        let upload1 = &w[17..25];
        assert_eq!(upload1[0], 3);
        assert_eq!(upload1[1], 0);
        assert_eq!(upload1[2], 4);
        assert_eq!(upload1[3], 8);
        assert_eq!(upload1[4], 1);
        assert_eq!(upload1[5], 1);
        assert_eq!(upload1[6], 4);
        assert_eq!(
            upload1[7],
            batch.upload_buffers()[1].as_ptr() as usize as i32
        );

        assert_eq!(&w[25..27], &[9, 12]);
        assert_eq!(batch.upload_buffers()[0], vec![0, 64, 192, 255]);
        assert_eq!(batch.upload_buffers()[1], vec![10, 20, 30, 255]);
    }
}
