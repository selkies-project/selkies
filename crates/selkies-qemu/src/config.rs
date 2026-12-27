// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Command-line and environment configuration for the session client.

use std::path::{Path, PathBuf};

use crate::profile::{EnvFormat, ProfileRequest};

/// Default D-Bus well-known name QEMU acquires on a message bus.
pub const DEFAULT_DBUS_DESTINATION: &str = "org.qemu";

/// Usage printed by `--help`.
pub const USAGE: &str = "\
Usage: selkies qemu (--dbus-addr ADDRESS | --qmp PATH | --dbus-fd FD) [QEMU_OPTIONS] [SELKIES_OPTIONS]
       selkies qemu --attach (--dbus-addr ADDRESS | --qmp PATH | --dbus-fd FD) [QEMU_OPTIONS]
       selkies qemu --print-selkies-env [TRANSPORT] [QEMU_OPTIONS]

Stream a running QEMU D-Bus VM through Selkies' embedded Wayland server in one command,
attach to an already-running Wayland compositor (--attach / --wayland-display), or print a
QEMU-tailored SELKIES_* environment profile (probing QEMU when a transport is given).

Connection (exactly one transport for normal run; optional for --print-selkies-env):
  --dbus-addr ADDRESS       D-Bus address (message bus by default; QEMU_DBUS_ADDR)
  --dbus-dest NAME          D-Bus bus destination name [org.qemu] (QEMU_DBUS_DEST)
  --p2p                     Treat --dbus-addr as a direct P2P peer (QEMU_DBUS_P2P)
  --qmp PATH                QEMU QMP Unix socket for -display dbus,p2p=yes (QEMU_QMP_SOCKET)
  --dbus-fd FD              Inherited connected P2P D-Bus socket descriptor (QEMU_DBUS_FD)
  --wait                    Wait for QEMU to become reachable before connecting (QEMU_WAIT)
  --reconnect               Wait for QEMU again when it ends, instead of ending with it
                            (QEMU_RECONNECT; not with --dbus-fd)

Bridge options:
  --attach                  Attach to an already-running Wayland compositor instead of starting
                            Selkies' embedded streaming server
  --wayland-display NAME    Wayland socket name or absolute path (implies --attach) [wayland-0]
  --runtime-dir PATH        Directory for the Wayland socket [XDG_RUNTIME_DIR]
  --consoles N              Number of QEMU graphic consoles to attach, 1 or 2 [1]
                            (QEMU_CONSOLES)
  --audio-mode MODE         pulse, stdout, null, or off [pulse] (QEMU_AUDIO_MODE)
  --audio-sink NAME         PulseAudio playback sink [server default] (QEMU_AUDIO_SINK)
  --audio-source NAME       PulseAudio capture source [the browser's microphone, or the server's
                            default with --attach] (QEMU_AUDIO_SOURCE)
  --pulse-server SERVER     PulseAudio server [PULSE_SERVER]
  --microphone              Let the guest record, in pulse mode (QEMU_MICROPHONE)
  --no-clipboard            Keep the guest's clipboard and the page's apart (QEMU_NO_CLIPBOARD)
  --webcam-socket PATH      Selkies webcam socket [XDG_RUNTIME_DIR/selkies_webcam0.sock]
                            (QEMU_WEBCAM_SOCKET)
  --no-dmabuf               Do not offer QEMU the calls for DMA-BUFs of several planes; frames
                            without any need its display with gl=off (QEMU_DBUS_NO_DMABUF)
  --no-shm                  Disable zero-copy shared-memory scanouts (QEMU_DBUS_NO_SHARED_MAP)
  --fixed-resolution WxH    Lock Selkies manual resolution in integrated mode or --print-selkies-env
  --print-selkies-env       Print SELKIES_* env vars tailored to this VM and exit
  --env-format FORMAT       shell or dotenv for --print-selkies-env [shell]
  --debug                   Log every step, as for the server
  -h, --help                Print this help
  --version                 Print the version

In integrated mode (default), any other flags (or arguments after `--`) are forwarded to
Selkies' streaming server (run `selkies --help` for server options). Audio stdout is raw
negotiated PCM, not WAV. PulseAudio mode uses pacat and pactl from PATH. Where no sound server
answers and none of --audio-sink, --audio-source, and --pulse-server is given, integrated mode
runs one of its own; --attach starts none.
";

