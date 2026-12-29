/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard of a desktop system, and whether something was copied since the last look.
//!
//! What is put there is held by `arboard`. That something is new is asked of the system itself, which
//! costs a glance where reading would cost another application's answer: Windows and macOS count the
//! changes, and an X server tells of them ([`crate::clipboard_x11`]).

use std::borrow::Cow;
use std::time::Duration;

use arboard::{Clipboard, Error, ImageData, Set};

use crate::clipboard_io::{Copied, Local, Unread};
#[cfg(all(unix, not(target_os = "macos")))]
use crate::clipboard_x11 as system;

/// How often a clipboard that another program holds is asked whether a secret is still there, and how
/// long it is left in between.
const ASKS: u32 = 25;
const ASKED: Duration = Duration::from_millis(20);

/// The device's clipboard.
pub struct Device {
    clipboard: Clipboard,
    system: system::System,
    /// What was last read is marked as nobody's to keep.
    concealed: bool,
}

impl Device {
    /// Opens the clipboard, where there is one.
    pub fn open() -> Option<Device> {
        let clipboard = Clipboard::new().map_err(|e| e.to_string());
        clipboard
            .and_then(|clipboard| {
                let system = system::System::open()?;
                Ok(Device {
                    clipboard,
                    system,
                    concealed: false,
                })
            })
            .map_err(|e| log::info!(target: "clipboard", "no clipboard on this device: {e}"))
            .ok()
    }
}

impl Device {
    /// What is there, whether or not it is to be left alone. An office application offers a picture of
    /// the text copied from it beside its markup, and a browser markup that is only an `img` tag beside
    /// a picture, so the markup says which of the two the copy is.
    fn there(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
        let html = self.system.html(&mut self.clipboard)?;
        if pictures
            && !shows_text(&html)
            && let Some(picture) = self.system.picture(&mut self.clipboard)?
        {
            return Ok(Some(Copied::Picture(picture)));
        }
        let text = self.system.text(&mut self.clipboard)?;
        Ok(match (html.is_empty(), text.is_empty()) {
            (false, _) => Some(Copied::Formatted { html, text }),
            (true, false) => Some(Copied::Text(text)),
            (true, true) => None,
        })
    }
}

impl Local for Device {
    fn changed(&mut self) -> bool {
        self.system.changed()
    }

    fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
        self.concealed = self.system.left_alone()?;
        let there = self.there(pictures)?;
        if there.is_none() || (self.concealed && matches!(there, Some(Copied::Text(_)))) {
            return Ok(None);
        }
        // Another may have been copied while this one was read, which takes a while where it is large.
        if self.concealed && self.system.changed() {
            return Err(Unread::Occupied);
        }
        if !self.concealed && self.system.left_alone()? {
            return Ok(None);
        }
        Ok(there)
    }

    fn concealed(&self) -> bool {
        self.concealed
    }

    fn write(&mut self, copy: &Copied, secret: bool) -> Result<(), String> {
        self.system.takes(copy)?;
        if let Copied::Files(files) = copy {
            let put = self.system.put_files(&mut self.clipboard, files);
            self.system.pass_own();
            return put;
        }
        let put = self.clipboard.set();
        let put = if secret { left_alone(put) } else { put };
        let written = match copy {
            Copied::Text(text) => put.text(text),
            Copied::Formatted { html, text } => {
                let text = Some(text).filter(|text| !text.is_empty());
                put.html(html, text)
            }
            Copied::Picture(picture) => {
                let (width, height) = picture.size();
                put.image(ImageData {
                    width,
                    height,
                    bytes: Cow::Borrowed(picture.pixels()),
                })
            }
            Copied::Files(_) => Ok(()),
        };
        self.system.pass_own();
        written.map_err(|e| e.to_string())
    }

    fn holds(&mut self, copy: &Copied) -> bool {
        let Copied::Text(text) = copy else {
            return false;
        };
        for _ in 0..ASKS {
            match self.clipboard.get_text() {
                Ok(there) => return there == *text,
                Err(Error::ClipboardOccupied) => std::thread::sleep(ASKED),
                Err(_) => return false,
            }
        }
        false
    }

    fn clear(&mut self) {
        let _ = self.clipboard.clear();
        self.system.pass_own();
    }
}

