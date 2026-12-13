// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Command-line and environment configuration for the session client.

use std::path::{Path, PathBuf};

/// Usage printed by `--help`.
pub const USAGE: &str = "\
Usage: selkies-qemu --dbus-addr ADDRESS [OPTIONS]

Connect a running QEMU D-Bus display to the running session compositor.

Required (or set QEMU_DBUS_ADDR):
  --dbus-addr ADDRESS       QEMU peer-to-peer D-Bus address

Options:
  --wayland-display NAME    Wayland socket name or absolute path [wayland-0]
  --runtime-dir PATH        Directory for a named Wayland socket [XDG_RUNTIME_DIR]
  --consoles N              Number of QEMU consoles to attach, 1 or 2 [1]
  --audio-mode MODE         pulse, stdout, null, or off [pulse]
  --audio-sink NAME         PulseAudio playback sink [server default]
  --audio-source NAME       PulseAudio capture source [server default]
  --pulse-server SERVER     PulseAudio server [PULSE_SERVER]
  --microphone              Enable QEMU AudioInListener in PulseAudio mode
  --no-dmabuf               Disable zero-copy DMA-BUF scanouts
  --no-shm                  Disable zero-copy shared-memory scanouts
  --log-level LEVEL         error, warn, info, or debug [info]
  --help                    Print this help
  --version                 Print the version

Audio stdout is raw negotiated PCM, not WAV. PulseAudio mode uses pacat and
parec from the session's PATH and never starts a sound server.
";

/// Where negotiated guest PCM is played, or whether D-Bus audio is disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioMode {
    /// Play through PulseAudio and optionally capture the microphone.
    #[default]
    Pulse,
    /// Write raw PCM bytes to standard output.
    Stdout,
    /// Consume PCM without playing it, useful for diagnostics.
    Null,
    /// Do not register either audio listener.
    Off,
}

impl AudioMode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pulse" | "pulseaudio" => Ok(Self::Pulse),
            "stdout" => Ok(Self::Stdout),
            "null" => Ok(Self::Null),
            "off" => Ok(Self::Off),
            _ => Err(format!(
                "audio mode {raw:?} must be pulse, stdout, null, or off"
            )),
        }
    }

    /// Whether QEMU's audio output listener should be registered.
    pub fn plays_output(self) -> bool {
        self != Self::Off
    }

    /// Whether QEMU's audio input listener and PulseAudio capture should be enabled.
    pub fn captures_input(self) -> bool {
        self == Self::Pulse
    }
}

/// Fully validated settings for one client process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub dbus_addr: String,
    pub wayland_display: String,
    pub runtime_dir: Option<PathBuf>,
    pub consoles: u32,
    pub audio_mode: AudioMode,
    pub audio_sink: Option<String>,
    pub audio_source: Option<String>,
    pub pulse_server: Option<String>,
    pub microphone: bool,
    pub dmabuf: bool,
    pub shared_map: bool,
    pub log_level: String,
}