/// How `selkies-qemu` reaches QEMU's `org.qemu.Display1` control endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Connect to a `dbus-daemon` / `dbus-broker` message bus (for `-display dbus,addr=...`
    /// and libvirt `<graphics type='dbus'/>`) and address `destination`.
    Bus { addr: String, destination: String },
    /// Connect to QEMU's QMP Unix socket and attach via `getfd` + `add_client("@dbus-display")`
    /// (for `-display dbus,p2p=yes` without a message bus).
    Qmp { socket: PathBuf },
    /// Connect directly to a peer-to-peer D-Bus listener address.
    P2p { addr: String },
    /// Adopt an already-connected peer-to-peer Unix socket descriptor (for
    /// `virDomainOpenGraphicsFD` or launcher wrappers).
    Fd { fd: i32 },
}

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
    pub transport: Transport,
    pub wait_for_qemu: bool,
    pub reconnect: bool,
    pub wayland_display: String,
    pub runtime_dir: Option<PathBuf>,
    pub consoles: u32,
    pub audio_mode: AudioMode,
    pub audio_sink: Option<String>,
    pub audio_source: Option<String>,
    pub pulse_server: Option<String>,
    pub microphone: bool,
    pub clipboard: bool,
    pub webcam_socket: Option<PathBuf>,
    pub dmabuf: bool,
    pub shared_map: bool,
    pub fixed_resolution: Option<(u32, u32)>,
}

impl Config {
    /// Parses arguments after the executable name and environment through injectable readers.
    ///
    /// Command-line values take precedence over their corresponding environment variables.
    ///
    /// # Errors
    ///
    /// An unknown option, malformed value, missing or ambiguous transport, or invalid cross-field
    /// setting is returned with a message suitable for the command line.
    pub fn parse<I, S, F>(args: I, getenv: F) -> Result<Action, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        F: Fn(&str) -> Option<String>,
    {
        let env = |key: &str| getenv(key).map(|value| value.trim().to_owned());
        let mut dbus_addr = nonempty(env("QEMU_DBUS_ADDR"));
        let mut dbus_dest =
            nonempty(env("QEMU_DBUS_DEST")).unwrap_or_else(|| DEFAULT_DBUS_DESTINATION.to_owned());
        let mut p2p = parse_bool(env("QEMU_DBUS_P2P").as_deref().unwrap_or("false"))?;
        let mut qmp_socket = nonempty(env("QEMU_QMP_SOCKET")).map(PathBuf::from);
        let mut dbus_fd = match nonempty(env("QEMU_DBUS_FD")) {
            Some(raw) => Some(parse_fd(&raw)?),
            None => None,
        };
        let mut wait_for_qemu = parse_bool(env("QEMU_WAIT").as_deref().unwrap_or("false"))?;
        let mut reconnect = parse_bool(env("QEMU_RECONNECT").as_deref().unwrap_or("false"))?;
        let mut wayland_display =
            nonempty(env("WAYLAND_DISPLAY")).unwrap_or_else(|| "wayland-0".to_owned());
        let mut runtime_dir = nonempty(env("XDG_RUNTIME_DIR")).map(PathBuf::from);
        let mut consoles = parse_consoles(env("QEMU_CONSOLES").as_deref().unwrap_or("1"))?;
        let mut audio_mode =
            AudioMode::parse(env("QEMU_AUDIO_MODE").as_deref().unwrap_or("pulse"))?;
        let mut audio_sink = nonempty(env("QEMU_AUDIO_SINK"));
        let mut audio_source = nonempty(env("QEMU_AUDIO_SOURCE"));
        let session_pulse_server = nonempty(env("PULSE_SERVER"));
        let mut pulse_server = None;
        let mut microphone = parse_bool(env("QEMU_MICROPHONE").as_deref().unwrap_or("false"))?;
        let mut clipboard = !parse_bool(env("QEMU_NO_CLIPBOARD").as_deref().unwrap_or("false"))?;
        let mut webcam_socket = nonempty(env("QEMU_WEBCAM_SOCKET")).map(PathBuf::from);
        let mut dmabuf = !parse_bool(env("QEMU_DBUS_NO_DMABUF").as_deref().unwrap_or("false"))?;
        let mut shared_map =
            !parse_bool(env("QEMU_DBUS_NO_SHARED_MAP").as_deref().unwrap_or("false"))?;
        let mut print_selkies_env = false;
        let mut env_format = EnvFormat::Shell;
        let mut fixed_resolution: Option<(u32, u32)> = None;

        let mut args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .peekable();
        while let Some(arg) = args.next() {
            if arg == "-h" {
                return Ok(Action::Help);
            }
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
                "dbus-addr" => {
                    dbus_addr = nonempty(Some(value(name)?));
                    qmp_socket = None;
                    dbus_fd = None;
                }
                "dbus-dest" => dbus_dest = value(name)?,
                "p2p" => p2p = parse_optional_bool(inline.as_deref())?,
                "qmp" => {
                    qmp_socket = nonempty(Some(value(name)?)).map(PathBuf::from);
                    dbus_addr = None;
                    dbus_fd = None;
                }
                "dbus-fd" => {
                    dbus_fd = Some(parse_fd(&value(name)?)?);
                    dbus_addr = None;
                    qmp_socket = None;
                }
                "wait" => wait_for_qemu = parse_optional_bool(inline.as_deref())?,
                "reconnect" => reconnect = parse_optional_bool(inline.as_deref())?,
                "wayland-display" => wayland_display = value(name)?,
                "runtime-dir" => runtime_dir = Some(PathBuf::from(value(name)?)),
                "consoles" => consoles = parse_consoles(&value(name)?)?,
                "audio-mode" => audio_mode = AudioMode::parse(&value(name)?)?,
                "audio-sink" => audio_sink = nonempty(Some(value(name)?)),
                "audio-source" => audio_source = nonempty(Some(value(name)?)),
                "pulse-server" => pulse_server = nonempty(Some(value(name)?)),
                "microphone" => microphone = parse_optional_bool(inline.as_deref())?,
                "no-clipboard" => clipboard = !parse_optional_bool(inline.as_deref())?,
                "webcam-socket" => webcam_socket = nonempty(Some(value(name)?)).map(PathBuf::from),
                "no-dmabuf" => dmabuf = !parse_optional_bool(inline.as_deref())?,
                "no-shm" => shared_map = !parse_optional_bool(inline.as_deref())?,
                "print-selkies-env" => print_selkies_env = parse_optional_bool(inline.as_deref())?,
                "env-format" => env_format = EnvFormat::parse(&value(name)?)?,
                "fixed-resolution" => fixed_resolution = Some(parse_resolution(&value(name)?)?),
                _ => return Err(format!("unknown option --{name}\n{USAGE}")),
            }
        }

