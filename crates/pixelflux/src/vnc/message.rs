/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The messages of a running session (RFC 6143, sections 7.5 to 7.8, and the community's
//! registered extensions): the ones the client writes, and [`Reader`], which reads the server's.
//!
//! The server's messages carry no length of their own, so one whose type or encoding is unknown
//! cannot be read past: it ends the connection. Everything the client asked for or the protocol
//! lets a server send unasked is read: the bell is dropped, the entries of a color map the
//! client's pixel format does not use are read past, and what the server says of its clipboard is
//! `clipboard`'s.
//!
//! Extensions are used as the protocol wants them, after the server shows it has them: a size is
//! asked for once an ExtendedDesktopSize rectangle came, keys carry their key number once the
//! server answered the QEMU key event's pseudo-encoding, and updates come unasked once it named
//! both continuous updates and fences.
//!
//! A fence is the server's question of how far this client has come: it answers with the same
//! bytes once every message before it was read into the framebuffer, and the server learns from
//! the time that took how much it may have under way.

use std::io::Read;

use super::framebuffer::{Framebuffer, Rect};
use super::tight::Tight;
use super::zrle::Zrle;
use super::{clipboard, rects, wire};

/// The encodings and pseudo-encodings by number.
mod encoding {
    pub const RAW: i32 = 0;
    pub const COPY_RECT: i32 = 1;
    pub const RRE: i32 = 2;
    pub const HEXTILE: i32 = 5;
    pub const TIGHT: i32 = 7;
    pub const ZRLE: i32 = 16;
    pub const DESKTOP_SIZE: i32 = -223;
    pub const LAST_RECT: i32 = -224;
    pub const CURSOR: i32 = -239;
    pub const CURSOR_WITH_ALPHA: i32 = -314;
    /// Where the pointer is, told as something other than this client moves it. The rectangle has
    /// no data.
    pub const POINTER_POSITION: i32 = -232;
    pub const EXTENDED_KEYS: i32 = -258;
    pub const EXTENDED_DESKTOP_SIZE: i32 = -308;
    pub const FENCE: i32 = -312;
    pub const CONTINUOUS_UPDATES: i32 = -313;
    pub const EXTENDED_CLIPBOARD: i32 = 0xc0a1_e5ce_u32 as i32;
    /// The finest JPEG of Tight's, without which a server sends none.
    pub const FINEST_JPEG: i32 = -23;
    /// The lightest compression with which every server still compares a picture with the one before
    /// it. TigerVNC takes a lower level for the wish that it spare its processor, and where it polls
    /// the screen, as on Windows, it then sends a still one over and over.
    pub const LIGHT_COMPRESSION: i32 = -254;
}

/// The bits of a fence this client keeps: what is to be done before and after the answer, which
/// reading one message at a time does whatever they ask.
const FENCE_KNOWN: u32 = 0b111;
/// The bit of a fence that is a question rather than an answer.
const FENCE_REQUEST: u32 = 1 << 31;
/// The longest payload of a fence.
const MAX_FENCE: u8 = 64;
/// The largest edge of a cursor.
const MAX_CURSOR: u16 = 1024;

/// The pixel format the client asks for: 32 bits a pixel, depth 24, true color, little-endian,
/// blue in the lowest byte, which is the order the encoders read.
pub const PIXEL_FORMAT: [u8; 16] = [
    32, 24, 0, 1, // bits per pixel, depth, big-endian, true color
    0, 255, 0, 255, 0, 255, // red, green, and blue maximum
    16, 8, 0, // red, green, and blue shift
    0, 0, 0,
];

/// The screen a SetDesktopSize names again, as the server described it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    pub id: u32,
    pub flags: u32,
}

/// SetPixelFormat with [`PIXEL_FORMAT`].
pub fn set_pixel_format() -> Vec<u8> {
    let mut message = vec![0, 0, 0, 0];
    message.extend_from_slice(&PIXEL_FORMAT);
    message
}

