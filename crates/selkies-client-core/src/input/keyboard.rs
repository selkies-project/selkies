/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What a keyboard says to the session.
//!
//! The rules are those of the web client (`web/selkies-web-core/lib/input.ts`), and the names too: a
//! key is told by what a browser calls its place (`KeyG`) and what it types there (`g`, `AltGraph`),
//! whatever the window's toolkit calls them. Nothing here knows a window or a system, so that every
//! layout on every system is a row of a table in the tests.
//!
//! The session repeats a held key by itself for as long as it hears that the key is held
//! ([`Keyboard::beat`]), so the system's own repeats are not sent.

use std::time::{Duration, Instant};

use xkeysym::{Keysym, key};

use super::encoder::key_heartbeat;

/// How often the session hears which keys are held. It lets one go after 0.3 s without.
pub const BEAT: Duration = Duration::from_millis(100);

/// The system the keyboard is on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum System {
    Windows,
    /// macOS and iOS, where Option shifts the level and Command is most of what Control is
    /// elsewhere.
    Apple,
    /// Linux and Android.
    Linux,
}

impl System {
    /// The one this is built for.
    #[must_use]
    pub const fn here() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_vendor = "apple") {
            Self::Apple
        } else {
            Self::Linux
        }
    }
}

/// Where on the keyboard a key with several places is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Side {
    #[default]
    Standard,
    Left,
    Right,
    Numpad,
}

/// The modifiers the system says are down.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Down {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

/// A key as it goes down, in a browser's names.
#[derive(Clone, Copy, Debug, Default)]
pub struct Press<'a> {
    /// Its place (`KeyboardEvent.code`), or `Unidentified`.
    pub code: &'a str,
    /// What it is or types (`KeyboardEvent.key`), or `Unidentified`.
    pub key: &'a str,
    /// What it types without any modifier.
    pub plain: Option<char>,
    /// All it wrote, which is more than one character where a dead key did not combine.
    pub text: Option<&'a str>,
    pub side: Side,
    pub repeat: bool,
    pub down: Down,
}

/// The settings that change what a key is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Habits {
    /// Whether Command with another key is Control with it (`mac_cmd_as_ctrl`).
    pub command_is_control: bool,
    /// Whether Option is Alt rather than a shift of the level (`mac_option_as_alt`).
    pub option_is_alt: bool,
    /// Whether the session presses the numeric pad's own keys (`keypad_keys`).
    pub keypad_keys: bool,
}

impl Default for Habits {
    fn default() -> Self {
        Self {
            command_is_control: true,
            option_is_alt: false,
            keypad_keys: false,
        }
    }
}

/// The keys that are held, and what they were sent as.
#[derive(Clone, Debug)]
pub struct Keyboard {
    system: System,
    pub habits: Habits,
    /// Each key's place and keysym, in the order they went down.
    held: Vec<(String, u32)>,
    /// What each key at Alt's place was taken for.
    alts: Vec<(String, u32)>,
    after_dead: bool,
    /// Whether an input method has text it has not finished.
    composing: bool,
    /// Where a key that switches an input method was let go, until the next key.
    switched_at: Option<String>,
    beaten: Option<Instant>,
}

/// The keysym of a character: X's own where it has one, else its place in Unicode.
#[must_use]
pub fn keysym_of(ch: char) -> u32 {
    let point = u32::from(ch);
    match point {
        0x20..=0xff => point,
        // X has two keysyms for these letters, and only some systems know the older one.
        0x0e3e | 0x11a8..=0x11ff => 0x0100_0000 | point,
        _ => Keysym::from_char(ch).raw(),
    }
}

/// The one character of a key that types one.
fn only_char(key: &str) -> Option<char> {
    let mut chars = key.chars();
    let ch = chars.next().filter(|ch| !ch.is_control())?;
    chars.next().is_none().then_some(ch)
}

/// The keysym of a key by its name.
fn named(name: &str, side: Side) -> Option<u32> {
    let sided = |left: u32, right: u32| if side == Side::Right { right } else { left };
    let padded = |main: u32, pad: u32| if side == Side::Numpad { pad } else { main };
    let keysym = match name {
        "Alt" => sided(key::Alt_L, key::Alt_R),
        "Control" => sided(key::Control_L, key::Control_R),
        "Meta" => sided(key::Super_L, key::Super_R),
        "Shift" => sided(key::Shift_L, key::Shift_R),
        "AltGraph" => key::ISO_Level3_Shift,
        "CapsLock" => key::Caps_Lock,
        "NumLock" => key::Num_Lock,
        "ScrollLock" => key::Scroll_Lock,
        "Enter" => padded(key::Return, key::KP_Enter),
        "Tab" => key::Tab,
        " " => padded(key::space, key::KP_Space),
        "ArrowDown" => padded(key::Down, key::KP_Down),
        "ArrowLeft" => padded(key::Left, key::KP_Left),
        "ArrowRight" => padded(key::Right, key::KP_Right),
        "ArrowUp" => padded(key::Up, key::KP_Up),
        "End" => padded(key::End, key::KP_End),
        "Home" => padded(key::Home, key::KP_Home),
        "PageDown" => padded(key::Next, key::KP_Next),
        "PageUp" => padded(key::Prior, key::KP_Prior),
        "Clear" => padded(key::Clear, key::KP_Begin),
        "Delete" => padded(key::Delete, key::KP_Delete),
        "Insert" => padded(key::Insert, key::KP_Insert),
        "=" => padded(key::equal, key::KP_Equal),
        "+" => padded(key::plus, key::KP_Add),
        "-" => padded(key::minus, key::KP_Subtract),
        "*" => padded(key::asterisk, key::KP_Multiply),
        "/" => padded(key::slash, key::KP_Divide),
        "." => padded(key::period, key::KP_Decimal),
        "," => padded(key::comma, key::KP_Separator),
        "Backspace" => key::BackSpace,
        "Escape" => key::Escape,
        "ContextMenu" => key::Menu,
        "Pause" => key::Pause,
        "PrintScreen" | "Print" => key::Print,
        "Cancel" => key::Cancel,
        "Execute" => key::Execute,
        "Find" => key::Find,
        "Help" => key::Help,
        "Select" => key::Select,
        "Redo" => key::Redo,
        "Undo" => key::Undo,
        "Copy" => key::XF86_Copy,
        "Cut" => key::XF86_Cut,
        "Paste" => key::XF86_Paste,
        "Compose" => key::Multi_key,
        "Convert" => key::Henkan_Mode,
        "NonConvert" => key::Muhenkan,
        "HangulMode" => key::Hangul,
        "HanjaMode" => key::Hangul_Hanja,
        "JunjaMode" => key::Hangul_Jeonja,
        "Alphanumeric" | "Eisu" => key::Eisu_toggle,
        "Hankaku" => key::Hankaku,
        "Zenkaku" => key::Zenkaku,
        "ZenkakuHankaku" => key::Zenkaku_Hankaku,
        "Hiragana" => key::Hiragana,
        "Katakana" => key::Katakana,
        "HiraganaKatakana" => key::Hiragana_Katakana,
        "KanaMode" => key::Kana_Shift,
        "KanjiMode" => key::Kanji,
        "Romaji" => key::Romaji,
        "GroupFirst" => key::ISO_First_Group,
        "GroupLast" => key::ISO_Last_Group,
        "GroupNext" => key::ISO_Next_Group,
        "GroupPrevious" => key::ISO_Prev_Group,
        "ModeChange" => key::Mode_switch,
        "AudioVolumeDown" => key::XF86_AudioLowerVolume,
        "AudioVolumeUp" => key::XF86_AudioRaiseVolume,
        "AudioVolumeMute" => key::XF86_AudioMute,
        "MicrophoneVolumeMute" => key::XF86_AudioMicMute,
        "MediaPlay" | "MediaPlayPause" => key::XF86_AudioPlay,
        "MediaPause" => key::XF86_AudioPause,
        "MediaStop" => key::XF86_AudioStop,
        "MediaTrackNext" => key::XF86_AudioNext,
        "MediaTrackPrevious" => key::XF86_AudioPrev,
        "MediaFastForward" => key::XF86_AudioForward,
        "MediaRewind" => key::XF86_AudioRewind,
        "MediaRecord" => key::XF86_AudioRecord,
        "BrightnessDown" => key::XF86_MonBrightnessDown,
        "BrightnessUp" => key::XF86_MonBrightnessUp,
        "BrowserBack" => key::XF86_Back,
        "BrowserFavorites" => key::XF86_Favorites,
        "BrowserForward" => key::XF86_Forward,
        "BrowserHome" => key::XF86_HomePage,
        "BrowserRefresh" => key::XF86_Refresh,
        "BrowserSearch" => key::XF86_Search,
        "BrowserStop" => key::XF86_Stop,
        "LaunchApplication1" => key::XF86_MyComputer,
        "LaunchApplication2" => key::XF86_Calculator,
        "LaunchMail" => key::XF86_Mail,
        "LaunchMediaPlayer" => key::XF86_AudioMedia,
        "Eject" => key::XF86_Eject,
        "WakeUp" => key::XF86_WakeUp,
        "ZoomIn" => key::XF86_ZoomIn,
        "ZoomOut" => key::XF86_ZoomOut,
        _ => {
            let number = name.strip_prefix('F').and_then(|n| n.parse::<u32>().ok());
            if let Some(number @ 1..=35) = number {
                return Some(key::F1 + number - 1);
            }
            let ch = only_char(name)?;
            return Some(match ch.to_digit(10) {
                Some(digit) if side == Side::Numpad => key::KP_0 + digit,
                _ => keysym_of(ch),
            });
        }
    };
    Some(keysym)
}