        // The session's own variable is no request for sound.
        if audio_mode == AudioMode::Pulse {
            pulse_server = pulse_server.or(session_pulse_server);
        }

        let transport_count = usize::from(dbus_addr.is_some())
            + usize::from(qmp_socket.is_some())
            + usize::from(dbus_fd.is_some());
        if transport_count > 1 {
            return Err("specify only one of --dbus-addr, --qmp, or --dbus-fd".to_owned());
        }
        let transport = if let Some(socket) = qmp_socket {
            Some(Transport::Qmp { socket })
        } else if let Some(fd) = dbus_fd {
            Some(Transport::Fd { fd })
        } else if let Some(addr) = dbus_addr {
            if addr.contains('\0') {
                return Err("the QEMU D-Bus address contains a NUL byte".to_owned());
            }
            if p2p {
                Some(Transport::P2p { addr })
            } else {
                let destination = dbus_dest.trim().to_owned();
                if destination.is_empty() || destination.contains('\0') {
                    return Err("the D-Bus destination must not be empty or contain NUL".to_owned());
                }
                Some(Transport::Bus { addr, destination })
            }
        } else {
            None
        };

        if print_selkies_env {
            if audio_mode != AudioMode::Pulse && pulse_server.is_some() {
                return Err("--pulse-server requires --audio-mode pulse".to_owned());
            }
            if audio_mode == AudioMode::Off && microphone {
                return Err("--microphone cannot be combined with --audio-mode off".to_owned());
            }
            return Ok(Action::PrintSelkiesEnv(Box::new(ProfileRequest {
                transport,
                wait_for_qemu,
                consoles,
                audio_mode,
                microphone,
                pulse_server,
                clipboard,
                fixed_resolution,
                format: env_format,
            })));
        }