/// SetEncodings: what [`Reader`] reads, the encoding preferred first. Without `cursor` the
/// server is not told the client draws the pointer, and paints it into the framebuffer itself.
/// With `alpha` it may send the pointer with its transparency: one that has to fit a pointer's
/// soft edge and shadow into a mask of shown and not shown dithers them into black dots.
///
/// The pointer's position is asked for beside its image, to hear where the machine itself moves
/// it. UltraVNC sends the image only where a client takes both. TightVNC otherwise paints a pointer
/// moved so into the framebuffer, with an empty image for the client's own, and may take one that
/// the client moved for such a pointer a second later.
///
/// Tight comes before ZRLE, since servers code it in less time. The levels ask for the shortest
/// wait that leaves the picture whole, the network being anybody's: the picture is coded once more
/// for the page, where what a coarse JPEG lost is lost and its artifacts are coded as detail, while
/// the finest is off by a few steps of 255 at most and takes half the time of pixels compressed
/// without loss, for a third more bytes. A server may carry the color of the finest too at a quarter
/// of the resolution, so its picture at rest is asked for without `jpeg`, which leaves the encodings
/// that lose nothing.
pub fn set_encodings(cursor: bool, alpha: bool, jpeg: bool) -> Vec<u8> {
    let mut encodings = vec![
        encoding::COPY_RECT,
        encoding::TIGHT,
        encoding::ZRLE,
        encoding::HEXTILE,
        encoding::RRE,
        encoding::RAW,
        encoding::EXTENDED_DESKTOP_SIZE,
        encoding::DESKTOP_SIZE,
        encoding::LAST_RECT,
        encoding::EXTENDED_KEYS,
        encoding::FENCE,
        encoding::CONTINUOUS_UPDATES,
        encoding::EXTENDED_CLIPBOARD,
        encoding::LIGHT_COMPRESSION,
    ];
    if jpeg {
        encodings.push(encoding::FINEST_JPEG);
    }
    if cursor && alpha {
        encodings.push(encoding::CURSOR_WITH_ALPHA);
    }
    if cursor {
        encodings.extend([encoding::CURSOR, encoding::POINTER_POSITION]);
    }
    let mut message = vec![2, 0];
    message.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    message.extend(encodings.into_iter().flat_map(i32::to_be_bytes));
    message
}

/// FramebufferUpdateRequest for a whole framebuffer: what changed since the last update, or
/// where not `incremental` every pixel.
pub fn update_request(incremental: bool, width: u16, height: u16) -> Vec<u8> {
    let mut message = vec![3, u8::from(incremental), 0, 0, 0, 0];
    message.extend_from_slice(&width.to_be_bytes());
    message.extend_from_slice(&height.to_be_bytes());
    message
}

/// EnableContinuousUpdates for a whole framebuffer: the server sends what changes from here on
/// without a request.
pub fn continuous_updates(width: u16, height: u16) -> Vec<u8> {
    let mut message = vec![150, 1, 0, 0, 0, 0];
    message.extend_from_slice(&width.to_be_bytes());
    message.extend_from_slice(&height.to_be_bytes());
    message
}

/// ClientFence that answers the server's.
pub fn fence(fence: &Fence) -> Vec<u8> {
    let mut message = vec![248, 0, 0, 0];
    message.extend_from_slice(&fence.flags.to_be_bytes());
    message.push(fence.payload.len() as u8);
    message.extend_from_slice(&fence.payload);
    message
}

/// KeyEvent, or with a key number the QEMU extended key event, which only a server that offered
/// it reads.
pub fn key(keysym: u32, down: bool, number: Option<u32>) -> Vec<u8> {
    let mut message = match number {
        None => vec![4, u8::from(down), 0, 0],
        Some(_) => vec![255, 0, 0, u8::from(down)],
    };
    message.extend_from_slice(&keysym.to_be_bytes());
    message.extend(number.into_iter().flat_map(u32::to_be_bytes));
    message
}

/// PointerEvent.
pub fn pointer(x: u16, y: u16, buttons: u8) -> Vec<u8> {
    let mut message = vec![5, buttons];
    message.extend_from_slice(&x.to_be_bytes());
    message.extend_from_slice(&y.to_be_bytes());
    message
}