/// Marks what is put on the clipboard for histories, clouds, and programs like this one to leave alone.
fn left_alone(put: Set<'_>) -> Set<'_> {
    #[cfg(target_os = "macos")]
    use arboard::SetExtApple as _;
    #[cfg(all(unix, not(target_os = "macos")))]
    use arboard::SetExtLinux as _;
    #[cfg(windows)]
    use arboard::SetExtWindows as _;

    #[cfg(windows)]
    let put = put.exclude_from_monitoring().exclude_from_cloud();
    put.exclude_from_history()
}

/// Whether markup has text to show, outside its head, its styles, its scripts, and its comments.
pub fn shows_text(html: &str) -> bool {
    // The same length, so that a place in one is that place in the other.
    let html = html.to_ascii_lowercase();
    let mut rest = html.as_str();
    while !rest.is_empty() {
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
        } else if let Some(tag) = rest.strip_prefix('<') {
            let (tag, after) = tag.split_once('>').unwrap_or((tag, ""));
            rest = after;
            let name = tag.split(|c: char| !c.is_ascii_alphanumeric()).next();
            if let Some(name @ ("head" | "style" | "script" | "title" | "noscript" | "template")) =
                name
            {
                let end = rest.find(&format!("</{name}")).unwrap_or(rest.len());
                rest = &rest[end..];
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            if !rest[..end].replace("&nbsp;", " ").trim().is_empty() {
                return true;
            }
            rest = &rest[end..];
        }
    }
    false
}

#[cfg(any(windows, target_os = "macos"))]
mod system {
    use arboard::{Clipboard, Error};

    use crate::clipboard_io::{Copied, Unread};
    use crate::picture::Picture;

    #[cfg(windows)]
    fn count() -> isize {
        // SAFETY: the call takes nothing and only reads a counter.
        unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() as isize }
    }

    #[cfg(target_os = "macos")]
    fn count() -> isize {
        objc2_app_kit::NSPasteboard::generalPasteboard().changeCount()
    }

    /// What was read, `None` where the clipboard has nothing of the kind.
    fn there<T>(read: Result<T, Error>) -> Result<Option<T>, Unread> {
        match read {
            Ok(read) => Ok(Some(read)),
            Err(Error::ClipboardOccupied) => Err(Unread::Occupied),
            Err(_) => Ok(None),
        }
    }

    /// How many changes the system had counted at the last look.
    pub struct System(isize);

    impl System {
        pub fn open() -> Result<System, String> {
            Ok(System(count()))
        }

        pub fn changed(&mut self) -> bool {
            let now = count();
            std::mem::replace(&mut self.0, now) != now
        }

        /// Passes over the change just made here.
        pub fn pass_own(&mut self) {
            self.0 = count();
        }

        /// Whether what is there is to be left alone, as its program wants no other to keep it; an
        /// error where it is files.
        pub fn left_alone(&mut self) -> Result<bool, Unread> {
            super::marks::left_alone()
        }

        /// Whether the system hands out a copy like this one.
        #[expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "an X server has a limit"
        )]
        pub fn takes(&self, _: &Copied) -> Result<(), String> {
            Ok(())
        }

        /// Puts files there, in the place of everything: Windows keeps what it had beside them, an old
        /// text or a file manager's word that the files are to be moved.
        #[expect(clippy::unused_self, reason = "an X server is told by hand")]
        pub fn put_files(
            &mut self,
            clipboard: &mut Clipboard,
            files: &[std::path::PathBuf],
        ) -> Result<(), String> {
            let put = clipboard.clear();
            put.and_then(|()| clipboard.set().file_list(files))
                .map_err(|e| e.to_string())
        }

        pub fn html(&mut self, clipboard: &mut Clipboard) -> Result<String, Unread> {
            Ok(there(clipboard.get().html())?.unwrap_or_default())
        }

        pub fn text(&mut self, clipboard: &mut Clipboard) -> Result<String, Unread> {
            Ok(there(clipboard.get_text())?.unwrap_or_default())
        }

        pub fn picture(&mut self, clipboard: &mut Clipboard) -> Result<Option<Picture>, Unread> {
            let Some(image) = there(clipboard.get_image())? else {
                return Ok(None);
            };
            let (width, height) = (image.width, image.height);
            let picture = Picture::new(width, height, image.bytes.into_owned());
            picture.map(Some).map_err(Unread::Unfit)
        }
    }
}