        let Some(transport) = transport else {
            return Err(
                "one of --dbus-addr (QEMU_DBUS_ADDR), --qmp (QEMU_QMP_SOCKET), or --dbus-fd (QEMU_DBUS_FD) is required"
                    .to_owned(),
            );
        };

        let mut config = Self {
            transport,
            wait_for_qemu,
            reconnect,
            wayland_display,
            runtime_dir,
            consoles,
            audio_mode,
            audio_sink,
            audio_source,
            pulse_server,
            microphone,
            clipboard,
            webcam_socket,
            dmabuf,
            shared_map,
            fixed_resolution,
        };
        config.validate()?;
        Ok(Action::Run(Box::new(config)))
    }

    fn validate(&mut self) -> Result<(), String> {
        self.wayland_display = self.wayland_display.trim().to_owned();
        if self.wayland_display.is_empty() || self.wayland_display.contains('\0') {
            return Err("the Wayland display name must not be empty or contain NUL".to_owned());
        }
        if self.reconnect && matches!(self.transport, Transport::Fd { .. }) {
            return Err("--reconnect needs --qmp or --dbus-addr: a descriptor from --dbus-fd ends with QEMU".to_owned());
        }
        if self.audio_mode != AudioMode::Pulse && self.pulse_server.is_some() {
            return Err("--pulse-server requires --audio-mode pulse".to_owned());
        }
        if self.audio_mode == AudioMode::Off && self.microphone {
            return Err("--microphone cannot be combined with --audio-mode off".to_owned());
        }
        if !self.dmabuf && !self.shared_map {
            log::warn!(target: "qemu", "both zero-copy scanout paths are disabled; using inline frames");
        }
        Ok(())
    }

    /// Builds a capability probe request corresponding to this bridge configuration.
    ///
    /// Inherited connected socket descriptors (`Transport::Fd`) are single-use and cannot be
    /// consumed twice, so they fall back to a static profile without opening the descriptor early.
    pub fn profile_request(&self) -> ProfileRequest {
        let transport = match &self.transport {
            Transport::Fd { .. } => None,
            other => Some(other.clone()),
        };
        ProfileRequest {
            transport,
            wait_for_qemu: self.wait_for_qemu,
            consoles: self.consoles,
            audio_mode: self.audio_mode,
            microphone: self.microphone,
            pulse_server: self.pulse_server.clone(),
            clipboard: self.clipboard,
            fixed_resolution: self.fixed_resolution,
            format: EnvFormat::Dotenv,
        }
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

    /// The webcam socket: the one configured, or where a Selkies server puts its own.
    pub fn webcam_socket_path(&self) -> Option<PathBuf> {
        let default = || Some(self.runtime_dir.as_ref()?.join("selkies_webcam0.sock"));
        self.webcam_socket.clone().or_else(default)
    }
}

/// The action requested from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Run(Box<Config>),
    PrintSelkiesEnv(Box<ProfileRequest>),
    Help,
    Version,
}