/// SetDesktopSize to one screen that fills `width` by `height`.
pub fn set_desktop_size(width: u16, height: u16, screen: Screen) -> Vec<u8> {
    let mut message = vec![251, 0];
    message.extend_from_slice(&width.to_be_bytes());
    message.extend_from_slice(&height.to_be_bytes());
    message.extend_from_slice(&[1, 0]);
    message.extend_from_slice(&screen.id.to_be_bytes());
    message.extend_from_slice(&[0; 4]);
    message.extend_from_slice(&width.to_be_bytes());
    message.extend_from_slice(&height.to_be_bytes());
    message.extend_from_slice(&screen.flags.to_be_bytes());
    message
}

/// The pointer's image as the server sent it. With a mask, pixels in the framebuffer's format and
/// a bit for each, rows padded to whole bytes, the leftmost pixel in a byte's highest bit; without
/// one, red, green, blue, and alpha, the colors multiplied by it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub pixels: Vec<u8>,
    pub mask: Option<Vec<u8>>,
}

/// The answer to a server's fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fence {
    flags: u32,
    payload: Vec<u8>,
}

/// What a message brought besides pixels, told as it is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Cursor(Cursor),
    /// Something other than this client moved the pointer here, a pixel of the framebuffer.
    PointerAt(u16, u16),
    /// What the server said of its clipboard.
    Clipboard(clipboard::Told),
    /// The server takes requests for a size, and `Screen` is the one to name in them.
    TakesSize(Screen),
    /// The server refused the size asked for, with the protocol's reason.
    SizeRefused(&'static str),
    /// The server takes key numbers beside keysyms.
    TakesKeyNumbers,
    /// The server has fences; with an answer where it asks for one.
    Fence(Option<Fence>),
    /// The server sends updates on request alone from here on; said first to show that it can do
    /// otherwise.
    OnRequest,
}

/// What reading one message leaves to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    /// An update came whole; the next one is to be asked for, all of it where `whole`, as after
    /// a DesktopSize rectangle, whose server may count the framebuffer as lost.
    Update { whole: bool },
    /// A message that asks for nothing.
    Other,
}

/// The server's messages, read into the framebuffer they describe.
pub struct Reader {
    pub fb: Framebuffer,
    /// The last update brought every pixel.
    pub complete: bool,
    zrle: Zrle,
    tight: Tight,
    /// The server said that it has the extended clipboard.
    extended_clipboard: bool,
}

impl Reader {
    /// A reader for a connection that starts with `fb`.
    pub fn new(fb: Framebuffer) -> Self {
        Self {
            fb,
            complete: false,
            zrle: Zrle::default(),
            tight: Tight::default(),
            extended_clipboard: false,
        }
    }

    /// Whether a JPEG of the update just read carries the color at less than the resolution of its
    /// pixels. Every other form of an update keeps that.
    pub fn take_coarse_color(&mut self) -> bool {
        std::mem::take(&mut self.tight.coarse_color)
    }

    /// Read one message. An error leaves the stream at no known place, so the connection is over.
    pub fn read(
        &mut self,
        from: &mut impl Read,
        tell: &mut impl FnMut(Event),
    ) -> Result<After, String> {
        match wire::u8(from)? {
            0 => {
                let whole = self.update(from, tell)?;
                Ok(After::Update { whole })
            }
            1 => {
                let [_, _, _, high, low] = wire::array(from)?;
                wire::skip(from, u64::from(u16::from_be_bytes([high, low])) * 6)?;
                Ok(After::Other)
            }
            2 => Ok(After::Other),
            kind @ (3 | 0xfc) => {
                let rest: [u8; 3] = wire::array(from)?;
                if kind == 0xfc && rest != clipboard::UTF8_TEXT[1..] {
                    return Err(format!(
                        "the server sent a message of the unknown type {kind}, {rest:?}"
                    ));
                }
                if let Some(told) = clipboard::read(from, kind == 3 && self.extended_clipboard)? {
                    self.extended_clipboard |= matches!(told, clipboard::Told::Word(_));
                    tell(Event::Clipboard(told));
                }
                Ok(After::Other)
            }
            150 => {
                tell(Event::OnRequest);
                Ok(After::Other)
            }
            248 => {
                let [_, _, _] = wire::array(from)?;
                let (flags, length) = (wire::u32(from)?, wire::u8(from)?);
                if length > MAX_FENCE {
                    return Err(format!("the server sent a fence of {length} bytes"));
                }
                let mut payload = vec![0; usize::from(length)];
                wire::fill(from, &mut payload)?;
                let answer = (flags & FENCE_REQUEST != 0).then_some(Fence {
                    flags: flags & FENCE_KNOWN,
                    payload,
                });
                tell(Event::Fence(answer));
                Ok(After::Other)
            }
            other => Err(format!(
                "the server sent a message of the unknown type {other}"
            )),
        }
    }

