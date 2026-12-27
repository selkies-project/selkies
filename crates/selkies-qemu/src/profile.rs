// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QEMU capability detection and Selkies server environment profile generation.
//!
//! Container-desktop features that cannot reach inside a virtual machine (gamepads, MIDI devices,
//! webcam, host file transfers, portal file dialogs, `proot-apps`, container printing, host DPI/CSS
//! scaling, and window-manager color schemes) are disabled and hidden from the Selkies dashboard
//! by default. Optional VM capabilities (second monitor, audio playback, microphone capture, the
//! clipboard, and uploads to a guest whose agent the bridge speaks to) are enabled only when
//! configured and, in live probe mode, detected on the target QEMU instance and session audio
//! server.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use log::{info, warn};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::timeout;

use crate::config::{AudioMode, Transport};
use crate::dbus;
use crate::qmp::VdagentStatus;

const PULSE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Output format for `--print-selkies-env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnvFormat {
    /// POSIX shell `export KEY='VALUE'` assignments suitable for `eval`.
    #[default]
    Shell,
    /// Plain `KEY=VALUE` lines suitable for systemd `EnvironmentFile` or Docker `--env-file`.
    Dotenv,
}

impl EnvFormat {
    /// Parses `shell` or `dotenv`.
    ///
    /// # Errors
    ///
    /// Returns an error for any other value.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shell" | "sh" => Ok(Self::Shell),
            "dotenv" | "env" => Ok(Self::Dotenv),
            _ => Err(format!("env format {raw:?} must be shell or dotenv")),
        }
    }
}

/// Inputs used to compute a QEMU-tailored Selkies environment profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRequest {
    pub transport: Option<Transport>,
    pub wait_for_qemu: bool,
    pub consoles: u32,
    pub audio_mode: AudioMode,
    pub microphone: bool,
    pub pulse_server: Option<String>,
    pub clipboard: bool,
    pub fixed_resolution: Option<(u32, u32)>,
    pub format: EnvFormat,
}

/// Effective VM capabilities translated into `SELKIES_*` server settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedCapabilities {
    pub graphic_consoles: u32,
    pub audio_out: bool,
    pub audio_in: bool,
    /// Why the sound a virtual machine has is not played, though it was asked for.
    pub mute: Option<&'static str>,
    /// The render node of the GPU that QEMU draws on, for the compositor to take its pictures.
    pub render_node: Option<PathBuf>,
    pub clipboard: bool,
    pub webcam: bool,
    /// Whether the bridge is the peer of the guest's agent, for pictures and files.
    pub agent: bool,
    /// The folder uploads wait in for the guest's agent, where they can be handed to it.
    pub uploads: Option<String>,
    /// Whether QEMU's own controls are in reach (`--qmp`).
    pub qmp: bool,
    pub fixed_resolution: Option<(u32, u32)>,
}

/// Resolves VM capabilities, probing a live QEMU peer when a transport is supplied and falling
/// back to static configuration otherwise.
///
/// # Errors
///
/// Returns an error if a live QEMU transport was provided and could not be queried.
pub async fn resolve_capabilities(
    request: &ProfileRequest,
    shutdown: watch::Receiver<bool>,
) -> Result<DetectedCapabilities, String> {
    let Some(transport) = request.transport.as_ref() else {
        let audio_out = request.audio_mode == AudioMode::Pulse;
        return Ok(DetectedCapabilities {
            graphic_consoles: request.consoles,
            audio_out,
            audio_in: audio_out && request.microphone,
            mute: None,
            render_node: None,
            clipboard: request.clipboard,
            webcam: false,
            agent: false,
            uploads: None,
            qmp: false,
            fixed_resolution: request.fixed_resolution,
        });
    };

    let probe = dbus::probe(transport, request.wait_for_qemu, request.consoles, shutdown).await?;

    let sounds = request.audio_mode == AudioMode::Pulse && probe.has_audio;
    let mute = if sounds {
        missing_for_sound(request.pulse_server.as_deref()).await
    } else {
        None
    };
    let audio_out = sounds && mute.is_none();
    let audio_in = audio_out && request.microphone;

    let clipboard = if probe.has_agent {
        request.clipboard
    } else if !request.clipboard || !probe.has_clipboard_interface {
        false
    } else {
        match probe.vdagent {
            Some(VdagentStatus::Absent) => {
                info!(
                    target: "clipboard",
                    "no qemu-vdagent chardev detected on QEMU; hiding clipboard in generated Selkies env"
                );
                false
            }
            Some(VdagentStatus::Present {
                frontend_open: false,
            }) => {
                warn!(
                    target: "clipboard",
                    "qemu-vdagent chardev is present but guest spice-vdagent is not connected; pass --no-clipboard if this guest runs no vdagent"
                );
                true
            }
            Some(VdagentStatus::Present {
                frontend_open: true,
            })
            | None => true,
        }
    };

    info!(
        target: "qemu",
        "probed VM {:?}: graphic_consoles={}, audio_out={}, audio_in={}, clipboard={}, webcam={}, agent={}",
        probe.vm.name,
        probe.graphic_consoles,
        audio_out,
        audio_in,
        clipboard,
        probe.has_webcam,
        probe.has_agent
    );

    Ok(DetectedCapabilities {
        graphic_consoles: probe.graphic_consoles,
        audio_out,
        audio_in,
        mute,
        render_node: probe.render_node,
        clipboard,
        webcam: probe.has_webcam,
        agent: probe.has_agent,
        uploads: None,
        qmp: matches!(transport, Transport::Qmp { .. }),
        fixed_resolution: request.fixed_resolution,
    })
}

/// What the guest's sound lacks to be played: `pactl`, which comes with `pacat`, or a PulseAudio or
/// PipeWire-Pulse server that answers it within a short bound.
pub async fn missing_for_sound(pulse_server: Option<&str>) -> Option<&'static str> {
    let mut command = Command::new("pactl");
    command
        .arg("info")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(server) = pulse_server {
        command.env("PULSE_SERVER", server);
    }
    match timeout(PULSE_PROBE_TIMEOUT, command.status()).await {
        Ok(Ok(status)) if status.success() => None,
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound => {
            Some("pactl and pacat are not installed (Debian has them in pulseaudio-utils)")
        }
        _ => Some("no PulseAudio or PipeWire-Pulse server answers"),
    }
}

/// Produces the exact `(KEY, VALUE)` pairs for running `selkies --wayland` in front of a QEMU VM.
pub fn selkies_env_pairs(caps: &DetectedCapabilities) -> Vec<(&'static str, String)> {
    let mut pairs: Vec<(&'static str, String)> = vec![
        // Container-only capabilities unreachable from inside a VM.
        ("SELKIES_GAMEPAD_ENABLED", "false|locked".to_owned()),
        ("SELKIES_UI_SIDEBAR_SHOW_GAMEPADS", "false".to_owned()),
        ("SELKIES_ENABLE_PLAYER2", "false".to_owned()),
        ("SELKIES_ENABLE_PLAYER3", "false".to_owned()),
        ("SELKIES_ENABLE_PLAYER4", "false".to_owned()),
        ("SELKIES_MIDI_ENABLED", "false|locked".to_owned()),
        ("SELKIES_FILE_DIALOGS", "false".to_owned()),
        ("SELKIES_UI_SIDEBAR_SHOW_APPS", "false".to_owned()),
        ("SELKIES_PRINTING_ENABLED", "false".to_owned()),
        // Host desktop scaling and WM theme settings do not apply inside a guest OS.
        ("SELKIES_USE_CSS_SCALING", "false|locked".to_owned()),
        ("SELKIES_COLOR_SCHEME", "off".to_owned()),
        // The guest gets keys, not characters.
        ("SELKIES_PHYSICAL_KEYS", "true".to_owned()),
        // So the browser's input method stays out of the way of the guest's: what it composes
        // has no key, and the backspaces it corrects itself with do.
        ("SELKIES_KEYBOARD_KEYS_ONLY", "true|locked".to_owned()),
        // The virtual machine is the session: a desktop of the same user is not part of it.
        ("SELKIES_APP_WAYLAND_DISPLAY", "none".to_owned()),
        ("SELKIES_MEDIA_PLAYER", "false".to_owned()),
        // Multi-monitor toggle matches attached QEMU graphic heads.
        (
            "SELKIES_SECOND_SCREEN",
            if caps.graphic_consoles >= 2 {
                "true".to_owned()
            } else {
                "false|locked".to_owned()
            },
        ),
    ];

    // The guest's agent takes files and has no way to give any.
    pairs.push((
        "SELKIES_UI_SIDEBAR_SHOW_FILES",
        caps.uploads.is_some().to_string(),
    ));
    match &caps.uploads {
        Some(folder) => {
            pairs.push(("SELKIES_FILE_TRANSFERS", "upload".to_owned()));
            pairs.push(("SELKIES_FILE_MANAGER_PATH", folder.clone()));
        }
        None => pairs.push(("SELKIES_FILE_TRANSFERS", "none".to_owned())),
    }

    if caps.audio_out {
        pairs.push(("SELKIES_AUDIO_ENABLED", "true".to_owned()));
        pairs.push(("SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS", "true".to_owned()));
    } else {
        pairs.push(("SELKIES_AUDIO_ENABLED", "false|locked".to_owned()));
        pairs.push(("SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS", "false".to_owned()));
    }
    pairs.push((
        "SELKIES_MICROPHONE_ENABLED",
        if caps.audio_in {
            "true".to_owned()
        } else {
            "false|locked".to_owned()
        },
    ));

    if caps.clipboard {
        pairs.push(("SELKIES_ENABLE_CLIPBOARD", "true".to_owned()));
        pairs.push(("SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD", "true".to_owned()));
    } else {
        pairs.push(("SELKIES_ENABLE_CLIPBOARD", "false".to_owned()));
        pairs.push(("SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD", "false".to_owned()));
    }
    // The guest's programs get the text as it was copied, and those of Windows need its CRLF.
    pairs.push(("SELKIES_CLIPBOARD_CRLF", "true".to_owned()));
    // QEMU's own clipboard carries text alone.
    let pictures = if caps.agent && caps.clipboard {
        "true"
    } else {
        "false|locked"
    };
    pairs.push(("SELKIES_ENABLE_BINARY_CLIPBOARD", pictures.to_owned()));

    // The camera takes JPEG pictures alone, and every size is fitted to the one it has.
    if caps.webcam {
        pairs.push(("SELKIES_WEBCAM_ENABLED", "true".to_owned()));
        pairs.push(("SELKIES_WEBCAM_PIXEL_FORMAT", "MJPEG".to_owned()));
    } else {
        pairs.push(("SELKIES_WEBCAM_ENABLED", "false|locked".to_owned()));
    }
    pairs.push(("SELKIES_UI_SIDEBAR_SHOW_WEBCAM", caps.webcam.to_string()));

    pairs.push(("SELKIES_VM_CONTROLS", caps.qmp.to_string()));

    if let Some(node) = caps.render_node.as_ref().and_then(|node| node.to_str()) {
        // The encoder follows the compositor to a GPU only where that one picked it by itself.
        pairs.push(("SELKIES_RENDER_DRI", node.to_owned()));
        pairs.push(("SELKIES_ENCODE_DRI", node.to_owned()));
    }
    if let Some((width, height)) = caps.fixed_resolution {
        pairs.push(("SELKIES_MANUAL_RESOLUTION", "true|locked".to_owned()));
        pairs.push(("SELKIES_MANUAL_WIDTH", width.to_string()));
        pairs.push(("SELKIES_MANUAL_HEIGHT", height.to_string()));
    }

    pairs
}

/// Formats the generated `SELKIES_*` environment variables in `format`.
pub fn render_selkies_env(caps: &DetectedCapabilities, format: EnvFormat) -> String {
    let mut output = String::new();
    // A server in a process of its own cannot pass on the machine's buttons or an upload, nor tell
    // the bridge the client's DPI: it would scale its own screen by it.
    let caps = DetectedCapabilities {
        qmp: false,
        uploads: None,
        ..caps.clone()
    };
    let mut pairs = selkies_env_pairs(&caps);
    pairs.push(("SELKIES_SCALING_DPI", "96".to_owned()));
    for (key, value) in pairs {
        match format {
            EnvFormat::Shell => {
                let _ = writeln!(output, "export {key}='{value}'");
            }
            EnvFormat::Dotenv => {
                let _ = writeln!(output, "{key}={value}");
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sound_without_a_server_says_what_it_lacks() {
        let missing = missing_for_sound(Some("unix:/nonexistent/pulse")).await;
        assert!(missing.is_some());
    }

    #[test]
    fn minimal_vm_profile_prunes_all_nonfunctional_controls() {
        let caps = DetectedCapabilities {
            graphic_consoles: 1,
            audio_out: false,
            audio_in: false,
            mute: None,
            render_node: None,
            clipboard: false,
            webcam: false,
            agent: false,
            uploads: None,
            qmp: false,
            fixed_resolution: None,
        };
        let rendered = render_selkies_env(&caps, EnvFormat::Dotenv);
        for expected in [
            "SELKIES_GAMEPAD_ENABLED=false|locked",
            "SELKIES_UI_SIDEBAR_SHOW_GAMEPADS=false",
            "SELKIES_MIDI_ENABLED=false|locked",
            "SELKIES_WEBCAM_ENABLED=false|locked",
            "SELKIES_UI_SIDEBAR_SHOW_WEBCAM=false",
            "SELKIES_FILE_TRANSFERS=none",
            "SELKIES_UI_SIDEBAR_SHOW_FILES=false",
            "SELKIES_UI_SIDEBAR_SHOW_APPS=false",
            "SELKIES_PRINTING_ENABLED=false",
            "SELKIES_SCALING_DPI=96",
            "SELKIES_USE_CSS_SCALING=false|locked",
            "SELKIES_COLOR_SCHEME=off",
            "SELKIES_PHYSICAL_KEYS=true",
            "SELKIES_KEYBOARD_KEYS_ONLY=true|locked",
            "SELKIES_APP_WAYLAND_DISPLAY=none",
            "SELKIES_MEDIA_PLAYER=false",
            "SELKIES_SECOND_SCREEN=false|locked",
            "SELKIES_AUDIO_ENABLED=false|locked",
            "SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS=false",
            "SELKIES_MICROPHONE_ENABLED=false|locked",
            "SELKIES_ENABLE_CLIPBOARD=false",
            "SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD=false",
            "SELKIES_CLIPBOARD_CRLF=true",
            "SELKIES_ENABLE_BINARY_CLIPBOARD=false|locked",
        ] {
            assert!(
                rendered.lines().any(|line| line == expected),
                "missing {expected} in:\n{rendered}"
            );
        }
        assert!(!rendered.contains("SELKIES_MANUAL_RESOLUTION"));

        // The machine's buttons are pressed through a server in the bridge's own process alone.
        let caps = DetectedCapabilities { qmp: true, ..caps };
        let offered = ("SELKIES_VM_CONTROLS", "true".to_owned());
        assert!(selkies_env_pairs(&caps).contains(&offered));
        let printed = render_selkies_env(&caps, EnvFormat::Dotenv);
        assert!(printed.contains("SELKIES_VM_CONTROLS=false\n"));
    }

    #[test]
    fn full_vm_profile_enables_detected_audio_clipboard_dual_head_and_fixed_res() {
        let caps = DetectedCapabilities {
            graphic_consoles: 2,
            audio_out: true,
            audio_in: true,
            mute: None,
            render_node: None,
            clipboard: true,
            webcam: true,
            agent: true,
            uploads: Some("/uploads".to_owned()),
            qmp: false,
            fixed_resolution: Some((1920, 1080)),
        };
        let rendered = render_selkies_env(&caps, EnvFormat::Shell);
        for expected in [
            "export SELKIES_SECOND_SCREEN='true'",
            "export SELKIES_AUDIO_ENABLED='true'",
            "export SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS='true'",
            "export SELKIES_MICROPHONE_ENABLED='true'",
            "export SELKIES_ENABLE_CLIPBOARD='true'",
            "export SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD='true'",
            "export SELKIES_ENABLE_BINARY_CLIPBOARD='true'",
            "export SELKIES_FILE_TRANSFERS='none'",
            "export SELKIES_UI_SIDEBAR_SHOW_FILES='false'",
            "export SELKIES_WEBCAM_ENABLED='true'",
            "export SELKIES_WEBCAM_PIXEL_FORMAT='MJPEG'",
            "export SELKIES_UI_SIDEBAR_SHOW_WEBCAM='true'",
            "export SELKIES_MANUAL_RESOLUTION='true|locked'",
            "export SELKIES_MANUAL_WIDTH='1920'",
            "export SELKIES_MANUAL_HEIGHT='1080'",
        ] {
            assert!(
                rendered.lines().any(|line| line == expected),
                "missing {expected} in:\n{rendered}"
            );
        }

        // In one process with the bridge, the server hands the uploads over.
        let pairs = selkies_env_pairs(&caps);
        for (key, value) in [
            ("SELKIES_FILE_TRANSFERS", "upload"),
            ("SELKIES_FILE_MANAGER_PATH", "/uploads"),
            ("SELKIES_UI_SIDEBAR_SHOW_FILES", "true"),
        ] {
            assert!(pairs.contains(&(key, value.to_owned())), "{key}");
        }
        // Without a clipboard there are no pictures either.
        let caps = DetectedCapabilities {
            clipboard: false,
            ..caps
        };
        let rendered = render_selkies_env(&caps, EnvFormat::Dotenv);
        assert!(rendered.contains("SELKIES_ENABLE_BINARY_CLIPBOARD=false|locked\n"));
    }
}