/// What a key is by its place, for a shortcut whose key an input method took or a layout that is
/// not Latin named: shortcuts are matched by the plain key of a US keyboard.
fn at_place(code: &str) -> Option<u32> {
    if let Some(letter) = code.strip_prefix("Key").and_then(only_char) {
        return Some(keysym_of(letter.to_ascii_lowercase()));
    }
    if let Some(digit) = code.strip_prefix("Digit").and_then(only_char) {
        return Some(keysym_of(digit));
    }
    let sign = match code {
        "Minus" => '-',
        "Equal" => '=',
        "BracketLeft" => '[',
        "BracketRight" => ']',
        "Backslash" => '\\',
        "Semicolon" => ';',
        "Quote" => '\'',
        "Backquote" => '`',
        "Comma" => ',',
        "Period" => '.',
        "Slash" => '/',
        "Space" => ' ',
        "Tab" | "Enter" | "Backspace" | "Delete" | "Escape" | "Insert" | "Home" | "End"
        | "PageUp" | "PageDown" | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "F1"
        | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12" => {
            return named(code, Side::Standard);
        }
        _ => return None,
    };
    Some(keysym_of(sign))
}

/// The main keyboard's key for one of the numeric pad.
const fn off_the_pad(keysym: u32) -> u32 {
    match keysym {
        key::KP_Space => key::space,
        key::KP_Enter => key::Return,
        key::KP_Equal => key::equal,
        key::KP_Multiply => key::asterisk,
        key::KP_Add => key::plus,
        key::KP_Separator => key::comma,
        key::KP_Subtract => key::minus,
        key::KP_Decimal => key::period,
        key::KP_Divide => key::slash,
        key::KP_0..=key::KP_9 => keysym - key::KP_0 + key::_0,
        key::KP_Home => key::Home,
        key::KP_Up => key::Up,
        key::KP_Prior => key::Prior,
        key::KP_Left => key::Left,
        key::KP_Begin => key::Clear,
        key::KP_Right => key::Right,
        key::KP_End => key::End,
        key::KP_Down => key::Down,
        key::KP_Next => key::Next,
        key::KP_Insert => key::Insert,
        key::KP_Delete => key::Delete,
        _ => keysym,
    }
}

/// What Windows calls the key that switches Japanese on and off: the one left of the 1 on a Japanese
/// keyboard, by two names in turn, and with Alt on others.
const SWITCHES: [&str; 3] = ["Hankaku", "KanjiMode", "Zenkaku"];

const SHIFTS: [u32; 2] = [key::Shift_L, key::Shift_R];
const CONTROLS: [u32; 2] = [key::Control_L, key::Control_R];
const ALTS: [u32; 2] = [key::Alt_L, key::Alt_R];
const METAS: [u32; 4] = [key::Super_L, key::Super_R, key::Meta_L, key::Meta_R];

/// Whether a key of this place is a modifier, and whether that is down.
fn modifier_at(code: &str, down: Down) -> Option<bool> {
    match code {
        "ShiftLeft" | "ShiftRight" => Some(down.shift),
        "ControlLeft" | "ControlRight" => Some(down.ctrl),
        "AltLeft" | "AltRight" => Some(down.alt),
        "MetaLeft" | "MetaRight" => Some(down.meta),
        _ => None,
    }
}

/// The same of a keysym, which is another one where a layout has the modifiers swapped.
fn modifier_as(keysym: u32, down: Down) -> Option<bool> {
    if SHIFTS.contains(&keysym) {
        Some(down.shift)
    } else if CONTROLS.contains(&keysym) {
        Some(down.ctrl)
    } else if ALTS.contains(&keysym) {
        Some(down.alt)
    } else if METAS.contains(&keysym) {
        Some(down.meta)
    } else {
        None
    }
}

fn press_of(keysym: u32) -> String {
    format!("kd,{keysym}")
}

fn release_of(keysym: u32) -> String {
    format!("ku,{keysym}")
}