    /// Read a FramebufferUpdate; whether the next has to bring every pixel.
    fn update(
        &mut self,
        from: &mut impl Read,
        tell: &mut impl FnMut(Event),
    ) -> Result<bool, String> {
        let [_, high, low] = wire::array(from)?;
        let mut whole = false;
        let mut area = 0;
        for _ in 0..u16::from_be_bytes([high, low]) {
            let rect = Rect::new(
                wire::u16(from)?,
                wire::u16(from)?,
                wire::u16(from)?,
                wire::u16(from)?,
            );
            let encoding = i32::from_be_bytes(wire::array(from)?);
            match encoding {
                encoding::LAST_RECT => break,
                encoding::DESKTOP_SIZE => {
                    whole |= (rect.w, rect.h) != (self.fb.width(), self.fb.height());
                    self.fb.resize(rect.w, rect.h)?;
                }
                encoding::EXTENDED_DESKTOP_SIZE => self.extended_size(from, rect, tell)?,
                encoding::EXTENDED_KEYS => tell(Event::TakesKeyNumbers),
                encoding::CURSOR => tell(Event::Cursor(cursor(from, rect)?)),
                encoding::CURSOR_WITH_ALPHA => tell(Event::Cursor(cursor_with_alpha(from, rect)?)),
                encoding::POINTER_POSITION => {
                    let (right, bottom) = (self.fb.width() - 1, self.fb.height() - 1);
                    tell(Event::PointerAt(rect.x.min(right), rect.y.min(bottom)));
                }
                _ => {
                    self.pixels(from, rect, encoding)?;
                    area += u64::from(rect.area());
                }
            }
        }
        self.complete = area >= u64::from(self.fb.width()) * u64::from(self.fb.height());
        Ok(whole)
    }

    /// Read a rectangle of pixels.
    fn pixels(&mut self, from: &mut impl Read, rect: Rect, encoding: i32) -> Result<(), String> {
        self.fb.admit(rect)?;
        match encoding {
            encoding::RAW => rects::raw(from, &mut self.fb, rect)?,
            encoding::COPY_RECT => rects::copy(from, &mut self.fb, rect)?,
            encoding::RRE => rects::rre(from, &mut self.fb, rect)?,
            encoding::HEXTILE => rects::hextile(from, &mut self.fb, rect)?,
            encoding::TIGHT => self.tight.decode(from, &mut self.fb, rect)?,
            encoding::ZRLE => self.zrle.decode(from, &mut self.fb, rect)?,
            other => {
                return Err(format!(
                    "the server sent a rectangle in encoding {other}, which was not asked for"
                ));
            }
        }
        self.fb.note(rect);
        Ok(())
    }

    /// Read an ExtendedDesktopSize rectangle, whose position says who asked for the size and how
    /// that went. One that answers this client with a refusal describes no size.
    fn extended_size(
        &mut self,
        from: &mut impl Read,
        rect: Rect,
        tell: &mut impl FnMut(Event),
    ) -> Result<(), String> {
        let [screens, _, _, _] = wire::array(from)?;
        for i in 0..screens {
            let screen: [u8; 16] = wire::array(from)?;
            if i == 0 {
                let field = |at: usize| u32::from_be_bytes([0, 1, 2, 3].map(|i| screen[at + i]));
                tell(Event::TakesSize(Screen {
                    id: field(0),
                    flags: field(12),
                }));
            }
        }
        if screens == 0 {
            tell(Event::TakesSize(Screen::default()));
        }
        let (asked_here, status) = (rect.x == 1, rect.y);
        if asked_here && status != 0 {
            // A forwarded request is answered again with the size once the guest took it.
            if status != 4 {
                tell(Event::SizeRefused(match status {
                    1 => "resizing is prohibited",
                    2 => "out of resources",
                    3 => "the size is invalid",
                    _ => "no reason given",
                }));
            }
            return Ok(());
        }
        self.fb.resize(rect.w, rect.h)
    }
}

