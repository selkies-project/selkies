/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an input method writes in the program's windows, and where: Korean, Japanese, and Chinese are
//! composed from several keys, and what is not finished is shown where the session's text is.
//!
//! The primary's window has the interface draw it. The window of another display has none, and is given
//! a picture of it, in the place of the pointer that the primary's window draws at times.

use super::*;

/// The height of a line of text whose caret nobody told of, in logical pixels.
const LINE: f32 = 24.0;

/// The line a session's text is most likely written on in `window`, in logical pixels, and whether the
/// session told of it: its `caret` on `stream`, or else where the user last pressed the pointer.
/// `split` is the bar that is shown apart from the window.
fn line_in(
    window: &Window,
    stream: &DisplayGeometry,
    split: Option<(BarEdge, u32)>,
    caret: Option<[f32; 4]>,
    pressed_at: (f32, f32),
) -> ([f32; 4], bool) {
    let Some([x, y, w, h]) = caret else {
        let (x, y) = pressed_at;
        return ([x, y - LINE * 0.5, 1.0, LINE], false);
    };
    let size = surface::size(window).to_logical::<f32>(window.scale_factor());
    (
        on_picture([x, y, w, h], (size.width, size.height), stream, split),
        true,
    )
}

/// Where a caret of `stream` is in a window of `size` that shows it without the bar of `split`, in
/// logical pixels.
fn on_picture(
    caret: [f32; 4],
    size: (f32, f32),
    stream: &DisplayGeometry,
    split: Option<(BarEdge, u32)>,
) -> [f32; 4] {
    let [x, y, w, h] = caret;
    let (across, whole) = (stream.physical_width, stream.physical_height);
    let (top, end) = split_crop_y(split, whole).unwrap_or((0, whole));
    let (y, down) = (y - top as f32, end - top);
    let picture = ViewportRect::fit_aspect(size.0, size.1, across, down);
    let (sx, sy) = (
        picture.width / across.max(1) as f32,
        picture.height / down.max(1) as f32,
    );
    [
        picture.origin_x + x * sx,
        picture.origin_y + y * sy,
        (w * sx).max(1.0),
        (h * sy).max(LINE / 3.0),
    ]
}

/// What is not finished of `text` on a line.
fn unfinished_on(text: String, ([x, y, _, line], told): ([f32; 4], bool)) -> Option<Unfinished> {
    (!text.is_empty()).then_some(Unfinished {
        text,
        at: [x, y + line * 0.5],
        line,
        told,
    })
}

/// Tells an input method where the text it writes in `window` is, if that is not `known`.
fn tell_place(window: &Window, at: [f32; 4], known: &mut Option<[f64; 4]>) {
    let at = at.map(f64::from);
    if *known != Some(at) {
        *known = Some(at);
        let [x, y, w, h] = at;
        window.set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(w, h));
    }
}

impl DesktopApp {
    /// What an input method writes, for the interface's field or the session.
    pub(super) fn input_method_wrote(&mut self, ime: Ime) {
        if ime == Ime::Enabled {
            // The place was told to the method that was there before, if this one was chosen since.
            self.writing_at = None;
        }
        if !self.types_for_session() {
            let input = match ime {
                Ime::Preedit(text, _) => UiInput::Compose(text),
                Ime::Commit(text) => UiInput::TextInput(text),
                Ime::Enabled | Ime::Disabled => return,
            };
            self.front.handle_ui_input(&input);
            return;
        }
        let text = match ime {
            Ime::Preedit(text, _) => text,
            Ime::Commit(text) => {
                let verbs = self.keys.commit(&text);
                self.say_all(verbs);
                String::new()
            }
            Ime::Enabled | Ime::Disabled => String::new(),
        };
        self.keys.set_composing(!text.is_empty());
        self.show_unfinished(text);
    }

    /// Writes what an input method has not finished in window `id`, and has it begin anew: the user
    /// presses the pointer there, and the caret may go where that is, or switches the method off, and
    /// Microsoft's for Japanese would leave the word open.
    ///
    /// On Windows alone: a Wayland compositor does it itself, X11 can hand the text over without its last
    /// character, and on macOS `winit` leaves the method as it is.
    pub(super) fn finish_writing(&mut self, id: WindowId) {
        if !cfg!(windows) {
            return;
        }
        let beside = self.secondaries.get(&id);
        let (window, text) = match (beside, &self.primary, self.unfinished()) {
            (Some(sec), _, _) if sec.unfinished.is_some() => (&sec.window, &sec.composing),
            (None, Some(p), Some(text)) if p.window.id() == id => (&p.window, text),
            _ => return,
        };
        let (window, written) = (Arc::clone(window), Ime::Commit(text.clone()));
        if beside.is_some() {
            self.wrote_beside(id, written);
        } else {
            self.input_method_wrote(written);
        }
        window.set_ime_allowed(false);
        window.set_ime_allowed(true);
    }

    /// What an input method has not finished in the main window, where [`Self::input_method_wrote`]
    /// would write it: the interface's field or the session.
    fn unfinished(&self) -> Option<&String> {
        let state = &self.front.ui.state;
        if self.types_for_session() {
            return state.unfinished.as_ref().map(|one| &one.text);
        }
        let field = state.editing.as_ref().map(|field| &field.composing);
        field.filter(|text| !text.is_empty())
    }