impl Keyboard {
    /// A keyboard of `system` with nothing held.
    #[must_use]
    pub fn new(system: System) -> Self {
        Self {
            system,
            habits: Habits::default(),
            held: Vec::new(),
            alts: Vec::new(),
            after_dead: false,
            composing: false,
            switched_at: None,
            beaten: None,
        }
    }

    /// Whether a key of the session's is held.
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        !self.held.is_empty()
    }

    fn at(&self, code: &str) -> Option<u32> {
        let mut held = self.held.iter();
        held.find(|(at, _)| at == code).map(|(_, keysym)| *keysym)
    }

    fn holds(&self, keysyms: &[u32]) -> bool {
        self.held.iter().any(|(_, held)| keysyms.contains(held))
    }

    /// Whether Option is Alt now.
    fn option_is_alt(&self) -> bool {
        self.system == System::Apple && self.habits.option_is_alt
    }

    /// Whether what is at Alt's place shifts the level: nothing there was taken for Alt.
    fn alt_shifts_level(&self) -> bool {
        !self.option_is_alt()
            && !self.alts.is_empty()
            && self.alts.iter().all(|(_, keysym)| !ALTS.contains(keysym))
    }

    /// Whether the modifiers picked the character of a key, rather than making a shortcut of it.
    fn picks_character(&self, press: &Press<'_>) -> bool {
        only_char(press.key).is_some()
            && !press.down.ctrl
            && !press.down.meta
            && self.alt_shifts_level()
    }

    /// Notes a key as held, and tells of it.
    fn hold(&mut self, code: &str, keysym: u32, out: &mut Vec<String>) {
        let on_pad = off_the_pad(keysym) != keysym;
        let character = [
            key::KP_Decimal,
            key::KP_Separator,
            key::KP_Equal,
            key::KP_Space,
        ];
        let digit = (key::KP_0..=key::KP_9).contains(&keysym);
        // The pad's own keys, where the session has them; but a digit under Shift is an arrow
        // there, and under Alt, Windows makes a character of its number.
        let own = self.habits.keypad_keys
            && !character.contains(&keysym)
            && !(digit && self.holds(&SHIFTS))
            && !(self.system == System::Windows && self.holds(&ALTS));
        let keysym = if on_pad && !own {
            off_the_pad(keysym)
        } else {
            keysym
        };
        self.held.push((code.to_owned(), keysym));
        out.push(press_of(keysym));
    }

    /// Lets a key go that is held, unless another one holds the same.
    fn let_go(&mut self, code: &str, out: &mut Vec<String>) {
        if let Some(at) = self.held.iter().position(|(held, _)| held == code) {
            let (_, keysym) = self.held.remove(at);
            if !self.holds(&[keysym]) {
                out.push(release_of(keysym));
            }
        }
    }

    /// Whether a button of the interface holds the modifier of this place.
    #[must_use]
    pub fn is_soft(&self, code: &str) -> bool {
        self.held.iter().any(|(at, _)| is_soft(at, code))
    }

    /// Holds a modifier ([`SOFT`]) until this is asked for again, as a button of the interface does
    /// for a keyboard that has no such key.
    pub fn toggle_soft(&mut self, code: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.is_soft(code) {
            self.let_go(&format!("{SOFTLY}{code}"), &mut out);
        } else if let Some((_, keysym)) = SOFT.iter().find(|(at, _)| *at == code) {
            if !self.holds(&[*keysym]) {
                out.push(press_of(*keysym));
            }
            self.held.push((format!("{SOFTLY}{code}"), *keysym));
        }
        out
    }

    /// Lets go of what buttons of the interface hold.
    pub fn let_go_soft(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for (code, _) in SOFT {
            if self.is_soft(code) {
                out.extend(self.toggle_soft(code));
            }
        }
        out
    }

    /// Lets go of all that is Control to the session, for a click that is to come without it.
    pub fn let_go_control(&mut self) -> Vec<String> {
        let control = [key::Control_L, key::Control_R];
        let held = self.held.iter();
        let held = held.filter(|(_, keysym)| control.contains(keysym));
        let codes: Vec<String> = held.map(|(code, _)| code.clone()).collect();
        let mut out = Vec::new();
        for code in codes {
            self.let_go(&code, &mut out);
        }
        out
    }

    /// Lets modifiers go whose release never came, as the system took it.
    fn let_go_lost(&mut self, down: Down, out: &mut Vec<String>) {
        let lost = self.held.iter().filter(|(code, keysym)| {
            // Nobody tells whether a key that shifts the level is down, but on Apple's.
            let level = [key::ISO_Level3_Shift, key::Mode_switch].contains(keysym);
            let tells = !level || self.system == System::Apple;
            let states = [modifier_at(code, down), modifier_as(*keysym, down)];
            tells && states.iter().any(Option::is_some) && !states.contains(&Some(true))
        });
        let lost: Vec<String> = lost.map(|(code, _)| code.clone()).collect();
        for code in lost {
            self.let_go(&code, out);
            self.alts.retain(|(at, _)| *at != code);
        }
    }

    /// The modifiers of a shortcut the session does not hold, as their own presses went elsewhere.
    fn missing(&self, down: Down, alt: bool) -> Vec<u32> {
        let command = self.system == System::Apple && self.command_held_as_control();
        let wanted = [
            (down.ctrl, &CONTROLS[..], key::Control_L),
            (alt, &ALTS[..], key::Alt_L),
            (down.meta && !command, &METAS[..], key::Super_L),
            (down.shift, &SHIFTS[..], key::Shift_L),
        ];
        wanted
            .iter()
            .filter(|(down, any, _)| *down && !self.holds(any))
            .map(|(.., keysym)| *keysym)
            .collect()
    }

    fn command_held_as_control(&self) -> bool {
        ["MetaLeft", "MetaRight"]
            .iter()
            .any(|code| self.at(code) == Some(key::Control_L))
    }

    /// Whether Command is Control with this key.
    fn command_means_control(&self, press: &Press<'_>) -> bool {
        self.system == System::Apple
            && self.habits.command_is_control
            && !press.code.starts_with("Meta")
            && press.down.meta
            && !press.down.ctrl
            && !press.down.alt
    }

    /// Holds Control for the Command that is down, in place of what that was sent as.
    fn hold_command_as_control(&mut self, out: &mut Vec<String>) {
        if self.command_held_as_control() {
            return;
        }
        let right = self.at("MetaLeft").is_none() && self.at("MetaRight").is_some();
        self.let_go("MetaLeft", out);
        self.let_go("MetaRight", out);
        let command = if right { "MetaRight" } else { "MetaLeft" };
        self.hold(command, key::Control_L, out);
    }

    /// Presses a key and lets it go.
    fn tap(keysym: u32, out: &mut Vec<String>) {
        out.extend([press_of(keysym), release_of(keysym)]);
    }

    /// A key goes down: what the session is told.
    pub fn press(&mut self, press: &Press<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut press = *press;
        let wrote = press.text.filter(|text| only_char(text).is_some());
        // Wine gives the media keys the places of letters and digits, and these then their names,
        // and the numeric pad's keys their names without the lock. On Windows no layout has a key
        // with a name that writes a character, nor one among the letters.
        if self.system == System::Windows
            && (wrote.is_some() || writes(press.code))
            && is_a_name(press.key)
            && !["Dead", "Process"].contains(&press.key)
        {
            press.key = "Unidentified";
        }
        // A key without a name is the character it wrote.
        if press.key == "Unidentified"
            && let Some(wrote) = wrote
        {
            press.key = wrote;
        }
        // What is held by a button of the interface is held for this key too.
        press.down.ctrl |= self.is_soft("ControlLeft");
        press.down.alt |= self.is_soft("AltLeft");
        press.down.meta |= self.is_soft("MetaLeft");
        let press = &press;
        let Press { code, key, .. } = *press;
        let windows = self.system == System::Windows;
        let switches = windows && SWITCHES.contains(&key);
        // The lock stays here: letters go out as the ones they are. So do the repeats of the key that
        // switches an input method, which had the press itself if that was in a word.
        if key == "CapsLock" || (press.repeat && (switches || self.at(code).is_some())) {
            return out;
        }
        let of_method = self.composing || key == "Process";
        if !of_method {
            self.let_go_lost(press.down, &mut out);
        }
        self.let_go(code, &mut out);

        let is_modifier = modifier_at(code, press.down).is_some();
        let option_chord = self.option_is_alt() && press.down.alt && !is_modifier;
        let down = press.down;
        let chord = !is_modifier
            && (down.ctrl || down.meta || down.alt || option_chord)
            && !self.picks_character(press);
        if of_method {
            // An input method has the key, but not a shortcut, unless that is its own: on Windows, one
            // that it takes in the middle of a word.
            let own = self.composing && (switches || (windows && key == "Process"));
            if chord
                && key != "Dead"
                && !own
                && let Some(keysym) = at_place(code)
            {
                if self.command_means_control(press) {
                    self.hold_command_as_control(&mut out);
                }
                self.wrapped(press, |_, out| Self::tap(keysym, out), &mut out);
            }
            return out;
        }

        let mut keysym = named(key, press.side);
        if chord {
            keysym = self.of_shortcut(press, keysym, option_chord);
        } else if key == "Dead" || (self.after_dead && !is_a_name(key)) {
            // A dead key writes nothing until the next one, whose text says what became of both.
            let Some(own) = self.after_dead_key(press, &mut out) else {
                return out;
            };
            keysym = Some(own);
        }
        let Some(mut keysym) = keysym else {
            return out;
        };
        if code == "Unidentified" || code.is_empty() {
            Self::tap(keysym, &mut out);
            return out;
        }

        if self.command_means_control(press) {
            self.hold_command_as_control(&mut out);
        }
        if self.system == System::Apple {
            keysym = self.of_apple(code, keysym);
        }
        if code == "AltLeft" || code == "AltRight" {
            self.alts.retain(|(at, _)| at != code);
            self.alts.push((code.to_owned(), keysym));
        }
        let toggles = [
            key::Zenkaku_Hankaku,
            key::Eisu_toggle,
            key::Katakana,
            key::Hiragana,
            key::Romaji,
        ];
        // These come without a release.
        let passes = match self.system {
            System::Windows => toggles.contains(&keysym),
            System::Apple => keysym == key::ISO_Level3_Shift,
            System::Linux => false,
        };
        if passes {
            Self::tap(keysym, &mut out);
        } else if chord {
            let code = code.to_owned();
            self.wrapped(press, |board, out| board.hold(&code, keysym, out), &mut out);
        } else {
            self.hold(code, keysym, &mut out);
        }
        out
    }

    /// Does something with a shortcut's modifiers around it that the session does not hold.
    fn wrapped(
        &mut self,
        press: &Press<'_>,
        does: impl FnOnce(&mut Self, &mut Vec<String>),
        out: &mut Vec<String>,
    ) {
        let missing = self.missing(press.down, press.down.alt);
        out.extend(missing.iter().copied().map(press_of));
        does(self, out);
        out.extend(missing.iter().rev().copied().map(release_of));
    }

    /// The key of a shortcut: the layout's own as long as that is a Latin one, without what Caps
    /// Lock makes of it, and else the key of its place.
    fn of_shortcut(&self, press: &Press<'_>, keysym: Option<u32>, option: bool) -> Option<u32> {
        let plain = press.plain.filter(char::is_ascii).map(keysym_of);
        let place = || at_place(press.code).or(keysym);
        let Some(ch) = only_char(press.key) else {
            // Windows types nothing with Control and Alt on most layouts, and does not say the key.
            return match press.key {
                "Unidentified" | "Dead" => plain.or_else(place),
                _ => keysym,
            };
        };
        if !ch.is_ascii() || (option && writes(press.code) && !ch.is_ascii_alphanumeric()) {
            return place();
        }
        if press.side != Side::Numpad && ch.is_ascii_alphabetic() {
            let typed = if press.down.shift {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
            return Some(keysym_of(typed));
        }
        keysym
    }

    /// What Apple's modifiers are to the session.
    fn of_apple(&self, code: &str, keysym: u32) -> u32 {
        if self.habits.option_is_alt {
            match code {
                "AltLeft" => return key::Alt_L,
                "AltRight" => return key::Alt_R,
                _ => {}
            }
        }
        match keysym {
            key::Super_L if self.habits.command_is_control && !self.habits.option_is_alt => {
                key::Alt_L
            }
            key::Super_R => key::Super_L,
            key::Alt_L => key::Mode_switch,
            key::Alt_R => key::ISO_Level3_Shift,
            _ => keysym,
        }
    }

    /// Types what a key wrote after a dead key, and returns the key's own character to hold.
    fn after_dead_key(&mut self, press: &Press<'_>, out: &mut Vec<String>) -> Option<u32> {
        let dead = press.key == "Dead";
        // Pressed twice, a dead key writes its own sign.
        let text = press.text.filter(|_| self.after_dead).unwrap_or_default();
        self.after_dead = dead && text.is_empty();
        let mut chars: Vec<char> = text.chars().filter(|ch| !ch.is_control()).collect();
        let own = if chars.len() == 1 || only_char(press.key) == chars.last().copied() {
            chars.pop()
        } else {
            None
        };
        out.extend(chars.into_iter().flat_map(|ch| {
            let keysym = keysym_of(ch);
            [press_of(keysym), release_of(keysym)]
        }));
        own.map(keysym_of)
    }

    /// A key goes up. `down` is what is down after that.
    pub fn release(&mut self, code: &str, down: Down) -> Vec<String> {
        let mut out = Vec::new();
        self.let_go(code, &mut out);
        self.alts.retain(|(at, _)| at != code);
        // Windows does not tell of the first of two Shifts that go up.
        if self.system == System::Windows && code.starts_with("Shift") {
            self.let_go("ShiftRight", &mut out);
            self.let_go("ShiftLeft", &mut out);
        }
        if self.system == System::Apple && code.starts_with("Meta") && !down.meta {
            for command in ["MetaLeft", "MetaRight"] {
                if self.at(command) == Some(key::Control_L) {
                    self.let_go(command, &mut out);
                }
            }
        }
        out
    }

    /// Whether a key is down.
    #[must_use]
    pub fn holds_any(&self) -> bool {
        !self.held.is_empty()
    }

    /// Says which keys are held, where that is due.
    pub fn beat(&mut self, now: Instant) -> Option<String> {
        if self.held.is_empty() {
            self.beaten = None;
            return None;
        }
        let last = *self.beaten.get_or_insert(now);
        if now.saturating_duration_since(last) < BEAT {
            return None;
        }
        self.beaten = Some(now);
        let held: Vec<u32> = self.held.iter().map(|(_, keysym)| *keysym).collect();
        key_heartbeat(&held)
    }

    /// Whether a key that is pressed or let go switches an input method on Windows. In the middle of a
    /// word the method takes the one of a Japanese keyboard. What tells it then is that Windows lets go
    /// of it by its other name first.
    pub fn switches_method(&mut self, code: &str, key: &str, pressed: bool) -> bool {
        let switches = SWITCHES.contains(&key);
        let switched_at = self.switched_at.take();
        if !pressed {
            self.switched_at = switches.then(|| code.to_owned());
            return false;
        }
        switches || (key == "Process" && switched_at.as_deref() == Some(code))
    }

    /// Notes whether an input method has text it has not finished, and the keys with it.
    pub const fn set_composing(&mut self, composing: bool) {
        self.composing = composing;
    }

    /// Text that was finished elsewhere: an input method's, or an on-screen keyboard's. The session
    /// takes one of several characters beyond Latin whole, and others as the keys they are.
    #[must_use]
    pub fn commit(&self, text: &str) -> Vec<String> {
        let mut typed: Vec<char> = text.chars().filter(|ch| !ch.is_control()).collect();
        // A phone's keyboard begins with a capital, and Ctrl+Shift+C is not what was meant.
        if let [one] = &mut typed[..]
            && SOFT.iter().any(|(code, _)| self.is_soft(code))
        {
            one.make_ascii_lowercase();
        }
        let modified = self.holds(&CONTROLS) || self.holds(&ALTS) || self.holds(&METAS);
        let wide = typed.iter().any(|ch| keysym_of(*ch) >= 0x0100_0000);
        if typed.len() >= 2 && wide && !modified {
            return vec![super::encoder::ime_commit(&String::from_iter(typed))];
        }
        let keys = typed.into_iter().map(keysym_of);
        keys.flat_map(|keysym| [press_of(keysym), release_of(keysym)])
            .collect()
    }

    /// Forgets all that is held, as the session was told to let go of everything.
    pub fn clear(&mut self) {
        self.held.clear();
        self.alts.clear();
        self.after_dead = false;
        self.composing = false;
        self.beaten = None;
    }
}