/// Refuse a cursor larger than any pointer is.
fn admit_cursor(rect: Rect) -> Result<(), String> {
    if rect.w > MAX_CURSOR || rect.h > MAX_CURSOR {
        return Err(format!("the server sent a {}x{} cursor", rect.w, rect.h));
    }
    Ok(())
}

/// Read a Cursor rectangle, whose position is the hotspot.
fn cursor(from: &mut impl Read, rect: Rect) -> Result<Cursor, String> {
    admit_cursor(rect)?;
    let (width, height) = (usize::from(rect.w), usize::from(rect.h));
    let mut pixels = vec![0; width * height * 4];
    let mut mask = vec![0; width.div_ceil(8) * height];
    wire::fill(from, &mut pixels)?;
    wire::fill(from, &mut mask)?;
    Ok(Cursor {
        width: rect.w,
        height: rect.h,
        hot_x: rect.x,
        hot_y: rect.y,
        pixels,
        mask: Some(mask),
    })
}

/// Read a Cursor With Alpha rectangle: the hotspot is its position, and its pixels are in an
/// encoding of their own, one whose pixels have room for the alpha.
fn cursor_with_alpha(from: &mut impl Read, rect: Rect) -> Result<Cursor, String> {
    admit_cursor(rect)?;
    // No pointer is one without pixels, which no framebuffer is.
    let mut image = Framebuffer::new(rect.w.max(1), rect.h.max(1))?;
    let whole = Rect::new(0, 0, rect.w, rect.h);
    match i32::from_be_bytes(wire::array(from)?) {
        encoding::RAW => rects::raw(from, &mut image, whole)?,
        encoding::RRE => rects::rre(from, &mut image, whole)?,
        encoding::HEXTILE => rects::hextile(from, &mut image, whole)?,
        other => return Err(format!("the server sent a cursor in encoding {other}")),
    }
    Ok(Cursor {
        width: rect.w,
        height: rect.h,
        hot_x: rect.x,
        hot_y: rect.y,
        pixels: image.pixels()[..whole.area() as usize * 4].to_vec(),
        mask: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FramebufferUpdate that says it holds `count` rectangles.
    fn update(count: u16, rects: &[(Rect, i32, Vec<u8>)]) -> Vec<u8> {
        let mut wire = vec![0, 0];
        wire.extend(count.to_be_bytes());
        for (rect, encoding, data) in rects {
            wire.extend(
                [rect.x, rect.y, rect.w, rect.h]
                    .iter()
                    .flat_map(|v| v.to_be_bytes()),
            );
            wire.extend(encoding.to_be_bytes());
            wire.extend(data);
        }
        wire
    }

    fn reader() -> Reader {
        Reader::new(Framebuffer::new(8, 6).unwrap())
    }

    /// Read every message of `wire`.
    fn read(reader: &mut Reader, wire: &[u8]) -> Result<(Vec<After>, Vec<Event>), String> {
        let (mut from, mut after, mut events) = (wire, Vec::new(), Vec::new());
        while !from.is_empty() {
            after.push(reader.read(&mut from, &mut |event| events.push(event))?);
        }
        Ok((after, events))
    }

    fn pixels(count: usize, blue: u8) -> Vec<u8> {
        [blue, 0, 0, 0].repeat(count)
    }

    #[test]
    fn a_bell_a_color_map_and_a_copied_text_pass_without_ending_the_session() {
        let mut wire = vec![2, 1, 0, 0, 9, 0, 2];
        wire.extend([7; 12]);
        wire.extend([3, 0, 0, 0, 0, 0, 0, 5]);
        wire.extend(b"tab\xe9\n");
        wire.extend(update(1, &[(Rect::new(0, 0, 1, 1), 0, pixels(1, 9))]));
        let mut reader = reader();
        let (after, events) = read(&mut reader, &wire).unwrap();
        assert_eq!(
            after,
            [
                After::Other,
                After::Other,
                After::Other,
                After::Update { whole: false }
            ]
        );
        let told = clipboard::Told::Text("tab\u{e9}\n".into());
        assert_eq!(events, [Event::Clipboard(told)]);
        assert_eq!(reader.fb.pixels()[0], 9);
    }

    #[test]
    fn a_server_that_said_it_has_the_extended_clipboard_means_latin_1_in_the_plain_one() {
        let plain = [&[3, 0, 0, 0, 0, 0, 0, 2][..], "\u{fc}".as_bytes()].concat();
        let caps = [&[3, 0, 0, 0][..], &(-4i32).to_be_bytes(), &[1, 0, 0, 0]].concat();
        let mut reader = reader();
        for (wire, text) in [
            (plain.clone(), "\u{fc}"),
            ([caps, plain].concat(), "\u{c3}\u{bc}"),
        ] {
            let (_, events) = read(&mut reader, &wire).unwrap();
            let told = Event::Clipboard(clipboard::Told::Text(text.into()));
            assert_eq!(events.last(), Some(&told));
        }
    }

    #[test]
    fn a_fence_is_answered_with_its_own_bytes_and_an_answer_is_not() {
        let fence_of = |flags: u32, payload: &[u8]| {
            let mut wire = vec![248, 0, 0, 0];
            wire.extend(flags.to_be_bytes());
            wire.push(payload.len() as u8);
            wire.extend(payload);
            wire
        };
        let asked = [fence_of(0xffff_ffff, b"at 7"), fence_of(1, b""), vec![150]].concat();
        let (_, events) = read(&mut reader(), &asked).unwrap();
        let [
            Event::Fence(Some(answer)),
            Event::Fence(None),
            Event::OnRequest,
        ] = &events[..]
        else {
            panic!("{events:?}");
        };
        assert_eq!(fence(answer), fence_of(0b111, b"at 7"));
        assert!(read(&mut reader(), &fence_of(1 << 31, &[0; 65])).is_err());
    }

    #[test]
    fn a_text_past_the_bound_is_read_past_and_one_without_end_refused() {
        let text = |length: u32| {
            let mut wire = vec![3, 0, 0, 0];
            wire.extend(length.to_be_bytes());
            wire
        };
        let mut long = text(clipboard::MAX_TEXT + 1);
        long.resize(long.len() + clipboard::MAX_TEXT as usize + 1, b'a');
        long.push(2);
        let (after, events) = read(&mut reader(), &long).unwrap();
        assert_eq!((after.len(), events.len()), (2, 0));
        assert!(read(&mut reader(), &text(u32::MAX)).is_err());
        assert!(
            read(&mut reader(), &text(clipboard::MAX_TEXT)).is_err(),
            "cut short"
        );
    }

    #[test]
    fn tight_rectangles_and_others_share_an_update() {
        let fill = |x, red| (Rect::new(x, 0, 1, 1), 7, vec![0x80, red, 0, 0]);
        let raw = (Rect::new(1, 0, 1, 1), 0, pixels(1, 9));
        let mut reader = reader();
        read(&mut reader, &update(3, &[fill(0, 5), raw, fill(2, 6)])).unwrap();
        assert_eq!(
            reader.fb.pixels()[..12],
            [0, 0, 5, 0, 9, 0, 0, 0, 0, 0, 6, 0]
        );
    }

    #[test]
    fn a_last_rectangle_ends_an_update_of_unknown_length() {
        let wire = update(
            65535,
            &[
                (Rect::new(1, 1, 2, 1), 0, pixels(2, 4)),
                (Rect::default(), -224, vec![]),
            ],
        );
        let mut reader = reader();
        let (after, _) = read(&mut reader, &[wire, vec![2]].concat()).unwrap();
        assert_eq!(after, [After::Update { whole: false }, After::Other]);
        assert_eq!(reader.fb.damage(), [Rect::new(1, 1, 2, 1)]);
    }

    #[test]
    fn a_desktop_size_asks_for_every_pixel_once_the_size_changed() {
        let size = |w, h| update(1, &[(Rect::new(3, 3, w, h), -223, vec![])]);
        let mut reader = reader();
        let (after, _) = read(&mut reader, &[size(20, 10), size(20, 10)].concat()).unwrap();
        assert_eq!(
            after,
            [
                After::Update { whole: true },
                After::Update { whole: false }
            ]
        );
        assert_eq!((reader.fb.width(), reader.fb.height()), (20, 10));
        assert!(read(&mut reader, &size(0, 10)).is_err());
    }

    /// An ExtendedDesktopSize rectangle: who asked, how it went, the size, and one screen.
    fn extended(who: u16, status: u16, w: u16, h: u16) -> Vec<u8> {
        let mut data = vec![1, 0, 0, 0];
        data.extend(77u32.to_be_bytes());
        data.extend([0; 8]);
        data.extend(5u32.to_be_bytes());
        update(1, &[(Rect::new(who, status, w, h), -308, data)])
    }

    #[test]
    fn an_extended_size_names_the_screen_and_is_never_answered_with_a_whole_request() {
        let mut reader = reader();
        let (after, events) = read(&mut reader, &extended(0, 0, 30, 20)).unwrap();
        assert_eq!(after, [After::Update { whole: false }]);
        assert_eq!(events, [Event::TakesSize(Screen { id: 77, flags: 5 })]);
        assert_eq!((reader.fb.width(), reader.fb.height()), (30, 20));
    }

    #[test]
    fn a_refused_size_changes_nothing_and_says_why() {
        let mut reader = reader();
        let (_, events) = read(&mut reader, &extended(1, 1, 30, 20)).unwrap();
        assert_eq!(events[1..], [Event::SizeRefused("resizing is prohibited")]);
        let (_, events) = read(&mut reader, &extended(1, 4, 30, 20)).unwrap();
        assert_eq!(events.len(), 1, "a forwarded request is not refused");
        assert_eq!((reader.fb.width(), reader.fb.height()), (8, 6));
    }

    #[test]
    fn a_cursor_comes_with_its_hotspot_its_pixels_and_its_mask() {
        let mut data = pixels(18, 3);
        data.extend([1, 2, 3, 4]);
        let wire = update(1, &[(Rect::new(4, 1, 9, 2), -239, data)]);
        let (_, events) = read(&mut reader(), &wire).unwrap();
        let [Event::Cursor(cursor)] = &events[..] else {
            panic!("{events:?}");
        };
        assert_eq!((cursor.width, cursor.height), (9, 2));
        assert_eq!((cursor.hot_x, cursor.hot_y), (4, 1));
        assert_eq!(
            (cursor.pixels.len(), cursor.mask.as_deref()),
            (72, Some(&[1, 2, 3, 4][..]))
        );
        for encoding in [-239, -314] {
            let huge = update(1, &[(Rect::new(0, 0, 65535, 65535), encoding, vec![])]);
            assert!(read(&mut reader(), &huge).is_err());
        }
    }

    #[test]
    fn a_cursor_with_alpha_is_read_in_the_encoding_it_names() {
        let image = [[10, 20, 30, 40], [10, 20, 30, 40]].concat();
        let raw = [&[0, 0, 0, 0][..], &image].concat();
        let background = [&[0, 0, 0, 2, 0, 0, 0, 0][..], &image[..4]].concat();
        let hextile = [&[0, 0, 0, 5, 1][..], &image].concat();
        for data in [raw, background, hextile] {
            // The picture's rectangle after it says that the cursor was read to its end.
            let wire = update(
                2,
                &[
                    (Rect::new(1, 0, 2, 1), -314, data),
                    (Rect::new(0, 0, 1, 1), 0, pixels(1, 9)),
                ],
            );
            let mut reader = reader();
            let (_, events) = read(&mut reader, &wire).unwrap();
            let expected = Cursor {
                width: 2,
                height: 1,
                hot_x: 1,
                hot_y: 0,
                pixels: image.clone(),
                mask: None,
            };
            assert_eq!(events, [Event::Cursor(expected)]);
            assert_eq!(reader.fb.pixels()[0], 9);
        }
        // No pointer, and an encoding whose pixels leave the alpha out.
        let none = update(1, &[(Rect::new(0, 0, 0, 0), -314, vec![0; 4])]);
        assert_eq!(read(&mut reader(), &none).unwrap().1.len(), 1);
        let packed = update(1, &[(Rect::new(0, 0, 1, 1), -314, vec![0, 0, 0, 16])]);
        let refused = read(&mut reader(), &packed).unwrap_err();
        assert!(refused.contains("cursor in encoding 16"), "{refused}");
    }

    #[test]
    fn a_pointers_position_is_read_wherever_it_is() {
        // Nothing is read there, so a place outside the framebuffer is no reason to refuse it.
        for ((x, y), within) in [((3, 2), (3, 2)), ((0xffff, 700), (7, 5))] {
            let wire = update(
                2,
                &[
                    (Rect::new(x, y, 0, 0), -232, vec![]),
                    (Rect::new(0, 0, 1, 1), 0, pixels(1, 9)),
                ],
            );
            let mut reader = reader();
            let (after, events) = read(&mut reader, &wire).unwrap();
            assert_eq!(after, [After::Update { whole: false }]);
            assert_eq!(events, [Event::PointerAt(within.0, within.1)]);
            assert_eq!(reader.fb.pixels()[0], 9);
        }
    }

    #[test]
    fn rectangles_outside_the_framebuffer_are_refused_in_every_encoding() {
        for encoding in [0, 1, 2, 5, 7, 16] {
            for rect in [
                Rect::new(0, 0, 65535, 65535),
                Rect::new(7, 0, 2, 1),
                Rect::new(0, 6, 1, 1),
            ] {
                let wire = update(1, &[(rect, encoding, vec![0; 64])]);
                let refused = read(&mut reader(), &wire).unwrap_err();
                assert!(refused.contains("outside"), "{encoding}: {refused}");
            }
        }
    }

    #[test]
    fn what_was_not_asked_for_ends_the_connection_by_name() {
        let wire = update(1, &[(Rect::new(0, 0, 1, 1), 6, vec![])]);
        assert!(
            read(&mut reader(), &wire)
                .unwrap_err()
                .contains("encoding 6")
        );
        assert!(
            read(&mut reader(), &[200])
                .unwrap_err()
                .contains("type 200")
        );
    }

    #[test]
    fn the_clients_messages_have_the_protocols_layout() {
        assert_eq!(set_pixel_format().len(), 20);
        let encodings = set_encodings(true, true, true);
        assert_eq!(encodings[..4], [2, 0, 0, 18]);
        assert_eq!(encodings.len(), 4 + 18 * 4);
        let pointer_alone = [255, 255, 254, 198, 255, 255, 255, 17, 255, 255, 255, 24];
        assert_eq!(encodings[60 + 4..], pointer_alone);
        assert_eq!(set_encodings(true, false, true).len(), 4 + 17 * 4);
        assert_eq!(set_encodings(false, true, true).len(), 4 + 15 * 4);
        assert_eq!(set_encodings(false, true, false).len(), 4 + 14 * 4);
        assert_eq!(continuous_updates(258, 3), [150, 1, 0, 0, 0, 0, 1, 2, 0, 3]);
        assert_eq!(
            update_request(false, 258, 3),
            [3, 0, 0, 0, 0, 0, 1, 2, 0, 3]
        );
        assert_eq!(key(0xffe3, true, None), [4, 1, 0, 0, 0, 0, 0xff, 0xe3]);
        assert_eq!(
            key(0xff53, false, Some(0xcd)),
            [255, 0, 0, 0, 0, 0, 0xff, 0x53, 0, 0, 0, 0xcd]
        );
        assert_eq!(pointer(536, 557, 1), [5, 1, 2, 0x18, 2, 0x2d]);
        assert_eq!(
            set_desktop_size(800, 600, Screen { id: 9, flags: 1 }),
            [
                251, 0, 3, 32, 2, 88, 1, 0, 0, 0, 0, 9, 0, 0, 0, 0, 3, 32, 2, 88, 0, 0, 0, 1
            ]
        );
    }
}