impl Config {
    /// Parses arguments after the executable name and environment through injectable readers.
    ///
    /// Command-line values take precedence over their corresponding environment variables.
    ///
    /// # Errors
    ///
    /// An unknown option, malformed value, missing D-Bus address, or invalid cross-field setting
    /// is returned with a message suitable for the command line.
    pub fn parse<I, S, F>(args: I, getenv: F) -> Result<Action, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        F: Fn(&str) -> Option<String>,
    {
        let env = |key: &str| getenv(key).map(|value| value.trim().to_owned());
        let mut config = Self {
            dbus_addr: env("QEMU_DBUS_ADDR").unwrap_or_default(),
            wayland_display: env("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".to_owned()),
            runtime_dir: env("XDG_RUNTIME_DIR").map(PathBuf::from),
            consoles: parse_consoles(env("QEMU_CONSOLES").as_deref().unwrap_or("1"))?,
            audio_mode: AudioMode::parse(env("QEMU_AUDIO_MODE").as_deref().unwrap_or("pulse"))?,
            audio_sink: nonempty(env("QEMU_AUDIO_SINK")),
            audio_source: nonempty(env("QEMU_AUDIO_SOURCE")),
            pulse_server: nonempty(env("PULSE_SERVER")),
            microphone: parse_bool(env("QEMU_MICROPHONE").as_deref().unwrap_or("false"))?,
            dmabuf: !parse_bool(env("QEMU_DBUS_NO_DMABUF").as_deref().unwrap_or("false"))?,
            shared_map: !parse_bool(env("QEMU_DBUS_NO_SHARED_MAP").as_deref().unwrap_or("false"))?,
            log_level: env("LOG_LEVEL").unwrap_or_else(|| "info".to_owned()),
        };

        let mut args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .peekable();
        while let Some(arg) = args.next() {
            let option = arg
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected positional argument {arg:?}"))?;
            let (name, inline) = option
                .split_once('=')
                .map_or((option, None), |(name, value)| {
                    (name, Some(value.to_owned()))
                });
            let mut value = |name: &str| -> Result<String, String> {
                match inline {
                    Some(ref value) => Ok(value.clone()),
                    None => args
                        .next()
                        .ok_or_else(|| format!("--{name} requires a value")),
                }
            };
            match name {
                "help" => return Ok(Action::Help),
                "version" => return Ok(Action::Version),
                "dbus-addr" => config.dbus_addr = value(name)?,
                "wayland-display" => config.wayland_display = value(name)?,
                "runtime-dir" => config.runtime_dir = Some(PathBuf::from(value(name)?)),
                "consoles" => config.consoles = parse_consoles(&value(name)?)?,
                "audio-mode" => config.audio_mode = AudioMode::parse(&value(name)?)?,
                "audio-sink" => config.audio_sink = nonempty(Some(value(name)?)),
                "audio-source" => config.audio_source = nonempty(Some(value(name)?)),
                "pulse-server" => config.pulse_server = nonempty(Some(value(name)?)),
                "microphone" => config.microphone = parse_optional_bool(inline.as_deref())?,
                "no-dmabuf" => config.dmabuf = !parse_optional_bool(inline.as_deref())?,
                "no-shm" => config.shared_map = !parse_optional_bool(inline.as_deref())?,
                "log-level" => config.log_level = value(name)?,
                _ => return Err(format!("unknown option --{name}\n{USAGE}")),
            }
        }
        config.validate()?;
        Ok(Action::Run(config))
    }

    fn validate(&mut self) -> Result<(), String> {
        self.dbus_addr = self.dbus_addr.trim().to_owned();
        self.wayland_display = self.wayland_display.trim().to_owned();
        self.log_level = self.log_level.trim().to_ascii_lowercase();
        if self.dbus_addr.is_empty() {
            return Err("--dbus-addr or QEMU_DBUS_ADDR is required".to_owned());
        }
        if self.dbus_addr.contains('\0') {
            return Err("the QEMU D-Bus address contains a NUL byte".to_owned());
        }
        if self.wayland_display.is_empty() || self.wayland_display.contains('\0') {
            return Err("the Wayland display name must not be empty or contain NUL".to_owned());
        }
        if !matches!(self.log_level.as_str(), "error" | "warn" | "info" | "debug") {
            return Err(format!(
                "log level {:?} must be error, warn, info, or debug",
                self.log_level
            ));
        }
        if self.audio_mode != AudioMode::Pulse && self.pulse_server.is_some() {
            return Err("--pulse-server requires --audio-mode pulse".to_owned());
        }
        if self.audio_mode == AudioMode::Off && self.microphone {
            return Err("--microphone cannot be combined with --audio-mode off".to_owned());
        }
        if !self.dmabuf && !self.shared_map {
            tracing::warn!(target: "qemu", "both zero-copy scanout paths are disabled; using inline frames");
        }
        Ok(())
    }