/// The modifiers a button of the interface can hold, by their places.
pub const SOFT: [(&str, u32); 3] = [
    ("ControlLeft", key::Control_L),
    ("AltLeft", key::Alt_L),
    ("MetaLeft", key::Super_L),
];

/// What comes before the place of a key that is held by such a button.
const SOFTLY: &str = "soft:";

fn is_soft(at: &str, code: &str) -> bool {
    at.strip_prefix(SOFTLY) == Some(code)
}

/// Whether a place is a letter's or a digit's.
fn writes(code: &str) -> bool {
    code.starts_with("Key") || code.starts_with("Digit")
}

/// Whether a key's name is a name, and not what it types.
fn is_a_name(key: &str) -> bool {
    key.len() > 1 && key.is_ascii()
}

#[cfg(test)]
mod tests {
    use System::{Apple, Linux, Windows};

    use super::*;

    /// How the tables below name a keysym.
    fn word(keysym: u32) -> String {
        let name = match keysym {
            key::Shift_L => "Shift",
            key::Shift_R => "ShiftR",
            key::Control_L => "Ctrl",
            key::Control_R => "CtrlR",
            key::Alt_L => "Alt",
            key::Alt_R => "AltR",
            key::Super_L => "Super",
            key::ISO_Level3_Shift => "AltGr",
            key::Mode_switch => "Mode",
            key::Menu => "Menu",
            key::Num_Lock => "NumLock",
            key::Clear => "Clear",
            key::KP_Begin => "KP_Begin",
            key::KP_5 => "KP_5",
            key::Return => "Return",
            key::Right => "Right",
            key::Tab => "Tab",
            key::space => "space",
            key::Zenkaku_Hankaku => "Zenkaku",
            key::Hangul => "Hangul",
            key::BackSpace => "BackSpace",
            _ => {
                let mut of = (0x20..0x3100_u32).filter_map(char::from_u32);
                let ch = of.find(|ch| keysym_of(*ch) == keysym);
                return ch.map_or_else(|| format!("{keysym:#x}"), String::from);
            }
        };
        name.to_owned()
    }