fn parse_resolution(raw: &str) -> Result<(u32, u32), String> {
    let trimmed = raw.trim();
    let Some((w, h)) = trimmed.split_once(['x', 'X']) else {
        return Err(format!("fixed resolution {raw:?} must be WIDTHxHEIGHT"));
    };
    let width = w
        .parse::<u32>()
        .map_err(|_| format!("fixed resolution width {w:?} is invalid"))?;
    let height = h
        .parse::<u32>()
        .map_err(|_| format!("fixed resolution height {h:?} is invalid"))?;
    if !(64..=16_384).contains(&width) || !(64..=16_384).contains(&height) {
        return Err(format!(
            "fixed resolution {width}x{height} must be within 64..=16384"
        ));
    }
    Ok((width, height))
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

fn parse_fd(raw: &str) -> Result<i32, String> {
    match raw.trim().parse::<i32>() {
        Ok(fd) if fd >= 3 => Ok(fd),
        _ => Err(format!("D-Bus descriptor {raw:?} must be an integer >= 3")),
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
                "--no-clipboard",
            ],
            env,
        )
        .unwrap();
        let Action::Run(config) = action else {
            panic!("expected runnable configuration");
        };
        assert_eq!(
            config.transport,
            Transport::Bus {
                addr: "unix:path=/from-cli".to_owned(),
                destination: DEFAULT_DBUS_DESTINATION.to_owned(),
            }
        );
        assert_eq!(config.consoles, 2);
        assert!(!config.dmabuf);
        assert!(config.shared_map);
        assert!(!config.clipboard);
        assert!(config.microphone);
        assert_eq!(config.audio_mode, AudioMode::Null);
        assert_eq!(
            config.wayland_socket_path().unwrap(),
            PathBuf::from("/runtime/wayland-1")
        );
    }

    #[test]
    fn qmp_p2p_and_fd_transports_are_distinct() {
        let none = |_: &str| None::<String>;
        let Action::Run(qmp) = Config::parse(["--qmp", "/run/qmp.sock", "--wait"], none).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(
            qmp.transport,
            Transport::Qmp {
                socket: PathBuf::from("/run/qmp.sock")
            }
        );
        assert!(qmp.wait_for_qemu);

        let Action::Run(p2p) =
            Config::parse(["--dbus-addr", "unix:path=/p2p.sock", "--p2p"], none).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(
            p2p.transport,
            Transport::P2p {
                addr: "unix:path=/p2p.sock".to_owned()
            }
        );

        let Action::Run(fd) = Config::parse(["--dbus-fd", "7"], none).unwrap() else {
            unreachable!()
        };
        assert_eq!(fd.transport, Transport::Fd { fd: 7 });
    }

    #[test]
    fn a_session_with_a_sound_server_can_go_without_sound() {
        let parse = |args: &[&str]| {
            let session = |key: &str| (key == "PULSE_SERVER").then(|| "unix:/run/pulse".to_owned());
            Config::parse(["--qmp", "/run/qmp.sock"].iter().chain(args), session)
        };
        let server = |args: &[&str]| match parse(args) {
            Ok(Action::Run(config)) => config.pulse_server,
            other => panic!("{other:?}"),
        };
        assert_eq!(server(&["--audio-mode", "off"]), None);
        assert_eq!(server(&[]).as_deref(), Some("unix:/run/pulse"));
        assert_eq!(
            server(&["--pulse-server", "tcp:x"]).as_deref(),
            Some("tcp:x")
        );
        assert!(parse(&["--audio-mode", "off", "--pulse-server", "tcp:x"]).is_err());
    }

    #[test]
    fn reconnecting_needs_a_transport_that_can_be_opened_again() {
        let parse = |args: &[&str]| Config::parse(args, |_| None);
        let Ok(Action::Run(config)) = parse(&["--qmp", "/run/qmp.sock", "--reconnect"]) else {
            panic!("expected Action::Run");
        };
        assert!(config.reconnect && !config.wait_for_qemu);
        assert!(parse(&["--dbus-fd", "3", "--reconnect"]).is_err());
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
        assert!(Config::parse(["--dbus-fd", "2"], none).is_err());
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
        assert!(
            Config::parse(
                [
                    "--dbus-addr",
                    "unix:path=/qemu",
                    "--fixed-resolution",
                    "10x10",
                ],
                none,
            )
            .is_err()
        );
        let Action::Run(fixed) = Config::parse(
            [
                "--dbus-addr",
                "unix:path=/qemu",
                "--fixed-resolution",
                "1920x1080",
            ],
            none,
        )
        .unwrap() else {
            unreachable!()
        };
        assert_eq!(fixed.fixed_resolution, Some((1920, 1080)));
        assert_eq!(fixed.profile_request().fixed_resolution, Some((1920, 1080)));
        assert!(Config::parse(["--dbus-addr", "unix:path=/qemu"], none).is_ok());
        assert_eq!(Config::parse(["-h"], none).unwrap(), Action::Help);
    }

    #[test]
    fn print_selkies_env_parses_static_and_probed_options() {
        let none = |_: &str| None::<String>;
        let Action::PrintSelkiesEnv(req) = Config::parse(
            [
                "--print-selkies-env",
                "--env-format",
                "dotenv",
                "--fixed-resolution",
                "1920x1080",
                "--consoles",
                "2",
                "--audio-mode",
                "off",
                "--no-clipboard",
            ],
            none,
        )
        .unwrap() else {
            panic!("expected PrintSelkiesEnv action");
        };
        assert_eq!(req.transport, None);
        assert_eq!(req.consoles, 2);
        assert_eq!(req.audio_mode, AudioMode::Off);
        assert!(!req.clipboard);
        assert_eq!(req.fixed_resolution, Some((1920, 1080)));
        assert_eq!(req.format, EnvFormat::Dotenv);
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