    /// Resolves the Wayland display as an absolute path or beneath the runtime directory.
    ///
    /// # Errors
    ///
    /// A bare socket name requires `XDG_RUNTIME_DIR` or `--runtime-dir`.
    pub fn wayland_socket_path(&self) -> Result<PathBuf, String> {
        let display = Path::new(&self.wayland_display);
        if display.is_absolute() {
            return Ok(display.to_path_buf());
        }
        self.runtime_dir
            .as_ref()
            .map(|dir| dir.join(display))
            .ok_or_else(|| "XDG_RUNTIME_DIR is required for a named Wayland display".to_owned())
    }
}

/// The action requested from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Run(Config),
    Help,
    Version,
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim().to_owned();
        (!value.is_empty()).then_some(value)
    })
}

fn parse_consoles(raw: &str) -> Result<u32, String> {
    match raw.trim().parse::<u32>() {
        Ok(value @ 1..=2) => Ok(value),
        _ => Err(format!("console count {raw:?} must be 1 or 2")),
    }
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        _ => Err(format!("boolean value {raw:?} must be true or false")),
    }
}

fn parse_optional_bool(raw: Option<&str>) -> Result<bool, String> {
    raw.map_or(Ok(true), parse_bool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn environment(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let values: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| values.get(key).cloned()
    }

    #[test]
    fn command_line_overrides_environment_and_resolves_socket() {
        let env = environment(&[
            ("QEMU_DBUS_ADDR", "unix:path=/from-environment"),
            ("QEMU_CONSOLES", "1"),
            ("XDG_RUNTIME_DIR", "/runtime"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ]);
        let action = Config::parse(
            [
                "--dbus-addr=unix:path=/from-cli",
                "--consoles",
                "2",
                "--audio-mode=null",
                "--no-dmabuf",
                "--microphone",
            ],
            env,
        )
        .unwrap();
        let Action::Run(config) = action else {
            panic!("expected runnable configuration");
        };
        assert_eq!(config.dbus_addr, "unix:path=/from-cli");
        assert_eq!(config.consoles, 2);
        assert!(!config.dmabuf);
        assert!(config.shared_map);
        assert!(config.microphone);
        assert_eq!(config.audio_mode, AudioMode::Null);
        assert_eq!(
            config.wayland_socket_path().unwrap(),
            PathBuf::from("/runtime/wayland-1")
        );
    }

    #[test]
    fn microphone_capture_requires_pulseaudio_mode() {
        assert!(AudioMode::Pulse.captures_input());
        for mode in [AudioMode::Null, AudioMode::Stdout, AudioMode::Off] {
            assert!(!mode.captures_input());
        }
    }

    #[test]
    fn invalid_settings_are_rejected_before_connecting() {
        let none = |_: &str| None::<String>;
        assert!(Config::parse(["--consoles", "3"], none).is_err());
        assert!(Config::parse(["--audio-mode", "wav"], none).is_err());
        assert!(Config::parse(["--log-level", "trace"], none).is_err());
        assert!(
            Config::parse(
                [
                    "--dbus-addr",
                    "unix:path=/qemu",
                    "--audio-mode",
                    "off",
                    "--microphone"
                ],
                none
            )
            .is_err()
        );
        assert!(Config::parse(["--dbus-addr", "unix:path=/qemu"], none).is_ok());
    }

    #[test]
    fn absolute_wayland_socket_needs_no_runtime_directory() {
        let action = Config::parse(
            [
                "--dbus-addr",
                "unix:path=/qemu",
                "--wayland-display",
                "/session/wayland-0",
            ],
            |_| None,
        )
        .unwrap();
        let Action::Run(config) = action else {
            unreachable!()
        };
        assert_eq!(
            config.wayland_socket_path().unwrap(),
            PathBuf::from("/session/wayland-0")
        );
    }
}