    /// Messages as the tables write them: `+a` goes down, `-a` up.
    fn told(messages: &[String]) -> String {
        let of = |message: &String| {
            let (sign, keysym) = match message.split_at(3) {
                ("kd,", keysym) => ("+", keysym),
                ("ku,", keysym) => ("-", keysym),
                _ => return message.clone(),
            };
            sign.to_owned() + &word(keysym.parse().expect("a keysym"))
        };
        messages.iter().map(of).collect::<Vec<_>>().join(" ")
    }

    /// Plays keys: `+KeyA=a` goes down and types, `*KeyA=a` repeats, `-KeyA` goes up. `/x` is what
    /// the key types without modifiers, and `~x` what it wrote where that is something else.
    /// `!` lets a modifier go without anybody hearing of it.
    fn play_on(board: &mut Keyboard, keys: &str) -> String {
        let mut modifiers: Vec<(String, String)> = Vec::new();
        let mut out = Vec::new();
        for step in keys.split(' ') {
            let (sign, step) = step.split_at(1);
            let (code, typed) = step.split_once('=').unwrap_or((step, ""));
            let (typed, text) = typed.split_once('~').unwrap_or((typed, ""));
            let (typed, plain) = match typed.split_once('/') {
                Some((typed, plain)) if !typed.is_empty() => (typed, plain),
                _ => (typed, ""),
            };
            let of_name = typed.replace("Space", " ");
            let is_modifier = ["Shift", "Control", "Alt", "AltGraph", "Meta"].contains(&typed);
            let release = ["-", "!"].contains(&sign);
            if release {
                modifiers.retain(|(at, _)| at != code);
            } else if is_modifier {
                modifiers.push((code.to_owned(), typed.to_owned()));
            }
            let is = |name: &str| modifiers.iter().any(|(_, held)| held == name);
            let down = Down {
                ctrl: is("Control"),
                alt: is("Alt"),
                shift: is("Shift"),
                meta: is("Meta"),
            };
            let side = match code {
                code if code.starts_with("Numpad") => Side::Numpad,
                code if code.ends_with("Right") => Side::Right,
                code if code.ends_with("Left") => Side::Left,
                _ => Side::Standard,
            };
            let wrote = match (typed, text) {
                ("Dead", "") => None,
                (_, "") => Some(of_name.as_str()),
                (_, text) => Some(text),
            };
            let messages = match sign {
                "!" => Vec::new(),
                "-" => board.release(code, down),
                _ => board.press(&Press {
                    code,
                    key: &of_name,
                    plain: plain.chars().next().or_else(|| only_char(&of_name)),
                    text: wrote,
                    side,
                    repeat: sign == "*",
                    down,
                }),
            };
            out.extend(messages);
        }
        told(&out)
    }