/// What programs of Windows mark a copy with that is not to be kept.
#[cfg(windows)]
mod marks {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::w;

    use crate::clipboard_io::Unread;

    /// A copy of files, and what may be beside it: a browser puts the file of a picture there with the
    /// picture.
    const CF_HDROP: u32 = 15;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIB: u32 = 8;

    pub fn left_alone() -> Result<bool, Unread> {
        // SAFETY: the names end in a zero, and the calls take numbers alone.
        let (files, excluded, wishes) = unsafe {
            let excluded = w!("ExcludeClipboardContentFromMonitorProcessing");
            let wishes = [
                RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
                RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
            ];
            (
                IsClipboardFormatAvailable(CF_HDROP) != 0
                    && IsClipboardFormatAvailable(CF_UNICODETEXT) == 0
                    && IsClipboardFormatAvailable(CF_DIB) == 0,
                IsClipboardFormatAvailable(RegisterClipboardFormatW(excluded)) != 0,
                wishes.map(|wish| (wish, IsClipboardFormatAvailable(wish) != 0)),
            )
        };
        if excluded {
            return Ok(true);
        }
        if files {
            return Err(Unread::Files);
        }
        if !wishes.iter().any(|(_, there)| *there) {
            return Ok(false);
        }
        // SAFETY: opened for this thread, and closed once.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } == 0 {
            return Err(Unread::Occupied);
        }
        let mut refused = false;
        for (wish, _) in wishes.iter().filter(|(_, there)| *there) {
            // SAFETY: the clipboard is open, and keeps the memory; it is read while locked, where it
            // is as long as what is read.
            unsafe {
                let held = GetClipboardData(*wish);
                if held.is_null() || GlobalSize(held) < size_of::<u32>() {
                    continue;
                }
                let value = GlobalLock(held).cast::<u32>();
                if !value.is_null() {
                    refused |= value.read_unaligned() == 0;
                    GlobalUnlock(held);
                }
            }
        }
        // SAFETY: opened above.
        unsafe { CloseClipboard() };
        Ok(refused)
    }
}

/// What programs of macOS mark a copy with that is not to be kept.
#[cfg(target_os = "macos")]
mod marks {
    use objc2_app_kit::NSPasteboard;

    use crate::clipboard_io::Unread;

    const MARKS: [&str; 2] = [
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
    ];
    const FILES: [&str; 2] = ["public.file-url", "NSFilenamesPboardType"];

    pub fn left_alone() -> Result<bool, Unread> {
        let types = NSPasteboard::generalPasteboard().types();
        let types = types.map(|types| types.iter().map(|kind| kind.to_string()).collect());
        let types: Vec<String> = types.unwrap_or_default();
        let one_of = |kinds: [&str; 2]| types.iter().any(|kind| kinds.contains(&kind.as_str()));
        if one_of(MARKS) {
            return Ok(true);
        }
        if one_of(FILES) {
            return Err(Unread::Files);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::picture::Picture;

    #[test]
    fn markup_says_whether_a_copy_is_text_or_a_picture() {
        for text in ["<b>one</b>", "one", "a < b", "<p>&nbsp;</p><i>x"] {
            assert!(shows_text(text), "{text}");
        }
        for picture in [
            "",
            "<meta charset='utf-8'><img src=\"https://example.com/a.png\">",
            "<html><head><title>A page</title></head><body><!-- a > b --> &nbsp;<img></body>",
            "<STYLE>p { color: red }</STYLE><img>",
            "<script>unclosed",
        ] {
            assert!(!shows_text(picture), "{picture}");
        }
    }

    /// Held by each test that uses the clipboard of the X server, of which there is one.
    #[cfg(target_os = "linux")]
    static CLIPBOARD: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// Needs an X server nobody uses and `xclip`, whose large copies come in parts.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an X server and xclip"]
    fn copies_of_another_program_are_seen_once_and_read_whole() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        fn copy(kind: &str, content: &[u8]) {
            let mut command = Command::new("xclip");
            command.args(["-selection", "clipboard", "-t", kind, "-i"]);
            command.stdin(Stdio::piped()).stdout(Stdio::null());
            let mut xclip = command.spawn().expect("xclip");
            let mut input = xclip.stdin.take().expect("its input");
            input.write_all(content).expect("written");
            drop(input);
            assert!(xclip.wait().expect("xclip").success());
        }

        /// `xclip` goes to the background before the clipboard is its own.
        fn changes(device: &mut Device) -> bool {
            (0..200).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                device.changed()
            })
        }