    /// What an input method writes in the window of a display beside the primary.
    pub(super) fn wrote_beside(&mut self, win_id: WindowId, ime: Ime) {
        if ime == Ime::Enabled
            && let Some(sec) = self.secondaries.get_mut(&win_id)
        {
            sec.writing_at = None;
        }
        let Some(sec) = self.secondaries.get(&win_id) else {
            return;
        };
        let text = match ime {
            Ime::Preedit(text, _) => text,
            Ime::Commit(text) => {
                for verb in self.keys.commit(&text) {
                    self.front.tell(&sec.id, &sec.display, verb);
                }
                String::new()
            }
            Ime::Enabled | Ime::Disabled => String::new(),
        };
        self.keys.set_composing(!text.is_empty());
        let line = self.line_beside(sec);
        let unfinished = line.and_then(|line| unfinished_on(text.clone(), line));
        let (size, scale) = (surface::size(&sec.window), sec.window.scale_factor() as f32);
        let ui = &self.front.ui;
        let picture = unfinished.map(|one| ui.draw_unfinished(&one, size.into(), scale));
        if let Some(sec) = self.secondaries.get_mut(&win_id) {
            sec.show_unfinished(picture);
            sec.composing = text;
        }
    }

    /// The line of a display beside the primary that its text is written on ([`line_in`]).
    fn line_beside(&self, sec: &SecondaryWindow) -> Option<([f32; 4], bool)> {
        let stream = self.front.topology.display(&sec.id)?;
        let caret = self.caret_on(&sec.id);
        let split = sec.bar_strut.active_split();
        Some(line_in(&sec.window, stream, split, caret, sec.pressed_at))
    }

    /// The session's caret, if it is on `display`.
    fn caret_on(&self, display: &str) -> Option<[f32; 4]> {
        let caret = self.front.session_caret.as_ref();
        caret.filter(|(on, _)| on == display).map(|(_, at)| *at)
    }

    /// Shows what an input method has not finished, or nothing.
    fn show_unfinished(&mut self, text: String) {
        let unfinished = unfinished_on(text, self.session_line());
        let state = &mut self.front.ui.state;
        if state.unfinished != unfinished {
            state.unfinished = unfinished;
            self.front.ui.rebuild();
            self.front.ui.mark_dirty();
        }
    }

    /// The line of the primary display that its text is written on ([`line_in`]).
    fn session_line(&self) -> ([f32; 4], bool) {
        let Some(p) = self.primary.as_ref() else {
            return ([0.0; 4], false);
        };
        let caret = self.caret_on(PRIMARY_DISPLAY_ID);
        line_in(
            &p.window,
            self.front.topology.primary(),
            p.bar_strut.active_split(),
            caret,
            p.pressed_at,
        )
    }

    /// Lets the system's input method write where text is typed, and tells it where that is.
    pub(super) fn sync_input_method(&mut self) {
        let field = self.front.ui.field().map(|field| field.rect);
        let phone = cfg!(any(target_os = "android", target_os = "ios"));
        // A phone's method is its on-screen keyboard, which is there when it is asked for.
        let session = self.types_for_session() && (!phone || self.front.soft_keyboard);
        let writing = field.is_some() || session;
        let at = field.or_else(|| session.then(|| self.session_line().0));
        if !session && self.front.ui.state.unfinished.is_some() {
            self.keys.set_composing(false);
            self.show_unfinished(String::new());
        }
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        if writing != self.writing {
            self.writing = writing;
            self.writing_at = None;
            #[cfg(not(target_os = "android"))]
            p.window.set_ime_allowed(writing);
            #[cfg(target_os = "android")]
            if let Some(app) = surface::activity() {
                let secret = self.front.ui.field().is_some_and(|field| field.secret);
                crate::writing::show(&app, writing, secret);
            }
        }
        if let Some(at) = at {
            tell_place(&p.window, at, &mut self.writing_at);
        }
        let lines = self.secondaries.iter();
        let lines = lines.filter_map(|(id, sec)| Some((*id, self.line_beside(sec)?.0)));
        for (id, at) in lines.collect::<Vec<_>>() {
            if let Some(sec) = self.secondaries.get_mut(&id) {
                tell_place(&sec.window, at, &mut sec.writing_at);
            }
        }
    }
}

impl SecondaryWindow {
    /// Shows the picture of what an input method has not finished, or nothing.
    pub(super) fn show_unfinished(&mut self, picture: Option<(CpuSurface, [f32; 4])>) {
        if picture.is_none() && self.unfinished.is_none() {
            return;
        }
        self.unfinished = picture.map(|(drawn, place)| {
            let image = CursorImage {
                width: drawn.width,
                height: drawn.height,
                hot: (0, 0),
                pixels: drawn.pixels,
            };
            (Arc::new(image), place)
        });
        self.window.request_redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caret_is_found_on_the_picture_within_the_window() {
        let stream = DisplayGeometry::from_physical("display2", 1920, 1080, 1.0);
        // Half the size, with a bar of 60 above and below.
        let at = on_picture([960.0, 540.0, 2.0, 40.0], (960.0, 660.0), &stream, None);
        assert_eq!(at, [480.0, 330.0, 1.0, 20.0]);
        // A bar of 80 at the top has a window of its own, and the picture begins below it.
        let split = Some((BarEdge::Top, 80));
        let at = on_picture([960.0, 580.0, 2.0, 40.0], (1920.0, 1000.0), &stream, split);
        assert_eq!(at, [960.0, 500.0, 2.0, 40.0]);
        let thin = on_picture([0.0, 0.0, 0.0, 0.0], (960.0, 540.0), &stream, None);
        assert_eq!(
            thin,
            [0.0, 0.0, 1.0, LINE / 3.0],
            "a method needs some place"
        );
    }

    #[test]
    fn nothing_unfinished_is_no_box() {
        let line = ([10.0, 20.0, 1.0, 16.0], true);
        assert_eq!(unfinished_on(String::new(), line), None);
        let one = unfinished_on("に".to_owned(), line).expect("a box");
        assert_eq!((one.at, one.line, one.told), ([10.0, 28.0], 16.0, true));
    }
}