    fn play(system: System, keys: &str) -> String {
        play_on(&mut Keyboard::new(system), keys)
    }

    /// Rows of what is pressed and what the session hears, each on every one of the systems.
    #[track_caller]
    fn table(systems: &[System], rows: &[(&str, &str)]) {
        for system in systems {
            for (keys, hears) in rows {
                assert_eq!(play(*system, keys), *hears, "{system:?}: {keys}");
            }
        }
    }

    const ALL: [System; 3] = [Windows, Apple, Linux];

    #[test]
    fn letters_and_signs_are_the_ones_they_type() {
        table(
            &ALL,
            &[
                ("+KeyG=g -KeyG", "+g -g"),
                (
                    "+ShiftLeft=Shift +KeyG=G -KeyG -ShiftLeft",
                    "+Shift +G -G -Shift",
                ),
                // Released after Shift, a key is still what it went down as.
                (
                    "+ShiftLeft=Shift +Digit4=$ -ShiftLeft -Digit4",
                    "+Shift +$ -Shift -$",
                ),
                ("+KeyZ=y -KeyZ", "+y -y"),                     // German
                ("+Digit2=é -Digit2", "+é -é"),                 // French
                ("+KeyG=п -KeyG +KeyH=р -KeyH", "+п -п +р -р"), // Russian
                ("+KeyG=γ -KeyG", "+γ -γ"),                     // Greek
                ("+Unidentified=ü", "+ü -ü"),
                // A layout the window's toolkit does not know still says what was written.
                (
                    "+Digit4=Unidentified~4 -Digit4 +Digit0=0 -Digit0",
                    "+4 -4 +0 -0",
                ),
                (
                    "+ShiftLeft=Shift +Digit1=Unidentified~! -ShiftLeft -Digit1 +Digit4=Unidentified~4",
                    "+Shift +! -Shift -! +4",
                ),
                (
                    "+ControlLeft=Control +Digit4=Unidentified -Digit4",
                    "+Ctrl +4 -4",
                ),
            ],
        );
        // X's own keysyms where it has them, as the page sends, and Unicode's where not.
        assert_eq!(keysym_of('ф'), 0x06c6);
        assert_eq!(keysym_of('γ'), 0x07e3);
        assert_eq!(keysym_of('€'), 0x20ac);
        assert_eq!(keysym_of('한'), 0x0100_d55c);
        assert_eq!(keysym_of('漢'), 0x0100_6f22);
        assert_eq!(keysym_of('😀'), 0x0101_f600);
    }

    #[test]
    fn a_letter_is_no_media_key_on_windows() {
        table(
            &[Windows],
            &[
                ("+KeyB=AudioVolumeUp~b -KeyB", "+b -b"),
                (
                    "+ShiftLeft=Shift +KeyG=MediaPlayPause~G -KeyG +Digit8=Zenkaku~*",
                    "+Shift +G -G +*",
                ),
                (
                    "+ControlLeft=Control +KeyC=AudioVolumeDown -KeyC",
                    "+Ctrl +c -c",
                ),
                ("+KeyE=Dead -KeyE", ""),
                ("+Numpad5=Clear~5 -Numpad5", "+5 -5"),
                ("+Numpad5=Clear~\u{c} -Numpad5", "+Clear -Clear"),
            ],
        );
        // The keys of these names are still themselves, and a layout of xkb's may have arrows
        // among the letters.
        let volume = Keyboard::new(Windows).press(&Press {
            code: "AudioVolumeUp",
            key: "AudioVolumeUp",
            ..Press::default()
        });
        assert_eq!(volume, [press_of(key::XF86_AudioRaiseVolume)]);
        table(&[Linux], &[("+KeyS=ArrowRight -KeyS", "+Right -Right")]);
    }

    #[test]
    fn caps_lock_stays_here_and_letters_are_final() {
        table(
            &ALL,
            &[
                ("+CapsLock=CapsLock -CapsLock", ""),
                ("+KeyA=A -KeyA +KeyG=G -KeyG", "+A -A +G -G"),
                // A shortcut is the same one with the lock on.
                (
                    "+ControlLeft=Control +KeyC=C -KeyC -ControlLeft",
                    "+Ctrl +c -c -Ctrl",
                ),
                (
                    "+ControlLeft=Control +ShiftLeft=Shift +KeyC=c -KeyC",
                    "+Ctrl +Shift +C -C",
                ),
            ],
        );
    }

    #[test]
    fn a_soft_modifier_is_held_for_keys_and_texts_until_it_is_pressed_again() {
        let mut keyboard = Keyboard::new(Linux);
        let control = [press_of(key::Control_L)];
        assert_eq!(keyboard.toggle_soft("ControlLeft"), control);
        assert!(keyboard.is_soft("ControlLeft") && !keyboard.is_soft("AltLeft"));
        // The system knows of no Control, and the key does not let go of it.
        let c = Press {
            code: "KeyC",
            key: "c",
            plain: Some('c'),
            ..Press::default()
        };
        assert_eq!(keyboard.press(&c), ["kd,99"]);
        assert_eq!(keyboard.release("KeyC", Down::default()), ["ku,99"]);
        // Another layout's key is the shortcut's at its place, as with a Control of its own.
        let c = Press {
            key: "с",
            plain: Some('с'),
            ..c
        };
        assert_eq!(keyboard.press(&c), ["kd,99"]);
        assert_eq!(keyboard.release("KeyC", Down::default()), ["ku,99"]);
        // A phone writes, with a capital at first.
        assert_eq!(keyboard.commit("V"), ["kd,118", "ku,118"]);
        // It is said to be held as long as it is, or the server lets go of it.
        let now = Instant::now();
        assert_eq!(keyboard.beat(now), None);
        assert_eq!(keyboard.beat(now + BEAT).as_deref(), Some("kh,65507"));

        assert_eq!(keyboard.toggle_soft("AltLeft"), [press_of(key::Alt_L)]);
        let both = [release_of(key::Control_L), release_of(key::Alt_L)];
        assert_eq!(keyboard.let_go_soft(), both);
        assert!(!keyboard.is_holding());
        assert_eq!(keyboard.commit("V"), ["kd,86", "ku,86"]);
        assert!(keyboard.toggle_soft("KeyC").is_empty());
    }