        let _alone = CLIPBOARD.lock();
        let mut device = Device::open().expect("a clipboard");
        let mut state = 1u32;
        for side in [16, 600] {
            let noise = (0..side * side * 4).map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            });
            let picture = Picture::new(side, side, noise.collect()).expect("a picture");
            copy("image/png", &picture.png().expect("packed"));
            assert!(changes(&mut device));
            assert!(!device.changed());
            let read = device.read(true).expect("answered");
            assert!(read == Some(Copied::Picture(picture)), "{side}: {read:?}");
        }
        copy("UTF8_STRING", "one\ntwo".as_bytes());
        assert!(changes(&mut device));
        assert_eq!(device.read(true), Ok(Some(Copied::Text("one\ntwo".into()))));
        copy("text/html", "<b>é</b>".as_bytes());
        assert!(changes(&mut device));
        let html = "<b>é</b>".to_owned();
        let marked = Copied::Formatted {
            html,
            text: String::new(),
        };
        assert_eq!(device.read(true), Ok(Some(marked)));
        let ours = Copied::Text("ours".into());
        device.write(&ours, false).expect("written");
        assert!(!device.changed(), "its own");
        assert_eq!(device.read(true), Ok(Some(ours.clone())));
        assert!(device.holds(&ours));
        // A secret of its own is not read as a copy, and is still known.
        device.write(&ours, true).expect("written");
        assert_eq!((device.read(true), device.holds(&ours)), (Ok(None), true));
        for kind in ["text/plain", "text/plain;charset=UTF-8", "TEXT"] {
            copy(kind, kind.as_bytes());
            assert!(changes(&mut device));
            assert_eq!(device.read(true), Ok(Some(Copied::Text(kind.into()))));
        }
        let file = std::env::temp_dir().join(format!("a copy {}.txt", std::process::id()));
        std::fs::write(&file, b"a").expect("written");
        let files = vec![file.clone()];
        device.write(&Copied::Files(files), false).expect("named");
        assert!(!device.changed(), "its own");
        let pasted = |kind: &str| {
            let mut command = Command::new("xclip");
            command.args(["-selection", "clipboard", "-o", "-t", kind]);
            let output = command.output().expect("xclip");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let address = url::Url::from_file_path(&file).expect("an address");
        assert_eq!(pasted("text/uri-list"), format!("{address}\r\n"));
        assert_eq!(
            pasted("x-special/gnome-copied-files"),
            format!("copy\n{address}")
        );
        assert_eq!(pasted("application/x-kde-cutselection"), "0");
        assert_eq!(pasted("UTF8_STRING"), "", "what was there before");
        assert_eq!(device.read(true), Err(Unread::Files));
        copy("UTF8_STRING", b"after");
        assert!(changes(&mut device));
        assert_eq!(pasted("UTF8_STRING"), "after");
        std::fs::remove_file(file).expect("removed");
    }

    /// What an X11 program says of its copy: to `TARGETS` it says nothing, or that it does not know the
    /// question, as some do; and it may have another copy by the time it is asked again.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an X server of its own"]
    fn a_secret_of_another_program_is_left_alone_however_it_says_so() {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
        };
        use x11rb::wrapper::ConnectionExt as _;

        /// How a program answers when it is asked for a type.
        #[derive(Clone, Copy)]
        enum Says {
            Nothing,
            No,
            This(&'static str),
        }

        /// Owns the clipboard and answers `asks` requests for the type `mark` and any for the text by
        /// `says`, which is told how many there were before; `TARGETS` it answers with `targets`.
        fn owns(targets: Says, says: fn(usize) -> Says) {
            let (ready, owned) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let (x, screen) = x11rb::connect(None).expect("an X server");
                let root = x.setup().roots[screen].root;
                let atom = |name: &str| {
                    let atom = x.intern_atom(false, name.as_bytes()).expect("asked");
                    atom.reply().expect("answered").atom
                };
                let window = x.generate_id().expect("a number");
                let (class, aux) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
                x.create_window(0, window, root, 0, 0, 1, 1, 0, class, 0, &aux)
                    .expect("a window");
                let (clipboard, all) = (atom("CLIPBOARD"), atom("TARGETS"));
                let (hint, text) = (atom("x-kde-passwordManagerHint"), atom("UTF8_STRING"));
                x.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME)
                    .expect("asked");
                x.sync().expect("done");
                ready.send(()).expect("heard");
                let mut asked = 0;
                while let Ok(event) = x.wait_for_event() {
                    let Event::SelectionRequest(request) = event else {
                        return;
                    };
                    let says = if request.target == all {
                        targets
                    } else if request.target == hint {
                        asked += 1;
                        says(asked - 1)
                    } else if request.target == text {
                        Says::This("hunter2")
                    } else {
                        Says::No
                    };
                    let (to, kind) = (request.requestor, u32::from(AtomEnum::STRING));
                    let property = match says {
                        Says::Nothing => continue,
                        Says::No => x11rb::NONE,
                        Says::This(what) => {
                            let what = what.as_bytes();
                            x.change_property8(PropMode::REPLACE, to, request.property, kind, what)
                                .expect("asked");
                            request.property
                        }
                    };
                    let told = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: to,
                        selection: request.selection,
                        target: request.target,
                        property,
                    };
                    x.send_event(false, to, EventMask::NO_EVENT, told)
                        .expect("asked");
                    x.flush().expect("sent");
                }
            });
            owned.recv().expect("the clipboard");
        }

        let _alone = CLIPBOARD.lock();
        let mut device = Device::open().expect("a clipboard");
        let there = Ok(Some(Copied::Text("hunter2".into())));
        owns(Says::No, |_| Says::No);
        assert_eq!(device.read(true), there, "no secret");
        owns(Says::No, |_| Says::This("secret"));
        assert_eq!(device.read(true), Ok(None), "it says so to that alone");
        owns(Says::Nothing, |_| Says::Nothing);
        assert_eq!(device.read(true), Ok(None), "it says nothing at all");
        owns(Says::No, |asked| {
            if asked == 0 {
                Says::No
            } else {
                Says::This("secret")
            }
        });
        assert_eq!(
            device.read(true),
            Ok(None),
            "copied while the last was read"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn files_take_the_place_of_all_that_was_there() {
        let mut device = Device::open().expect("a clipboard");
        let formatted = Copied::Formatted {
            html: "<b>old</b>".to_owned(),
            text: "old".to_owned(),
        };
        device.write(&formatted, false).expect("written");
        assert_eq!(device.clipboard.get_text().expect("there"), "old");
        let file = std::env::temp_dir().join(format!("a copy {}.txt", std::process::id()));
        std::fs::write(&file, b"a").expect("written");
        device
            .write(&Copied::Files(vec![file.clone()]), false)
            .expect("named");
        let named = device.clipboard.get().file_list().expect("there");
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].file_name(), file.file_name());
        assert!(device.clipboard.get_text().is_err());
        assert!(device.clipboard.get().html().is_err());
        assert_eq!(device.read(true), Err(Unread::Files));
        std::fs::remove_file(file).expect("removed");
    }
}