    #[test]
    fn control_is_let_go_of_for_a_click_and_once() {
        let mut keyboard = Keyboard::new(Apple);
        let down = Down {
            ctrl: true,
            ..Down::default()
        };
        let press = Press {
            code: "ControlLeft",
            key: "Control",
            side: Side::Left,
            down,
            ..Press::default()
        };
        assert_eq!(keyboard.press(&press), [press_of(key::Control_L)]);
        assert_eq!(keyboard.let_go_control(), [release_of(key::Control_L)]);
        assert!(keyboard.let_go_control().is_empty());
        assert!(keyboard.release("ControlLeft", Down::default()).is_empty());
    }

    #[test]
    fn altgr_picks_the_character() {
        table(
            &[Windows, Linux],
            &[
                // German: @ € { \ µ. French: # and €.
                (
                    "+AltRight=AltGraph +KeyQ=@/q -KeyQ -AltRight",
                    "+AltGr +@ -@ -AltGr",
                ),
                ("+AltRight=AltGraph +KeyE=€/e -KeyE", "+AltGr +€ -€"),
                ("+AltRight=AltGraph +Digit7={/7 -Digit7", "+AltGr +{ -{"),
                ("+AltRight=AltGraph +KeyM=µ/m -KeyM", "+AltGr +µ -µ"),
                ("+AltRight=AltGraph +Digit3=#/\" -Digit3", "+AltGr +# -#"),
                // On a US layout the same key is Alt.
                ("+AltRight=Alt +KeyF=f -KeyF -AltRight", "+AltR +f -f -AltR"),
            ],
        );
    }

    #[test]
    fn a_shortcut_is_a_latin_key() {
        table(
            &[Windows, Linux],
            &[
                (
                    "+ControlLeft=Control +KeyC=с/с -KeyC -ControlLeft",
                    "+Ctrl +c -c -Ctrl",
                ), // Russian
                ("+ControlLeft=Control +KeyV=ω/ω -KeyV", "+Ctrl +v -v"), // Greek
                ("+AltLeft=Alt +KeyF=а/а -KeyF", "+Alt +f -f"),
                // The layout's Latin letter wins over the place: German Ctrl+Z, French Ctrl+A.
                ("+ControlLeft=Control +KeyY=z -KeyY", "+Ctrl +z -z"),
                ("+ControlLeft=Control +KeyQ=a -KeyQ", "+Ctrl +a -a"),
                // Control and Alt, where Windows says no key.
                (
                    "+ControlLeft=Control +AltLeft=Alt +KeyT=Unidentified/t -KeyT",
                    "+Ctrl +Alt +t -t",
                ),
                (
                    "+ControlLeft=Control +AltLeft=Alt +KeyY=Unidentified/z -KeyY",
                    "+Ctrl +Alt +z -z",
                ),
                (
                    "+ControlLeft=Control +AltLeft=Alt +Digit1=Unidentified/1",
                    "+Ctrl +Alt +1",
                ),
                (
                    "+ControlLeft=Control +AltLeft=Alt +KeyT=Unidentified/е",
                    "+Ctrl +Alt +t",
                ),
                (
                    "+MetaLeft=Meta +KeyL=l -KeyL -MetaLeft",
                    "+Super +l -l -Super",
                ),
            ],
        );
    }

    #[test]
    fn a_held_key_goes_down_once_and_is_told_of() {
        table(
            &ALL,
            &[
                ("+KeyW=w *KeyW=w *KeyW=w -KeyW", "+w -w"),
                // What repeats does not change with a Shift pressed beside it.
                (
                    "+KeyW=w *KeyW=w +ShiftLeft=Shift *KeyW=W -KeyW",
                    "+w +Shift -w",
                ),
            ],
        );
        let mut board = Keyboard::new(Windows);
        let start = Instant::now();
        assert_eq!(board.beat(start), None);
        let _ = play_on(&mut board, "+ShiftLeft=Shift +ArrowRight=ArrowRight");
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(board.beat(at(0)), None, "the presses were just told");
        assert_eq!(board.beat(at(50)), None);
        let both = format!("kh,{},{}", key::Shift_L, key::Right);
        assert_eq!(board.beat(at(100)).as_ref(), Some(&both));
        assert_eq!(board.beat(at(150)), None);
        assert_eq!(board.beat(at(204)), Some(both));
        let _ = board.release("ArrowRight", Down::default());
        let shift = format!("kh,{}", key::Shift_L);
        assert_eq!(board.beat(at(320)), Some(shift), "a modifier too");
        let _ = board.release("ShiftLeft", Down::default());
        assert_eq!(board.beat(at(500)), None);
    }

    #[test]
    fn a_dead_key_writes_with_the_next_one() {
        table(
            &[Windows, Linux],
            &[
                (
                    "+Equal=Dead -Equal +KeyE=é~é -KeyE +KeyE=e -KeyE",
                    "+é -é +e -e",
                ),
                // Shift between the two changes nothing.
                (
                    "+Equal=Dead -Equal +ShiftLeft=Shift +KeyA=Â~Â -KeyA",
                    "+Shift +Â -Â",
                ),
                // With Space it is its own sign, and so it is pressed twice.
                ("+Equal=Dead -Equal +Space=Space~^ -Space", "+^ -^"),
                (
                    "+Equal=Dead -Equal +Equal=Dead~^^ -Equal +KeyA=a",
                    "+^ -^ +^ -^ +a",
                ),
                // Where they do not combine, both are written, and the second key is held.
                ("+Equal=Dead -Equal +KeyX=x~´x -KeyX", "+´ -´ +x -x"),
                // It is no part of a shortcut.
                ("+ControlLeft=Control +Backquote=Dead/^", "+Ctrl +^"),
            ],
        );
    }

    #[test]
    fn the_numeric_pad_and_the_keys_beside_the_letters() {
        table(
            &ALL,
            &[
                ("+Numpad5=5 -Numpad5", "+5 -5"),
                ("+Numpad5=Clear -Numpad5", "+Clear -Clear"),
                ("+NumpadEnter=Enter -NumpadEnter", "+Return -Return"),
                ("+NumLock=NumLock -NumLock", "+NumLock -NumLock"),
                ("+ContextMenu=ContextMenu -ContextMenu", "+Menu -Menu"),
            ],
        );
        let mut board = Keyboard::new(Windows);
        board.habits.keypad_keys = true;
        assert_eq!(
            play_on(&mut board, "+Numpad5=5 -Numpad5 +Numpad5=Clear -Numpad5"),
            "+KP_5 -KP_5 +KP_Begin -KP_Begin"
        );
        let shifted = play_on(&mut board, "+ShiftLeft=Shift +Numpad5=5");
        assert_eq!(shifted, "+Shift +5");
    }

    #[test]
    fn an_input_method_has_the_keys_but_not_the_shortcuts() {
        // Japanese and Korean, with their methods on.
        table(
            &ALL,
            &[
                ("+KeyK=Process -KeyK +Enter=Process -Enter", ""),
                ("+ControlLeft=Control +KeyC=Process -KeyC", "+Ctrl +c -c"),
            ],
        );
        table(
            &[Windows],
            &[("+Backquote=ZenkakuHankaku", "+Zenkaku -Zenkaku")],
        );
        table(&[Linux], &[("+Lang1=HangulMode -Lang1", "+Hangul -Hangul")]);
        for system in ALL {
            let mut board = Keyboard::new(system);
            board.set_composing(true);
            assert_eq!(play_on(&mut board, "+KeyA=a -KeyA +Space=Space"), "");
            board.set_composing(false);
            assert_eq!(play_on(&mut board, "+KeyA=a -KeyA"), "+a -a");
        }
    }

    #[test]
    fn a_chord_the_input_method_takes_stays_with_it() {
        // Ctrl+U makes Hiragana of a Japanese word, and Alt with the key left of the 1 switches the
        // method off. It has no use for Ctrl+C.
        let of_method = "+ControlLeft=Control +KeyU=Process -KeyU -ControlLeft \
                         +AltLeft=Alt +Backquote=KanjiMode -Backquote -AltLeft";
        let shortcut = "+ControlLeft=Control +KeyC=c -KeyC -ControlLeft";
        let mut board = Keyboard::new(Windows);
        board.set_composing(true);
        assert_eq!(play_on(&mut board, of_method), "");
        assert_eq!(play_on(&mut board, shortcut), "+Ctrl +c -c -Ctrl");
        // Held for longer than the word lasts.
        board.set_composing(false);
        let hears = play_on(&mut board, "+AltLeft=Alt *Backquote=KanjiMode -AltLeft");
        assert_eq!(hears, "+Alt -Alt");
        for system in [Apple, Linux] {
            let mut board = Keyboard::new(system);
            board.set_composing(true);
            let hears = play_on(&mut board, "+AltLeft=Alt +Backquote=KanjiMode");
            assert_eq!(hears, "+Alt +` -` -Alt", "{system:?}: the method left it");
        }
    }

    #[test]
    fn the_key_that_switches_a_method_is_known_in_a_word_too() {
        let mut board = Keyboard::new(Windows);
        let mut switches = |code, key, pressed| board.switches_method(code, key, pressed);
        assert!(switches("Backquote", "KanjiMode", true));
        // A Japanese keyboard, in the middle of a word and then without one.
        assert!(!switches("Backquote", "Zenkaku", false));
        assert!(switches("Backquote", "Process", true));
        assert!(!switches("Backquote", "Zenkaku", false));
        assert!(switches("Backquote", "Hankaku", true));
        // Letters, and the sign at that place on others.
        assert!(!switches("Backquote", "Zenkaku", false));
        assert!(!switches("KeyK", "Process", true));
        assert!(!switches("Backquote", "Process", true));
    }

    #[test]
    fn finished_text_goes_whole_where_the_session_takes_it_so() {
        let mut board = Keyboard::new(Windows);
        let commit = |board: &Keyboard, text| told(&board.commit(text));
        assert_eq!(
            commit(&board, "今日は、いい天気"),
            "co,end,今日は、いい天気"
        );
        assert_eq!(commit(&board, "안녕"), "co,end,안녕");
        assert_eq!(commit(&board, "é"), "+é -é");
        assert_eq!(commit(&board, "ab\r"), "+a -a +b -b");
        let _ = play_on(&mut board, "+ControlLeft=Control");
        assert!(!commit(&board, "안녕").contains("co,end"));
    }

    #[test]
    fn a_modifier_the_system_took_is_neither_stuck_nor_missing() {
        table(
            &ALL,
            &[
                // Its release went to another window.
                (
                    "+ControlLeft=Control !ControlLeft +KeyA=a",
                    "+Ctrl -Ctrl +a",
                ),
            ],
        );
        // Its press did.
        let mut board = Keyboard::new(Linux);
        let press = Press {
            code: "KeyC",
            key: "c",
            down: Down {
                ctrl: true,
                ..Down::default()
            },
            ..Press::default()
        };
        assert_eq!(told(&board.press(&press)), "+Ctrl +c -Ctrl");
        // Windows tells of one release where two Shifts were down.
        table(
            &[Windows],
            &[(
                "+ShiftLeft=Shift +ShiftRight=Shift -ShiftRight",
                "+Shift +ShiftR -ShiftR -Shift",
            )],
        );
    }

    #[test]
    fn command_is_control_and_option_shifts_the_level() {
        table(
            &[Apple],
            &[
                (
                    "+MetaLeft=Meta +KeyC=c -KeyC -MetaLeft",
                    "+Alt -Alt +Ctrl +c -c -Ctrl",
                ),
                (
                    "+MetaRight=Meta +KeyC=с/с -KeyC -MetaRight",
                    "+Super -Super +Ctrl +c -c -Ctrl",
                ),
                // German Option+L.
                ("+AltLeft=Alt +KeyL=@/l -KeyL -AltLeft", "+Mode +@ -@ -Mode"),
                ("+AltRight=Alt +KeyL=@/l -KeyL", "+AltGr -AltGr +@ -@"),
                // Control stays Control.
                ("+ControlLeft=Control +KeyC=c", "+Ctrl +c"),
            ],
        );
        let mut board = Keyboard::new(Apple);
        board.habits.option_is_alt = true;
        assert_eq!(
            play_on(&mut board, "+AltLeft=Alt +KeyL=@/l -KeyL -AltLeft"),
            "+Alt +l -l -Alt"
        );
        assert_eq!(
            play_on(&mut board, "+AltLeft=Alt +KeyE=Dead/´ -KeyE"),
            "+Alt +e -e"
        );
    }

    #[test]
    fn two_keys_of_one_keysym_are_let_go_once() {
        table(
            &ALL,
            &[(
                "+Enter=Enter +NumpadEnter=Enter -Enter -NumpadEnter",
                "+Return +Return -Return",
            )],
        );
    }
}
