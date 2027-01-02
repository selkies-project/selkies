/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Every setting the server takes, as one declarative table.
//!
//! The definition of record: a setting is added or changed here, its typed accessor on
//! `Settings` at the end beside it, and `cargo xtask settings-doc` renders
//! `docs/settings.md` from this table. Each entry names a setting, its type, the default as the
//! text an operator would type, its bounds and menu, the environment variables it also reads,
//! and whether it is a secret or kept from the client payload.

use super::{BoolSetting, Kind, Num, SettingDef, Settings, Value};

/// The setting definitions, in the order `selkies --help` lists them.
pub static DEFINITIONS: &[SettingDef] = &[
    SettingDef {
        name: "addr",
        kind: Kind::Str,
        default: "localhost",
        help: "Address the streaming service listens on: a host name or IP address, or a comma-separated list of them, bound on every address each resolves to. The default binds the loopback addresses only (127.0.0.1,::1); to accept connections on every interface pass --public instead, never both.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "public",
        kind: Kind::Bool,
        default: "False",
        help: "Accept connections on every interface, IPv4 and IPv6 (0.0.0.0,::), instead of the loopback addresses only; the bare flag turns it on. Given together with --addr, the server refuses to start.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "port",
        kind: Kind::Int,
        default: "8080",
        help: "TCP port of the streaming service, HTTP or, under --enable-https, HTTPS. Left unset, 8080 is served only when neither --unix-socket nor --https-port is set; set, it is served beside them.",
        env_vars: &["CUSTOM_WS_PORT"],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "unix_socket",
        kind: Kind::Str,
        default: "",
        help: "Unix socket path to start the streaming service on. With --port left unset the socket takes the place of the TCP port; --port and --https-port, when set, are served beside it. Not on Windows, where the server then refuses to start.",
        env_vars: &["SELKIES_UNIX_SOCKET"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "web_root",
        kind: Kind::Str,
        default: "",
        help: "Directory holding a web client, with its index.html, to serve in place of the one compiled into Selkies",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "audio_enabled",
        kind: Kind::Bool,
        default: "True",
        help: "Enable server-to-client audio streaming. Disabling this will also disable microphone support.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "microphone_enabled",
        kind: Kind::Bool,
        default: "False",
        help: "Forward the client's microphone to the session. Off by default, which leaves it to the user to turn it on in the dashboard; false|locked refuses it. Needs audio_enabled.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "gamepad_enabled",
        kind: Kind::Bool,
        default: "True",
        help: "Enable gamepad support.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_enabled",
        kind: Kind::Bool,
        default: "False",
        help: "Forward the client's webcam to the session, whose applications see it as a camera: a V4L2 device and a PipeWire node on Linux, a camera of Windows 11's own there. Off by default, which leaves it to the user to turn it on in the dashboard; false|locked refuses it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "midi_enabled",
        kind: Kind::Bool,
        default: "False",
        help: "Play the MIDI devices of the client's machine in the session. Each becomes a PipeWire MIDI source, \"Selkies MIDI <device>\", which applications reach through PipeWire's JACK interface and patchbays, and an ALSA sequencer port of the same name where the session can open /dev/snd/seq. The browser asks its user first; Safari has no Web MIDI and is not offered the switch, and a Windows host has nowhere to publish them yet, so there it turns itself off again. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_on_start",
        kind: Kind::Bool,
        default: "True",
        help: "Start a session with the display's video stream on. Off, nothing is captured for the primary display until the client turns video on with the side menu toggle; a shared viewer and a second display page always start their stream.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_on_start",
        kind: Kind::Bool,
        default: "True",
        help: "Start a session with server-to-client audio on. Off, the audio capture stays stopped until the client turns audio on with the side menu toggle; on WebRTC the audio track is negotiated but carries nothing until then. Unlike audio_enabled=false, nothing is torn down and the microphone keeps working.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "microphone_on_start",
        kind: Kind::Str,
        default: "false",
        help: "Microphone uplink policy: \"true\" asks the browser for the device as soon as the session connects, \"false\" waits for the side menu toggle, and \"demand\" asks only while an application in the session records from the virtual source, released ten seconds after the last one stops (an application that records in the background and mutes in software keeps it asked for). A microphone_enabled locked off leaves it off either way.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_on_start",
        kind: Kind::Str,
        default: "false",
        help: "Webcam uplink policy: \"true\" asks the browser for the camera as soon as the session connects, \"false\" waits for the side menu toggle, and \"demand\" asks only while an application in the session holds the virtual device open, released two seconds after the last one closes it; the device then exists before any uplink, so a webcam_pixel_format of \"auto\" resolves to I420. A webcam_enabled locked off leaves it off either way.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "gamepad_on_start",
        kind: Kind::Bool,
        default: "True",
        help: "Start a session with gamepad input on. Off, connected gamepads are not polled until the client turns them on with the side menu toggle; a choice made there is remembered by the browser and takes precedence on its later visits.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_clipboard",
        kind: Kind::Str,
        default: "true",
        help: "Clipboard policy in every streaming mode: \"true\" (both directions), \"in\" (client-to-server only), \"out\" (server-to-client only), \"false\" (disabled). \"out\" is what stops the page reading the local clipboard at all, which is the read Firefox and Safari raise their paste prompt for, and nothing a page sends reaches the session, not from the dashboard's clipboard box either.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "command_enabled",
        kind: Kind::Bool,
        default: "False",
        help: "Let the pages that control the session run commands in it: what the apps panel installs and starts, and the commands of Pelorus and of agents. Off by default for security; the desktop image turns it on.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "apps_repo_folder",
        kind: Kind::Str,
        default: "",
        help: "Directory of a proot-apps local repository (the folder `proot-apps localrepo` fills), mounted into the session read-only. When set, the apps panel lists that folder's catalog (its metadata/metadata.yml and metadata/img, else the applications the folder holds) instead of the remote one, and the runner installs and updates from it; the server passes it to the runner as PA_REPO_FOLDER, the variable proot-apps itself reads, which is also the fallback for this setting. Empty uses the remote repository.",
        env_vars: &["PA_REPO_FOLDER"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "apps_catalog",
        kind: Kind::Str,
        default: "https://raw.githubusercontent.com/linuxserver/proot-apps/master/metadata/metadata.yml",
        help: "The proot-apps catalog the apps panel lists and Pelorus searches, a metadata.yml in the format of the proot-apps repository's own, with its icons in the img directory beside it: an https URL, which the page and the server read from there (an http one only where the page is served over http too, since a browser refuses it on an https page), or the path of a file on the server (a file:// URL as well), which the server serves to the page under /api/apps/. The default is the linuxserver proot-apps catalog. A local repository (--apps-repo-folder) takes precedence, since the runner then installs only what that folder holds. The native client reads one from another host over https on the internet alone; name a file, which the server serves itself, for a catalog of your own network.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "webrtc_pacer",
        kind: Kind::Bool,
        default: "True",
        help: "Send WebRTC packets evenly instead of a whole frame at once: sound first, then input and other small messages, then the picture, which a large clipboard or a still screen's tiles do not hold up for long either. On a link too narrow, old video is dropped here instead of arriving late. On by default; only the webrtc mode has it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "file_transfers",
        kind: Kind::List,
        default: "upload,download",
        help: "Allowed file transfer directions (comma-separated: \"upload,download\"). Set to \"\" or \"none\" to disable.",
        env_vars: &[],
        allowed: &["upload", "download"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "file_dialogs",
        kind: Kind::Bool,
        default: "False",
        help: "Answer the session's file open and save dialogs from the browser: applications that open and save files through the desktop portal (Chromium and Firefox by default; GTK and KDE applications where told to, as the usage guide lists) ask the controlling page, which uploads the files picked on the client into a private folder for an open and hands a saved file to the browser, into the file picked in its save dialog where it has one, else as a download. Opening takes the upload direction of file_transfers and saving the download direction; a dialog nobody can answer is cancelled. Chromium routes downloads through these dialogs only where it asks where to save each file (its PromptForDownloadLocation policy).",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "printing_enabled",
        kind: Kind::Bool,
        default: "True",
        help: "Hand the documents printed in the session to the browser: a job printed to the session's print queue lands in the print spool as a PDF, and the page opens it in the browser's print dialog. Off refuses the documents and shows no printer section.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "print_spool_path",
        kind: Kind::Str,
        default: "",
        help: "Directory the session's print queue writes finished jobs into as PDFs, watched for documents to hand to the browser and created at startup when missing; a document is removed once a page has taken it. Empty (default) uses selkies/print under $XDG_STATE_HOME, or under ~/.local/state when that is unset; on Windows, %LOCALAPPDATA%\\Selkies\\print, the only folder the printer made by selkies printer install writes into.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "print_queue_name",
        kind: Kind::Str,
        default: "Selkies",
        help: "Name of the session's CUPS print queue and its description shown in application print dialogs. Runs of spaces or hyphens become single hyphens in the CUPS queue identifier (with leading and trailing hyphens trimmed) while the description keeps them; control characters and characters outside ASCII letters, digits, hyphens, and underscores are left out of the identifier, and a value that leaves no valid identifier falls back to Selkies. No effect on Windows, where the printer is called Selkies.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "file_transfer_limit_mbps",
        kind: Kind::Float,
        default: "0.0",
        help: "Static file-transfer throttle in Mbit/s, one allowance shared by all downloads and uploads, for links whose rate the operator knows. 0 disables. The congestion-control pacing protects the video stream without it, in both directions and end to end through a reverse proxy; the cap is for holding transfers to a fixed share regardless.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audit_webhook_url",
        kind: Kind::Str,
        default: "",
        help: "URL that receives one JSON POST per clipboard transfer, file upload, file download, printed document handed over, page that connects or leaves, recording, screenshot, camera or microphone asked for on demand, and agent let in, revoked, or calling a tool, carrying metadata only (the event, an RFC 3339 timestamp, byte size, MIME type, or file name) and never the content. Events are delivered in order over one keep-alive connection; a collector that is slow or down loses what overflows the queue rather than stalling the session, and is sent an audit.dropped event with the count once the queue drains. Empty (default) sends nothing.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "audit_webhook_token",
        kind: Kind::Str,
        default: "",
        help: "Bearer token sent in the Authorization header of every audit POST. Empty sends no header.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "audit_webhook_timeout",
        kind: Kind::Float,
        default: "2.0",
        help: "Seconds one audit POST may take before it counts as failed and the next event is sent.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.1),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "framerate",
        kind: Kind::Range,
        default: "8-240",
        help: "Framerate: allowed range (e.g., \"8-240\"), initial value (e.g., \"60\"), or both (\"60,8-240\"); \"60-60\" locks.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(60.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_crf",
        kind: Kind::Range,
        default: "5-50",
        help: "Video CRF (constant quality): allowed range (e.g., \"5-50\"), initial value (e.g., \"25\"), or both (\"25,5-50\"); \"25-25\" locks. With congestion_control on, the encoders that take a cap (x264, VP8, VP9, SVT-AV1, NVENC) code at the CRF under a peak of what the path carries, the CRF picking the picture wherever the path carries it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(25.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_bitrate",
        kind: Kind::Range,
        default: "100-1000000",
        help: "Video bitrate aka CBR, in kilobits per second (kbps): allowed range (e.g., \"100-1000000\"), initial value (e.g., \"8000\" for 8 Mbps, \"250\" for 250 kbps), or both (\"8000,100-1000000\"); \"8000-8000\" locks. In CRF mode the chosen value goes unused but by the encoders without a CRF (V4L2 M2M, Tegra, and some of Media Foundation's), and with congestion_control on the range bounds the peak a capped CRF is steered to: its high end is the most, its low end the least.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(8000.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "rate_control_mode",
        kind: Kind::Enum,
        default: "cbr",
        help: "Rate control mode for the video encoders in every streaming mode (cbr = constant bitrate, crf = constant quality/QP). Honored by every video encoder when enable_rate_control is true (the default), except the two that run at the bitrate whatever the mode: a V4L2 memory-to-memory device at a variable one, Tegra's encoder at a constant one, as does a Media Foundation encoder of Windows that has no constant quality. With congestion_control on, a crf display is steered to what its path carries as a cbr one is, its encoder capped at that rate rather than held to it, where the encoder takes a cap (congestion_control names which).",
        env_vars: &[],
        allowed: &["cbr", "crf"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_rate_control",
        kind: Kind::Bool,
        default: "True",
        help: "Let clients choose between the two values of rate_control_mode. On by default. False fixes the mode to crf, whatever rate_control_mode says.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "keyframe_interval",
        kind: Kind::Float,
        default: "0.0",
        help: "Seconds between scheduled video recovery keyframes (any video codec). 0 (default) keeps the GOP infinite: keyframes are sent only on demand (client join/reset, keyframe requests), which keeps bitrate and quality steady. The Tegra encoder and a stateful V4L2 encoder take 0 as 10 seconds, and space keyframes at most 600 frames apart.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(300.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_min_qp",
        kind: Kind::Int,
        default: "0",
        help: "CBR-mode minimum quantizer on the H.264 QP scale, mapped onto each codec's own quantizer range. 0 leaves the encoder its own: software H.264 (x264) then floors a moving screen at video_paintover_crf, so a generous bitrate is not spent coding motion finer than the still picture it leaves, and lifts the floor while a still screen is cleaned up; the other encoders have no floor. Raising it caps bit spend on easy content when the bitrate budget is generous, still screens included. No effect with the V4L2 M2M and Tegra encoders.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(51.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_max_qp",
        kind: Kind::Int,
        default: "0",
        help: "CBR-mode maximum quantizer on the H.264 QP scale, mapped onto each codec's own quantizer range (0 = encoder default). Lowering it keeps screen text legible under motion at the cost of overshooting the bitrate target on hard content (measured at 2 Mbit/s on 720p60 scrolling text: 35 lifts x264 by some 15 dB at 2.8 times the target). No effect with the V4L2 M2M and Tegra encoders.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(51.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_frame_duration_ms",
        kind: Kind::Enum,
        default: "10",
        help: "Opus frame duration in milliseconds for server-to-client audio. Lower values cut audio latency (each frame must fill before it can be sent) at a small bitrate-efficiency and packet-rate cost. On WebRTC the SDP ptime/minptime follow this value. Over WebSockets and WebTransport audio_target_buffer_ms picks among the durations allowed here, where it is set or a page changes it.",
        env_vars: &[],
        allowed: &["2.5", "5", "10", "20", "40", "60"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_target_buffer_ms",
        kind: Kind::Enum,
        default: "10",
        help: "How much sound, in milliseconds, the browser aims to keep buffered over WebSockets and WebTransport, and where the dashboard's Target Buffer slider starts. Up to 10 it is the packet duration, which every page of the display shares: 2.5 and 5 give less delay, for playing an instrument, on a network and machines that keep up. From 20 up packets stay at 10 ms and only that browser holds the longer reserve, which rides out interruptions a little shorter than it at the price of that much delay. The buffer grows where packets arrive late and goes back toward this size once they come on time; where they come unevenly it may hold a little less. Unset, it follows an audio_frame_duration_ms of up to 10. A page can pick another; a single value fixes it and hides the slider.",
        env_vars: &[],
        allowed: &["2.5", "5", "10", "20", "40", "80", "160"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_low_latency_hint",
        kind: Kind::Bool,
        default: "False",
        help: "Ask the browser for the smallest audio output buffer it runs, over WebSockets and WebTransport, for less delay: Chromium-based browsers grant it, others play as they do without it. Audio may then crackle on a busy client. Off, the output buffer is the browser's usual one. A page can change it for itself.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_codec",
        kind: Kind::Enum,
        default: "opus",
        help: "How server-to-client audio is coded. opus compresses it to audio_bitrate. pcm sends the captured samples unchanged (32-bit float at 48 kHz), which is lossless and a few milliseconds faster, at 3 Mbit/s for stereo and with no redundancy, so it is meant for a fast, steady network alone and stays PCM on a slow one, where audio then drops out. It applies over WebSockets while every connected page can play it; otherwise audio is Opus. WebRTC and WebTransport do not support it and always carry Opus. A list sets the default and what a page can pick over WebSockets: opus,pcm unless set, and pcm,opus to start with PCM. A single codec fixes it and hides the menu's selector.",
        env_vars: &[],
        allowed: &["opus", "pcm"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_bitrate",
        kind: Kind::Enum,
        default: "128000",
        help: "Bitrate of the Opus audio in bits per second. One number is where it starts, and a page may pick another from the menu; a list of values from the menu narrows it, the first being the start.",
        env_vars: &[],
        allowed: &[
            "32000", "48000", "64000", "96000", "128000", "192000", "256000", "320000", "384000",
            "510000",
        ],
        value_range: Some((6000.0, 510000.0)),
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_redundancy",
        kind: Kind::Bool,
        default: "True",
        help: "Enable Opus RED (RFC 2198) audio redundancy to cut dropouts/concealment under packet loss. On by default; carries prior frames as redundancy on WebRTC (browsers de-RED natively, plain-opus fallback for peers that decline) and, on WebSocket, is gated on every client supporting it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_redundancy_distance",
        kind: Kind::Int,
        default: "2",
        help: "Number of prior Opus frames carried as RED redundancy when audio_redundancy is enabled (0-4; higher survives longer loss bursts at proportionally more bandwidth).",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(4.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "manual_resolution",
        kind: Kind::Bool,
        default: "False",
        help: "Lock the resolution to the manual width/height values.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "manual_width",
        kind: Kind::Int,
        default: "0",
        help: "Lock width to a fixed value. Setting this forces manual resolution mode. H.264 over WebRTC shows in Chromium up to 4096x2304 (36,864 macroblocks) only.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(16384.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "manual_height",
        kind: Kind::Int,
        default: "0",
        help: "Lock height to a fixed value. Setting this forces manual resolution mode. Where only one of the two is set, or manual_resolution alone, the width is 1024 and the height 768.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(16384.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "resize_min_short_side",
        kind: Kind::Int,
        default: "0",
        help: "Smallest shorter side, in pixels, that dynamic resizing asks for, in portrait and landscape alike. A browser window whose resolution would fall under it, such as a phone's, is given a larger desktop scaled up on both sides by one factor, so the aspect ratio holds, and the browser draws it down to the window; the longer side still stops at 4080. 0 turns it off. A manual resolution is left as it is. The native client does not keep to it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(4080.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "scaling_dpi",
        kind: Kind::Enum,
        default: "96",
        help: "Density the desktop is drawn at, in DPI: 96 is 100 %, 192 is 200 %. Left unset, the desktop takes the scale of the page's own screen, or the one its user picks in the dashboard. Set, it is the same for every page and none can change it. No effect on Windows, whose display settings scale each monitor.",
        env_vars: &[],
        allowed: &["96", "120", "144", "168", "192", "216", "240", "264", "288"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "color_scheme",
        kind: Kind::Enum,
        default: "off",
        help: "The light or dark color scheme the session's desktop follows under the Selkies window manager (`--wm`), on the desktop and for an application alone. By default every value is allowed and the primary display's page asks for its browser's preference, or the theme its user picked in the dashboard, and the desktop takes its Light or Dark scheme, until its user picks a scheme or a color in the desktop's settings; the Follow the browser switch there hands the choice back to the page. A single value locks it: \"light\" or \"dark\" whatever the page asks, \"off\" leaving the desktop's scheme alone. A page asking for a scheme outside the list gets the server's own value: \"off\" by default, the locked value where one is.",
        env_vars: &[],
        allowed: &["light", "dark", "off"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "force_aligned_resolution",
        kind: Kind::Bool,
        default: "False",
        help: "Round the display's width and height down to multiples of 16 pixels. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_binary_clipboard",
        kind: Kind::Bool,
        default: "True",
        help: "Allow binary data (e.g., images) on the clipboard.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "clipboard_seamless",
        kind: Kind::Bool,
        default: "True",
        help: "Synchronize the clipboard as the session and the browser change it, so a copy on either side is ready to paste on the other without asking. Turn it off to move clipboard content only when the user asks for it, through the side menu's clipboard box, which suits a session whose content should not follow the user out of it by accident. The direction settings still bound what moves either way. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "clipboard_send",
        kind: Kind::Bool,
        default: "True",
        help: "Whether the page sends what the browser copies to the session, where the page holds no pick of its own: the dashboard's \"Send to session\" switch starts there. Clients may override per user unless the value is locked, which also hides the switch. `enable_clipboard` still bounds the direction: a direction it refuses stays closed whatever this says.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "clipboard_receive",
        kind: Kind::Bool,
        default: "True",
        help: "Whether the page puts what the session copies on the browser's clipboard, where the page holds no pick of its own: the dashboard's \"Receive from session\" switch starts there. Clients may override per user unless the value is locked, which also hides the switch. `enable_clipboard` still bounds the direction: a direction it refuses stays closed whatever this says.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "clipboard_crlf",
        kind: Kind::Bool,
        default: "False",
        help: "Send text copied on Windows to the session with the CRLF line ends Windows keeps it with. By default it arrives with LF, as programs on a Linux desktop write it: a terminal runs an empty line after each CRLF, and an editor shows the carriage return. A Windows guest's programs need the CRLF, so selkies qemu turns this on; turn it off there for a Linux guest. Text copied on any other system is sent as it is either way.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "keyboard_shortcuts",
        kind: Kind::Bool,
        default: "True",
        help: "Let the client keep its own chords (Control+Shift with F, M, X, or G, Control+Alt+Shift+M, and Control+Shift+click) instead of passing them to the session. Turn it off where an application in the session binds the same chords; the side menu's buttons still reach every function, and pressing Escape three times still leaves gaming mode. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "use_browser_cursors",
        kind: Kind::Bool,
        default: "True",
        help: "Use browser CSS cursors instead of rendering to canvas.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "raw_pointer_motion",
        kind: Kind::Bool,
        default: "True",
        help: "Ask the browser for unaccelerated (raw) pointer movement under pointer lock, so a locked pointer travels by the mouse's own counts rather than the local acceleration curve; Windows and macOS grant it, Linux and Android refuse it and keep the curve either way. Clients leave it off on macOS unless it is chosen or set here, since that curve is what carries a slow hand across the remote screen. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "mac_cmd_as_ctrl",
        kind: Kind::Bool,
        default: "True",
        help: "Send a macOS client's Command chords as their Control chords, so Cmd+C copies in the remote application the way it does locally. Turn it off where the session's window manager takes Super as its own modifier: remapped, a Cmd+Return bound to open a terminal arrives as Ctrl+Return, and Cmd+C interrupts the foreground program instead of copying. Command then arrives as the Super it physically is. Only Apple clients read it, and the dashboard offers it on a Mac alone. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "mac_ctrl_click_as_right_click",
        kind: Kind::Bool,
        default: "False",
        help: "Send an Apple client's Control-click as the right click macOS makes of it, with Control released, so the session's context menus open the way the Mac's own do. Off, the press arrives as the hand made it, Control held and the left button, which is what an application that binds Ctrl+click needs; on, a Ctrl+click can no longer be sent from a Mac. A real right click, a pen, and Control+Shift+click keep their meaning either way. Only Apple clients read it. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "keyboard_keys_only",
        kind: Kind::Bool,
        default: "False",
        help: "Take the keyboard as keys only: the client's text field over the stream takes no input method, so the client desktop's text helpers (an input method, a hold-for-accents popup) are never offered a key, and a held key keeps repeating into the session. Turn it on for a session that is played rather than typed in, where such a helper otherwise swallows held letters; composing text through a client input method then stops, while typed characters, accents typed with dead keys, and the on-screen keyboard keep working. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ime_preedit",
        kind: Kind::Enum,
        default: "remote",
        help: "Where the text a client input method is composing is shown before it is committed. remote: typed into the session's program as keys, replaced as it changes, and taken back with BackSpace at the commit, so it shows at the caret the program draws. page: shown in a box over the stream, at the caret the session reports or else where the page was last clicked, and only the commit is sent. Choose page where programs act on each key: one that completes inline, such as a browser's address bar, keeps a letter of the preedit in front of the commit, and an editor in a command mode or a game takes the letters as commands. The on-screen keyboard's text field sends its text as it changes in either mode. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &["remote", "page"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "mac_option_as_alt",
        kind: Kind::Bool,
        default: "False",
        help: "Send an Apple client's Option keys as Alt_L and Alt_R so Alt shortcuts (such as M-f/M-b in a terminal or Alt+letter bindings) reach the session as Alt chords instead of macOS level-3 composition. Off, Option composes special characters and dead-key accents from the client layout. On, Option-composed characters and Option dead keys are no longer typed from the Mac, and Command+Option chords arrive as Super+Alt chords, with mac_cmd_as_ctrl on as well. Only Apple clients read it. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "media_player",
        kind: Kind::Bool,
        default: "True",
        help: "Follow the session's media players and offer a Media Player panel for them: what plays, with its artwork, and play, pause, next, previous, seeking, shuffle, repeat, and the player's own volume, as far as the player takes them. Players are read off the session bus (MPRIS), which Spotify, VLC, and the browsers among others take part in, and on Windows from its media sessions, which have no volume. Only the primary display's controller pages are told what plays. Off, no player is followed, and media_artwork and media_keys have nothing to act on.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "media_artwork",
        kind: Kind::Bool,
        default: "True",
        help: "Show the artwork of what plays, in the Media Player panel and in the client system's media controls. The server reads the picture the player names once a page with this on asks for it, which only a controller's can, and serves the page a new image of it. That is a file, or a web address, whose host, on the internet or in the server's own network, sees the server's address. Off, the page shows the Selkies logo and asks for none; locked off (false|locked), the server reads none and contacts nobody for one. Needs media_player. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "media_keys",
        kind: Kind::Bool,
        default: "False",
        help: "Hand the client machine's media keys (play, pause, stop, next, and previous) to the session's current media player, whichever application has the focus there: the page presents itself to the browser as that player, with its title, artist, artwork, and position, so the system's own media controls show and drive it. With several players, the keys go to the one picked in the Media Player panel, else to the one that started playing last, as long as it has sound; a player that has yet to play never takes over on its own, and without one to go to the page leaves the keys alone. The page holds the keys by playing a tone below hearing, and asks for a click or a key first where the browser wants one before any sound. Needs media_player. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "atspi_caret",
        kind: Kind::Bool,
        default: "False",
        help: "On an X11 session, read the focused text field's caret off the accessibility bus (AT-SPI), so a page's input method opens its candidates beside the field typed into and follows its caret, as on a Wayland session whose applications run on the capture compositor. It turns the session's accessibility on (org.a11y.Status.IsEnabled) where the server reaches the session bus, under which Qt and Firefox describe themselves too, at a cost in their CPU; GTK 3 reports wherever the session runs an accessibility bus (at-spi2-core), Chromium-based applications only when started with --force-renderer-accessibility, and GTK 4 not at all. Every caret move costs the application, the accessibility bus, and the server a message each: a field moving its caret a thousand times a second, as a terminal printing does, costs about a fifth of a core between them, and a still caret nothing. Off, or for an application that does not report, the composition opens where the page was last clicked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "use_css_scaling",
        kind: Kind::Bool,
        default: "False",
        help: "Stream fewer pixels than a dense screen has, and let the browser stretch the picture over the window. Off (default), which the dashboard calls HiDPI, a page is sent a pixel for each of its screen's. On, the picture is smaller by the UI scaling its user picks, and the desktop stays at 96 DPI. Unless set, it is on while a manual resolution is. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_title",
        kind: Kind::Str,
        default: "Selkies",
        help: "Title in the dashboard's header. When set, it also names the installed app and the browser tab, unless ui_app_name does.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_app_name",
        kind: Kind::Str,
        default: "",
        help: "Name of the installed app and of the browser tab from the page's first paint, in place of ui_title, which then titles only the dashboard's header. Unset or blank, ui_title names them where it is set, else the web root's manifest and page do.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_icon",
        kind: Kind::Str,
        default: "",
        help: "Absolute path to an image for the browser tab and the installed app, in place of Selkies' own. The logo in the dashboard's header stays; ui_show_logo=false hides it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "ui_unfocused_image",
        kind: Kind::Str,
        default: "logo",
        help: "What covers the page while its window is unfocused, for users who turn on \"Hide when unfocused\" in the Screen settings: 'logo' for the Selkies logo on black, 'none' for plain black, or the absolute path to an image shown on black. An image that cannot be read leaves the logo.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "ui_show_logo",
        kind: Kind::Bool,
        default: "True",
        help: "Show the Selkies logo in the dashboard's header.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_show_core_buttons",
        kind: Kind::Bool,
        default: "True",
        help: "Show the switches for video, audio, the microphone, the webcam, MIDI devices, and gamepad input.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_show_sidebar",
        kind: Kind::Bool,
        default: "True",
        help: "Show the dashboard's chrome: the layout's menu with every panel in it. Off, the page streams with no controls at all.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_layout",
        kind: Kind::Enum,
        default: "default",
        help: "How the dashboard arranges its panels: \"default\" is the sidebar, a drawer on the left edge with every panel as a section; \"wish\" is the toolbar, a floating bar along the top edge with the panels in its menus; \"edge\" is one round button docked on an edge of the window that sinks half into it at rest and fans out the toolbar's tools around it when tapped, which the user can drag to any edge or corner, with the stream's live figures in view over the stream. The first value listed is what a page shows until its user picks another with the layout toggle, which the page keeps per browser; a single value locks the layout and hides the toggle.",
        env_vars: &[],
        allowed: &["default", "wish", "edge"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_rust",
        kind: Kind::Bool,
        default: "False",
        help: "Show the page with the interface of the native client in place of the dashboard. Off by default, and there to try. A page follows a change of it once it is loaded again.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_rust_shell",
        kind: Kind::Enum,
        default: "pulse",
        help: "The looks of the ui_rust interface its user may change between, a comma-separated list. The page starts with the first; a single one fixes the look and hides the choice.",
        env_vars: &[],
        allowed: &["pulse", "tactile", "vector01", "aura", "classic"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_presets_file",
        kind: Kind::Str,
        default: "",
        help: "JSON file with the quality presets of the ui_rust interface, up to 32 of them and 256 KiB; the web client's page in the documentation has its form. Unset, or where the file cannot be read or has a mistake, which the log says, the built-in presets are offered.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "ui_show_connection_indicator",
        kind: Kind::Bool,
        default: "True",
        help: "Show the mark over the stream while the server finds the client's connection poor, with or without the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_video_settings",
        kind: Kind::Bool,
        default: "True",
        help: "Show the video settings section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_screen_settings",
        kind: Kind::Bool,
        default: "True",
        help: "Show the screen settings section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_audio_settings",
        kind: Kind::Bool,
        default: "True",
        help: "Show the audio settings section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_stats",
        kind: Kind::Bool,
        default: "True",
        help: "Show the stats section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_shortcuts",
        kind: Kind::Bool,
        default: "True",
        help: "Show the keyboard shortcuts panel. The citation link at the foot of the menu goes with it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_clipboard",
        kind: Kind::Bool,
        default: "True",
        help: "Show the clipboard section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_files",
        kind: Kind::Bool,
        default: "True",
        help: "Show the file transfer section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_apps",
        kind: Kind::Bool,
        default: "True",
        help: "Show the applications section in the sidebar. The server hides it by itself where selkies-proot, which installs the applications, is missing or cannot run.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_sharing",
        kind: Kind::Bool,
        default: "True",
        help: "Show the sharing section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_gamepads",
        kind: Kind::Bool,
        default: "True",
        help: "Show the gamepads section in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_webcam",
        kind: Kind::Bool,
        default: "True",
        help: "Show the webcam toggle among the stream controls. Hides the control only; a webcam_enabled locked off is what has the server refuse webcam frames.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_fullscreen",
        kind: Kind::Bool,
        default: "True",
        help: "Show the fullscreen button in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_gaming_mode",
        kind: Kind::Bool,
        default: "True",
        help: "Show the gaming mode button in the sidebar.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_trackpad",
        kind: Kind::Bool,
        default: "True",
        help: "On a touch device, show the switches for the virtual trackpad and for scrolling with one finger.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_keyboard_button",
        kind: Kind::Bool,
        default: "True",
        help: "On a touch device, offer the button over the stream that opens the on-screen keyboard.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "ui_sidebar_show_soft_buttons",
        kind: Kind::Bool,
        default: "True",
        help: "On a touch device, show the keys it lacks: Ctrl, Alt, Win, Tab, Esc, and a palette of others.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_sharing",
        kind: Kind::Bool,
        default: "True",
        help: "Master toggle for all sharing features.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_collab",
        kind: Kind::Bool,
        default: "True",
        help: "In secure mode, let a viewer whose session token has mk_control use the keyboard, the mouse, the clipboard, the microphone, and the webcam. False keeps every viewer read-only.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_shared",
        kind: Kind::Bool,
        default: "True",
        help: "Enable view-only sharing links.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_player2",
        kind: Kind::Bool,
        default: "True",
        help: "Enable sharing link for gamepad player 2.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_player3",
        kind: Kind::Bool,
        default: "True",
        help: "Enable sharing link for gamepad player 3.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_player4",
        kind: Kind::Bool,
        default: "True",
        help: "Enable sharing link for gamepad player 4.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "max_controllers",
        kind: Kind::Int,
        default: "0",
        help: "How many people may control the session at once, 0 (the default) for any number. A page that comes as one more watches, and says so; with enable_sharing or enable_shared off it is refused instead, unless there is a master token. One person's pages on several displays count once: the pages of one browser are one person, or of one session token where there is a master token. A page that leaves keeps its place for 15 seconds, so a reload finds it, and a page that watches gets a free one by being reloaded. With a master token the token table still names every role, and this only limits it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "max_viewers",
        kind: Kind::Int,
        default: "0",
        help: "How many pages may watch the session at once, 0 (the default) for any number; one more is refused with a reason. Every page that does not control the session counts: view-only links and logins, gamepad players, and who watches because of max_controllers. To have nobody watch, turn enable_shared off.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "debug",
        kind: Kind::Bool,
        default: "False",
        help: "Enable debug logging.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "mode",
        kind: Kind::Str,
        default: "websockets",
        help: "Streaming mode to start with: 'websockets' (default), 'webtransport' (experimental), or 'webrtc'. Unless --enable-dual-mode=false, the dashboard switches between them. 'webtransport' carries the session of 'websockets' over QUIC, so a lost packet holds up one frame rather than everything sent after it: pages take it over HTTPS or on localhost, its UDP port has to reach them (a reverse proxy for HTTP does not carry it), and a page that gets no session uses the WebSocket.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_dual_mode",
        kind: Kind::Bool,
        default: "True",
        help: "Enable switching Streaming modes (WebSockets, WebTransport, WebRTC) from UI",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_device_name",
        kind: Kind::Str,
        default: "output.monitor",
        help: "Audio device name for pcmflux capture. Unset by default on Windows, which records what every playback device plays, or what the default one plays with surround sound and where Windows cannot leave out what the server plays; the endpoint ID of one records that one alone.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "master_token",
        kind: Kind::Str,
        default: "",
        help: "Master token to enable secure mode and protect the control plane API.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "tokens_file",
        kind: Kind::Str,
        default: "",
        help: "JSON file holding the session token table in the body format of POST /api/tokens, provisioned at start and again whenever it changes, in secure mode. Root or the server's user must own it, and no one else may write to it. On Windows no other account may read it either.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "enable_https",
        kind: Kind::Bool,
        default: "False",
        help: "Enable or disable HTTPS for the web application, specifying a valid server certificate is recommended",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "https_port",
        kind: Kind::Int,
        default: "0",
        help: "A port, on the addresses --addr or --public names, that always serves HTTPS, on the certificate --https-cert and --https-key name (a self-signed one when they hold none), whether or not --enable-https is on. Alone, it is the only port: an HTTPS server without a plain HTTP one. Beside --port, one server answers a reverse proxy over plain HTTP on --port and browsers that reach it directly over HTTPS here; beside --unix-socket, the proxy takes the socket. 0 (default) opens none.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "webtransport_port",
        kind: Kind::Int,
        default: "0",
        help: "UDP port of the webtransport mode, on the addresses --addr or --public names, which pages connect to on the host they were opened from. 0 (default) takes the number of the HTTPS port, or of the HTTP one where there is no other, and pages connect to the port they were opened from. A server on a Unix socket alone has no such address and does not offer the mode.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "https_cert",
        kind: Kind::Str,
        default: "/etc/ssl/certs/ssl-cert-snakeoil.pem",
        help: "Path to the TLS server certificate file when HTTPS is enabled, in PEM form. Where there is no such file, the server makes a self-signed certificate, which it keeps and serves again: at this path and the one of https_key where you named them and they can be written, else as selkies.pem and selkies.key in selkies under $XDG_STATE_HOME, or under ~/.local/state when that is unset. It does the same where the default pair is there and its key is closed to this user. Unset by default on Windows, where a self-signed certificate is made in %LOCALAPPDATA%\\Selkies.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "https_key",
        kind: Kind::Str,
        default: "/etc/ssl/private/ssl-cert-snakeoil.key",
        help: "Path to the TLS server private key file when HTTPS is enabled. Where the key is in the certificate's file, name that file here too. On Windows it is unset by default, which reads the key from the certificate's file, and a key that an account other than the user, SYSTEM, and the Administrators may read is refused.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "cert_reload_interval",
        kind: Kind::Int,
        default: "30",
        help: "Seconds between checks for SSL certificate file changes when HTTPS is enabled, set to 0 to disable automatic certificate reloading",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_basic_auth",
        kind: Kind::Bool,
        default: "True",
        help: "Enable basic authentication on the server. On by default, and the server refuses to start until a password is set through --basic-auth-password, SELKIES_BASIC_AUTH_PASSWORD, PASSWORD, or PASSWD; pass --enable-basic-auth=false to serve without a login instead.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "basic_auth_user",
        kind: Kind::Str,
        default: "ubuntu",
        help: "Username for basic authentication; resolves from the CUSTOM_USER, then USERNAME, then USER environment variables, and defaults to \"ubuntu\" when none is set.",
        env_vars: &["CUSTOM_USER", "USERNAME", "USER"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "basic_auth_password",
        kind: Kind::Str,
        default: "",
        help: "Password used when basic authentication is set; resolves from SELKIES_BASIC_AUTH_PASSWORD, then PASSWORD, then PASSWD, so an image that already names a container account password does not have to repeat it. There is no default: the server will not start with basic authentication enabled until one of these is set.",
        env_vars: &["PASSWORD", "PASSWD"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "basic_auth_password_file",
        kind: Kind::Str,
        default: "",
        help: "File holding the basic-authentication password, read once at startup with its trailing newline dropped, so the password is in neither the environment nor the command line (a container secret, a systemd credential, a file of the user's own mode 0600). On Windows a file another account may read is refused, and the default is %LOCALAPPDATA%\\Selkies\\password.txt, which `selkies service password` makes. A password given directly through --basic-auth-password or its variables takes precedence; a file that cannot be read leaves the password unset, so the server will not start with basic authentication enabled.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "basic_auth_viewonly_password",
        kind: Kind::Str,
        default: "",
        help: "Optional second basic-auth password that grants view-only access. Clients authenticating with it are capped at the viewer role (no keyboard, mouse, clipboard, gamepad, or command input, and no file transfers) regardless of the role they request, while the main password authorizes full control. Empty disables the split. Ignored in secure mode, where the master token governs roles.",
        env_vars: &["VIEWONLY_PASSWORD"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "subfolder",
        kind: Kind::Str,
        default: "",
        help: "URL path prefix the server is reverse-proxied under; prepended to every route (websockets, tokens, metrics, static files). Slashes are optional, so \"desk\", \"/desk\", and \"/desk/\" are the same prefix and \"/\" is the root. The web client reads its own prefix from the URL it was loaded from, so only the server needs telling. The proxy has to pass the prefix on, and a request for it without a slash behind it is answered 404.",
        env_vars: &["SUBFOLDER"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "run_after_connect",
        kind: Kind::Str,
        default: "",
        help: "Shell command run after the first client has connected ('' = off); runs again each time a client connects while no others are connected.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "run_after_disconnect",
        kind: Kind::Str,
        default: "",
        help: "Shell command run after the last client has disconnected ('' = off), including on server shutdown while clients are connected.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "encoder",
        kind: Kind::Enum,
        default: "h264enc",
        help: "The default video encoder. Every full-frame encoder runs on the GPU where that carries the codec (NVENC, VA-API, a Tegra's or a V4L2 device's encoder, and on Windows NVENC or Media Foundation) and falls back to the software encoder pixelflux was built with: h264enc (x264, or OpenH264 in a GPL-free build), h265enc (x265, or kvazaar in a GPL-free build), vp8enc and vp9enc (libvpx), av1enc (SVT-AV1). jpeg is CPU-striped JPEG. Clients are offered only the encoders this host serves: those whose codec the encode node's GPU encodes (probed once at startup) or the pixelflux build carries a software encoder for. A client whose browser cannot decode the codec steps through the allowed encoders it does decode, taking the codecs this host encodes in hardware, most efficient first, before those it encodes in software, in order of encode time, and jpeg last of all. The WebRTC transport carries the full-frame encoders and offers them in the same order behind the display's codec, so a browser that declines the codec answers with the next one it decodes and the display moves to it; jpeg is not for WebRTC.",
        env_vars: &[],
        allowed: &["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc", "jpeg"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "jpeg_quality",
        kind: Kind::Range,
        default: "1-100",
        help: "JPEG quality: allowed range (e.g., \"1-100\"), initial value (e.g., \"40\"), or both (\"40,1-100\"); \"40-40\" locks.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(40.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_fullcolor",
        kind: Kind::Bool,
        default: "False",
        help: "Encode with 4:4:4 chroma rather than 4:2:0 where the codec and encoder carry it (H.264 and H.265 on NVENC, VA-API, x264, and x265; VP9 profile 1 on VA-API and libvpx); other codecs and encoders stay 4:2:0. The server knows which of its encoders carry it on this host, so a client whose decoder has no 4:4:4 profile turns it off for itself only where the stream would carry it, whether it or this default asked for it, and streams 4:2:0 on the same codec; where it is locked on, such a client steps over WebSockets to the next allowed encoder whose 4:4:4 it decodes or that has none, and to JPEG last, and reports the stream over WebRTC. A WebRTC client names the 4:4:4 it decodes in its hello, so its first offer already fits it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_10bit",
        kind: Kind::Bool,
        default: "False",
        help: "Encode 10 bits per sample rather than 8 where the codec has a 10-bit profile an encoder of this host codes: H.264 on x264, and H.265 (Main 10, Main 4:4:4 10), VP9 (profiles 2 and 3), and AV1 on VA-API, x265, libvpx, and SVT-AV1, and H.265 and AV1 on NVENC. A GPU that does not encode the format hands the session to the software encoder, as it does a 4:4:4 it lacks, which the stream statistics show (H.264 on NVENC, which codes it at 8 bits); OpenH264, kvazaar, VP8, and JPEG stay 8-bit. A software encoder pays for it in CPU, converting every frame to 10-bit samples and coding at high bit depth, and the source is an 8-bit desktop, so it is recommended only together with 4:4:4 full color, where the added precision shows. The server knows which of its encoders carry it, and a client offers it only where its own decoder shows a 10-bit picture of that codec, turning it off for itself where it does not, whether it or this default asked for it; where it is locked on, such a client steps over WebSockets to the next allowed encoder it decodes, and reports the stream over WebRTC. A WebRTC client names the 10-bit formats it decodes in its hello, so its first offer already fits it; Chromium-based browsers decode AV1 over WebRTC at 8 bits only.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_streaming_mode",
        kind: Kind::Bool,
        default: "False",
        help: "Enable video streaming mode (Turbo: encode every frame like a traditional video encoder) for pixelflux encoders. A CBR session on an engine whose constant rate holds only while every frame is coded (Intel's i965 VA-API driver for H.264 on the parts before Skylake) runs under Turbo whatever this says.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "use_cpu",
        kind: Kind::Bool,
        default: "False",
        help: "Encode on the CPU rather than the GPU. A page may change it for its own display: true|locked keeps every session off the GPU, as gpu_id -1 does, and false|locked refuses the CPU to those who ask for it. jpeg is always coded on the CPU.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "cpu_encode_threading",
        kind: Kind::Bool,
        default: "True",
        help: "Spread each frame a software encoder codes across threads: x264 and OpenH264 code a full frame in slices on several threads, libvpx, x265, kvazaar, and SVT-AV1 run their worker threads, and jpeg codes its stripes in parallel. Turn it off on low-end hosts that pack many sessions onto their cores, so each session's encode keeps to one thread, the stripes one after another; a frame then takes longer to code, which a high frame rate notices. Unless set, a vp8enc session runs on one thread and every other encoder threaded: libvpx's VP8 row threads cost screen content up to four times the bits at the same quality, and 6 dB under a constant rate, while spinning on the rows they wait for. Hardware encoders have no such threads, so the dashboards show it only while the session encodes in software. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "use_paint_over_quality",
        kind: Kind::Bool,
        default: "True",
        help: "Clean up a still screen at the paint-over quality. Unless set, it is off while video_streaming_mode (Turbo) drives a video encoder and on otherwise, JPEG included, as the dashboards default it. Under CBR a video stream's still screen is cleaned up to the paint-over quality whatever this says, since a rate control alone leaves it short of clean where the bitrate is low for the frame rate, so this changes CRF sessions and JPEG only and the dashboards hide it under CBR; under CRF and for JPEG a still screen is cleaned up only with it on. Under Turbo the frames are hashed for the cleanup, on the GPU where NVENC encodes and on the CPU beside the encode otherwise. When on: once the picture stops changing, or keeps changing only in small places, a video encoder refreshes what changed at the paint-over CRF, and after a large change sends a key frame at it once the screen holds still. Under CBR the frames instead keep coming after the screen stops, each coded by the rate control, until the picture is clean, and then stop until it moves again, so a blinking cursor on a clean screen costs only its own frames: NVENC and x264 until their rate control reaches that quality (NVENC refreshes the screen a band a frame where the bitrate is too low for it to get there), VA-API until the encoded picture stops improving, x265 and VP9 until theirs codes at it, for half a minute at most; VP8 and SVT-AV1 refresh the screen at it, a band a frame where the whole of it does not fit the bitrate; JPEG re-sends still stripes at the paint-over JPEG quality.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "paint_over_jpeg_quality",
        kind: Kind::Range,
        default: "1-100",
        help: "JPEG paint-over quality: allowed range, initial value, or both (\"90,1-100\"); \"90-90\" locks. Used only where it is higher than jpeg_quality.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(90.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_paintover_crf",
        kind: Kind::Range,
        default: "5-50",
        help: "Paint-over quality index, on the video_crf scale and mapped onto each video codec's quantizer, that a still screen is cleaned up at (under CBR the finest a still screen is refined to, reached as fast as the path carries, whatever use_paint_over_quality says): allowed range, initial value, or both (\"18,5-50\"); \"18-18\" locks. In CRF mode it is used only where it is lower than video_crf.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(18.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_paintover_burst_frames",
        kind: Kind::Range,
        default: "1-30",
        help: "Frames a video encoder keeps sending after a cleanup or a key frame on a still screen, so rate control settles (under CBR every encoder but VP8 keeps sending until the screen is clean instead): allowed range, initial value, or both (\"5,1-30\"); \"5-5\" locks.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: Some(5.0),
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_lossless_still",
        kind: Kind::Bool,
        default: "False",
        help: "Send the exact pixels of a still screen beside a video stream whose chroma is subsampled (not full color), which the page lays over the video until that part of the screen changes: once the screen holds still for 300 ms, at most every 500 ms, lossless PNG tiles of what changed since, the whole screen first, a refresh past video_png_still_max_mib left to the video. Captures told every change their screen makes send them: every Wayland one, whose zero-copy session reads the still picture back from the GPU once, a Windows one, the screen vnc_url names, and an X server that shares its framebuffer (the images' Xvfb); any other X server does not.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "video_png_still_max_mib",
        kind: Kind::Int,
        default: "4",
        help: "Maximum combined size of the PNG tiles in one lossless still refresh, in MiB (1 to 8). Larger refreshes stay on video until the next change. Raising this server limit can increase bandwidth, delivery time, and memory use. It does not enable lossless refreshes.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(8.0),
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "second_screen",
        kind: Kind::Bool,
        default: "True",
        help: "Enable support for more than one monitor/display.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "max_displays",
        kind: Kind::Int,
        default: "4",
        help: "How many displays a session may have, the primary counted (1 to 8). Each one is a capture, an encoder, and a stream of its own, and software H.264 can take a processor core or more for each. An X server gives each display an output of its own only as far as it has them (four in the images); capturing a Wayland host or Windows, the host's own monitors bound it too, and on Windows it applies only where it is set.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(8.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "encode_dri",
        kind: Kind::Str,
        default: "",
        help: "DRI render node the encoder uses, as /dev/dri/renderD128; it wins over gpu_id and auto_gpu. Any other form of path, as one under /dev/dri/by-path, leaves the encoding to the CPU.",
        env_vars: &["DRI_NODE"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "render_dri",
        kind: Kind::Str,
        default: "",
        help: "Path to the DRI render node the Wayland compositor RENDERS on (defaults to auto_gpu selection, else software rendering).",
        env_vars: &["DRINODE"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "auto_gpu",
        kind: Kind::Str,
        default: "true",
        help: "Which GPU renders the Wayland session and encodes, where render_dri, encode_dri, and gpu_id name none: \"true\" (default) picks the first; \"false\" picks none, so the compositor renders in software while the encoder still takes the first; any other word, in capitals or not, picks the first GPU it matches — a vendor name (nvidia, amd/ati, intel, arm/mali, qualcomm/adreno, broadcom/videocore, apple, imagination/powervr, vmware, virtio, ...), a kernel driver name (amdgpu, i915, xe, nouveau, panfrost, msm, v3d, ...), a devicetree vendor prefix (qcom, rockchip, brcm, ...), or a raw PCI vendor ID (0x10de). On Windows, where the system says which GPU shows a monitor, only a vendor's name or ID counts.",
        env_vars: &["AUTO_GPU"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "wayland",
        kind: Kind::Bool,
        default: "False",
        help: "Run the session on Wayland: on a compositor Selkies starts, or on the one wayland_host_display names. Off (default), the X11 display that DISPLAY names is captured and driven. selkies without any argument turns it on. No effect with vnc_url, or on Windows. PIXELFLUX_WAYLAND is still read where this is not set.",
        env_vars: &["PIXELFLUX_WAYLAND"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "wm",
        kind: Kind::Bool,
        default: "False",
        help: "Manage the session's windows in the selkies process, on whichever backend runs: on Wayland the capture compositor places, frames, focuses, and stacks its clients itself and runs Xwayland for the X11 ones, so no labwc nests inside it; on X11 selkies claims the screen's window manager selection, so no openbox runs. The openbox-format rc.xml and menu.xml the images configure are read as they stand. The windows of a compositor that wayland_host_display names stay that compositor's own. No effect on Windows.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "desktop",
        kind: Kind::Bool,
        default: "False",
        help: "Start the session on the selkies-desktop shell (the panel, start menu, taskbar, wallpaper, and file manager) over the Selkies window manager, started and kept running by the server, rather than on the application alone; implies --wm. A user's switch from the window manager's menus is kept for the next session and wins over this unless it is locked. selkies without any argument and the desktop image turn it on.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "session_switch",
        kind: Kind::Bool,
        default: "True",
        help: "Offer the switch between the desktop and the application alone in the window manager's root menu and window menu, where the shell is installed and --desktop is not locked: the shell starts or stops, the application keeps running, and the choice is kept for the next session. The master token switches through /api/session whatever this says.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "app_restart",
        kind: Kind::Bool,
        default: "False",
        help: "Run the window manager's autostart file, the session's application, again once everything it started has exited, while the session is the application alone.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "quarantine_xdg",
        kind: Kind::Enum,
        default: "off",
        help: "Keep what the session writes out of the configuration of a desktop the user already logs into, in a directory of Selkies' own, selkies/quarantine under the user's XDG_STATE_HOME, kept for the next session; HOME stays the user's either way. \"targeted\" moves only what Selkies writes for the desktop: the GTK settings.ini, the file manager's desktop entries and folder handler in mimeapps.list, the openbox or labwc theme and rc.xml, and an X11 density, which the session reads beneath the user's own configuration through XDG_CONFIG_DIRS and XDG_DATA_DIRS, while its applications keep the user's XDG homes and profiles; on a session bus of its own (selkies session without --host) the settings daemons, dconf and xfconfd, keep GSettings and XFCE's settings in the quarantine too, starting from the user's, so the theme and density reach GNOME, MATE, and XFCE sessions there; what would still land in the user's own configuration (the gtk.css accent import, lxqt.conf, and GSettings and xfconf on the host's bus) is not written, a density reaching those desktops through the X resources alone. \"full\" moves the session's XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_STATE_HOME, and XDG_CACHE_HOME there, the applications' profiles and GSettings included, reading the user's own configuration and data beneath them. \"off\" writes into the user's XDG homes, as a container's session does. selkies session and a bare selkies default to \"targeted\"; the server run alone, as the container images run it, to \"off\".",
        env_vars: &[],
        allowed: &["off", "targeted", "full"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "app_logs",
        kind: Kind::Bool,
        default: "True",
        help: "Keep the error output of the applications the session starts (the window manager's autostart and the programs its menus launch, and the desktop session selkies session starts) in Selkies' own log stream, the container log; false sends their output to /dev/null instead. Selkies' own log (the server, the window manager, and the desktop shell) is kept either way, and the applications the shell's start menu or file manager open discard theirs already.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wm_maximize",
        kind: Kind::Bool,
        default: "True",
        help: "Maximize the application's top-level windows as they open while the session is the application alone, and as the session switches to it tile the four used last and stack any more above them in a cascade of equal windows; an rc.xml application rule that sets maximized wins. Locked on (true|locked), for a kiosk, the application alone keeps those windows maximized on every virtual desktop whatever a rule says: switching to it maximizes each, and no request from the application or the user unmaximizes, minimizes, tiles, shades, moves, resizes, or sends one to another desktop, their frames losing the minimize and maximize buttons; fullscreen is let through. Pair it with --desktop=false|locked so the session cannot switch to the desktop.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wm_decorations",
        kind: Kind::Bool,
        default: "True",
        help: "Frame windows with the window manager's title bar and border; false frames none, as openbox's decor rule set to no does for every window. Windows that draw their own title bar keep it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wm_buttons",
        kind: Kind::Str,
        default: "minimize,maximize,close",
        help: "The buttons the window manager's title bars show, a comma-separated list of minimize, maximize, and close, or none for no buttons.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wm_menus",
        kind: Kind::Bool,
        default: "True",
        help: "Let the mouse open the window manager's menus: the root menu, the window list, and the window menu. False takes those bindings away and stops the window manager from reading the user's rc.xml, menu.xml, and key bind overrides, only the system's.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wm_keybinds",
        kind: Kind::Bool,
        default: "True",
        help: "Keep the key binds that close or kill a window, open a menu, or start a program. False takes them away and stops the window manager from reading the user's rc.xml, menu.xml, and key bind overrides, only the system's.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "app_wayland_display",
        kind: Kind::Str,
        default: "",
        help: "Wayland socket where applications run — the target for input injection and clipboard — when it differs from the pixelflux capture compositor (e.g. a nested session that pixelflux captures). Empty auto-detects the nested compositor socket in XDG_RUNTIME_DIR, falling back to the capture compositor when nothing is nested, or when several are and none can be told apart; none keeps the capture compositor whatever else listens there, such as the desktop of the user the server runs as.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vm_controls",
        kind: Kind::Bool,
        default: "False",
        help: "Offer the primary display's page a Virtual Machine panel with Ctrl+Alt+Del, which a browser's own system keeps, and the machine's reset and power button, both behind a question. selkies qemu turns it on where it has QEMU's QMP socket (--qmp), and --vm-controls=false takes it away again; no other session has a machine to press them on. A viewer's page and a second display's are refused.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "physical_keys",
        kind: Kind::Bool,
        default: "False",
        help: "On a Wayland session, type with the keys the keyboard layout has and never bind a character to a spare one, for a program that passes on the key it gets and not the character: the display of a virtual machine, which selkies qemu sets this for. A character without a key of its own is typed with a dead key (ê), a Hangul syllable with the keys it is made of on a Korean keyboard, or on the key it has on a US keyboard, and is left out where none spells it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "computer_use_bind",
        kind: Kind::Str,
        default: "",
        help: "Serve Computer Use on a plain-HTTP listener of its own instead of the server's listeners, at the paths pixelflux's own server answered (/computer-use, /record_start, /record_stop, /record_status), on comma-separated entries: a bare port listens on the loopback addresses only, which every account on the host can reach, host:port names the address to listen on (0.0.0.0:9500,[::]:9500 accepts connections on every interface). A caller drives the desktop with this user's full authority, so nothing is served without --computer-use-token.",
        env_vars: &["PIXELFLUX_CU"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "computer_use_token",
        kind: Kind::Str,
        default: "",
        help: "Bearer token every Computer Use request has to carry (Authorization: Bearer <token>), the only credential Computer Use takes. Setting it serves /api/computer-use on the server's listeners, under the route prefix, where /api/recording takes it too and nothing else does, with /computer-use, /record_start, /record_stop, and /record_status kept beside them; --computer-use-bind serves those four on a listener of its own instead; PIXELFLUX_CU_TOKEN alone does the same. Empty leaves Computer Use off.",
        env_vars: &["PIXELFLUX_CU_TOKEN"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: true,
    },
    SettingDef {
        name: "agent_screen",
        kind: Kind::Str,
        default: "",
        help: "Size WxH (e.g. \"1920x1080\", rounded down to even) of a screen beside the user's own that no page is sent, for programs a script puts there. It stays as it is when the browser is resized. X11 alone, on an X server that can add an output, as the images' can. Computer Use works on it with a pointer and a keyboard of its own, which stay on the X server once made: from then on Chromium and Electron before 160 take no keys from the user. An open menu of Chrome or of a Qt program there holds the user's pointer too, until it is closed. Under --wm, the title bar's menu sends a window there, and the window list brings it back. It takes the place of one display of max_displays. Empty (default) makes none.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "wayland_host_display",
        kind: Kind::Str,
        default: "",
        help: "Wayland socket of a compositor that already runs, such as the $WAYLAND_DISPLAY of a GNOME, KDE, or labwc session, to capture and drive in place of one that Selkies starts. Takes wayland=true and does nothing without it. Selkies uses the compositor's own protocols for capture and input where it has them, and xdg-desktop-portal on the session bus for what it lacks; GNOME then asks once, on the machine's own screen, whether Selkies may have it. Empty (default) starts Selkies' own compositor.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_url",
        kind: Kind::Str,
        default: "",
        help: "VNC server whose screen the primary display streams in place of this host's desktop, as a virtual machine's console before its system runs: tcp://host[:port] or vnc://host[:port], port 5900 where none is given, or ws://host[:port]/path for one behind a WebSocket, wss:// for one over TLS. The keyboard, the pointer, the clipboard's text, and the display's size then go to it and never to this host's desktop, on every transport alike; there is one display, and gamepads, MIDI devices, audio, and files stay this host's. Only wss:// and a server with VeNCrypt and a certificate encrypt the connection, so any other past a network someone else reads belongs behind a tunnel. Empty streams this host's desktop.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_password",
        kind: Kind::Str,
        default: "",
        help: "Password for the server vnc_url names, where it asks for one.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_username",
        kind: Kind::Str,
        default: "",
        help: "User name for the server vnc_url names, where it asks for one beside the password. A server is given the two over TLS alone, once its certificate was checked, so with one set only wss:// or a server with VeNCrypt and a certificate is taken, unless vnc_weak_login is on.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_certificate",
        kind: Kind::Str,
        default: "",
        help: "SHA-256 fingerprint of the one certificate the server vnc_url names may show, 64 hexadecimal digits with or without colons, for a server that signed its own: a refused certificate is logged with its fingerprint. With one set, nothing is sent to a server that does not encrypt with it. The word trusted in its place asks for the same encryption with a certificate for the host in vnc_url that leads to a root this host trusts. Empty, such a certificate is taken where the server offers one, and a server without one is spoken to in the clear, with a warning in the log where it is given the password so; a session that was encrypted is not gone on with in the clear.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_keyboard_layout",
        kind: Kind::Str,
        default: "us",
        help: "Keyboard layout of the machine vnc_url names, by its XKB name, as de or ch(fr). A virtual machine is given the keys of a keyboard and reads them with the layout its system is set to, so each character goes to it by the key, the Shift, and the AltGr it has on this layout, with the key's number where the server takes one (QEMU's extended key event) and by the character alone where it does not. The page's keyboard may have any layout. Read on a Linux host; elsewhere the machine is typed on as on a US keyboard.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "vnc_weak_login",
        kind: Kind::Bool,
        default: "False",
        help: "Give vnc_username and vnc_password to a server that does not encrypt the connection, by the login it has for them: Diffie-Hellman (security type 30, as macOS Screen Sharing has it) or MS-Logon II (type 113, on Windows). Neither has the server prove who it is, so whoever answers in its place gets both, and with MS-Logon II so does whoever reads the connection; all that follows is in the clear. For a server that has nothing better, within a tunnel or a network nobody else is on. A server with VeNCrypt and a certificate is still taken that way, and one that was is not gone on with in the clear, but on the first connection someone between can hide that it has it: vnc_certificate rules that out, and this setting with it. Within wss:// both logins are taken without this.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "recording_socket",
        kind: Kind::Str,
        default: "",
        help: "Unix socket path of the recording tap ('' = off): each program that connects gets the encoded video as it is streamed, Annex B for H.264 and H.265, OBUs for AV1, and IVF for VP8 and VP9. Nothing comes while the encoder is jpeg, and there is none on Windows.",
        env_vars: &["PIXELFLUX_RECORDING_SOCKET"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "file_manager_path",
        kind: Kind::Str,
        default: "~/Desktop",
        help: "Directory for client file transfers in every streaming mode: uploads land here and the file-browser/download API serves it (created at startup if missing).",
        env_vars: &["FILE_MANAGER_PATH"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "watermark_path",
        kind: Kind::Str,
        default: "",
        help: "Absolute path to the watermark PNG file.",
        env_vars: &["WATERMARK_PNG"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "watermark_location",
        kind: Kind::Int,
        default: "-1",
        help: "Where the image of watermark_path is drawn: 1 top left, 2 top right, 3 bottom left, 4 bottom right, 5 middle, 6 moving about the screen. With any other value, as the default is, it stays at the top left.",
        env_vars: &["WATERMARK_LOCATION"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "wayland_socket_index",
        kind: Kind::Int,
        default: "-1",
        help: "Socket the built-in Wayland compositor listens on, by index (0 for wayland-0), where no other compositor holds it; -1 takes the first free from wayland-1.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(-1.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "rtc_config_json",
        kind: Kind::Str,
        default: "/tmp/rtc.json",
        help: "JSON file with the WebRTC configuration to use, in place of every other STUN and TURN setting but a working enable_cloudflare_turn. It is read as WebRTC starts, and from then on again whenever it changes. Root or the server's user must own it, no one else may write to it, and it may not be a symbolic link; on Windows no other account may read it either. On Windows the default is rtc.json in %LOCALAPPDATA%\\Selkies.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "turn_rest_uri",
        kind: Kind::Str,
        default: "",
        help: "Address of a TURN REST API service, as http://localhost:8008, asked as WebRTC starts and every minute from then on. Where it answers, turn_host, the TURN credentials, and stun_host are not used.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_rest_api_key",
        kind: Kind::Str,
        default: "",
        help: "API key to pass to the TURN REST API service It goes in the address, as the query parameters key and api.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_rest_username",
        kind: Kind::Str,
        default: "",
        help: "User name given to the TURN REST API service, in the header turn_rest_username_auth_header names and as the query parameter username, and put in the credentials turn_shared_secret makes; a colon in it becomes a hyphen. Empty (default) is 'selkies'.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_rest_username_auth_header",
        kind: Kind::Str,
        default: "x-auth-user",
        help: "Header to pass user to TURN REST API service",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_rest_protocol_header",
        kind: Kind::Str,
        default: "x-turn-protocol",
        help: "Header to pass desired TURN protocol to TURN REST API service",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_rest_tls_header",
        kind: Kind::Str,
        default: "x-turn-tls",
        help: "Header to pass TURN (D)TLS usage to TURN REST API service",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_host",
        kind: Kind::Str,
        default: "staticauth.openrelay.metered.ca",
        help: "TURN host when generating RTC config from shared secret or using long-term credentials, IPv6 addresses must be enclosed with square brackets such as [::1]",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_host_command",
        kind: Kind::Str,
        default: "",
        help: "Shell command that prints the TURN host, run each time the WebRTC transport starts ('' = off), for an address that is known only then; without an answer within 10 seconds, the TURN host as set is used. The container images set it to start their embedded TURN server.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "turn_port",
        kind: Kind::Int,
        default: "443",
        help: "TURN port when generating RTC config from shared secret or using long-term credentials",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_protocol",
        kind: Kind::Str,
        default: "udp",
        help: "Protocol the browser and the server reach the TURN server by (\"udp\" or \"tcp\"), set to \"tcp\" without the quotes if \"udp\" is blocked on the network, \"udp\" is otherwise strongly recommended",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_tls",
        kind: Kind::Bool,
        default: "False",
        help: "Reach the TURN server over TLS, which takes turn_protocol=tcp and a certificate there that is valid for turn_host. With udp, the server's own side of a connection gets no relay.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_shared_secret",
        kind: Kind::Str,
        default: "openrelayprojectsecret",
        help: "Shared TURN secret used to generate HMAC credentials, also requires --turn-host and --turn-port",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_username",
        kind: Kind::Str,
        default: "",
        help: "Legacy non-HMAC TURN credential username, also requires --turn-host and --turn-port",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "turn_password",
        kind: Kind::Str,
        default: "",
        help: "Legacy non-HMAC TURN credential password, also requires --turn-host and --turn-port",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "stun_host",
        kind: Kind::Str,
        default: "stun.l.google.com",
        help: "STUN host for NAT hole punching with WebRTC, such as your own in a network without internet; the public ones of Google and Cloudflare stay in the list behind it unless rtc_config_json names others. Defaults to \"stun.l.google.com\"",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "stun_port",
        kind: Kind::Int,
        default: "19302",
        help: "Port of stun_host.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_public_ip",
        kind: Kind::Str,
        default: "",
        help: "Public IP address(es) to advertise in WebRTC host ICE candidates, for a host behind static 1:1 NAT such as a cloud instance whose private address maps to a fixed public/elastic IP with the WebRTC UDP ports forwarded. Accepts one or more addresses (comma- or space-separated): the first of each family replaces the private address of host candidates in that family, while server-reflexive (STUN) and relay (TURN) candidates are left untouched so hole-punching and TURN fallback still work. A host published at more than one public address lists each: a page whose signaling request named another listed address in its Host header is told that one instead, so its media enters where the page did; every entry must forward the same ICE ports. Empty (default) keeps the gathered addresses unchanged.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_ignore_interfaces",
        kind: Kind::Str,
        default: "docker0, br-*",
        help: "Network interfaces whose addresses WebRTC leaves out of its host ICE candidates and binds no mux port on, comma- or space-separated; an entry ending in an asterisk names every interface whose name begins with the rest. The default leaves out Docker's bridges, docker0 and the br- bridge of each network created beside it: the host reaches its other networks from such a bridge only through the NAT Docker installs, which rewrites the source address and port of every check the server sends from the bridge address, so a client paired with it meets the server at an address and port it was never offered, outside webrtc_port_range or the mux port. Another runtime's NAT bridge, such as libvirt's virbr0, is added the same way. A container's own interface is not among them. A client that reaches the server only through such a bridge, as on a Docker internal network, and a host whose own network rides a bridge of one of these names need a list without it; \"none\" gathers on every interface. On Windows an interface is named as the network connections show it, the list is comma-separated alone, and the default leaves out \"vEthernet (Default Switch)\", \"vEthernet (WSL*\", and \"vEthernet (nat)\".",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_port_range",
        kind: Kind::Str,
        default: "",
        help: "Inclusive UDP port range \"min-max\" (e.g. \"50000-50100\") that the local sockets behind direct WebRTC host ICE candidates bind into, for scheduler-managed deployments that allot each session a small firewalled window. Both bounds must lie within 1024-65535; a malformed or out-of-range value is refused, and the server does not start, in any mode. Distinct from TURN_MIN_PORT/TURN_MAX_PORT, which confine the TURN relay allocation on the TURN server. Empty (default) keeps ephemeral OS-assigned ports.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_udp_mux_port",
        kind: Kind::Int,
        default: "0",
        help: "Single UDP port every WebRTC session shares for its host ICE candidates (UDPMUX): bound once on each host address as the webrtc mode starts, with sessions told apart by their ICE username fragment, so one forwarded port (e.g. \"-p 59000:59000/udp\") serves any number of sessions. STUN server-reflexive discovery rides the same port; TURN relay and mDNS sockets stay separate, and webrtc_port_range is unused. 0 (default) gives each session sockets of its own.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_tcp_mux_port",
        kind: Kind::Int,
        default: "0",
        help: "Single TCP port on which the server accepts ICE-TCP connections (TCPMUX), advertised as a passive TCP host candidate on each host address next to the UDP ones, so a client on a network that blocks UDP still connects; UDP is preferred whenever it works. It may equal the UDP mux port, and a port firewalls pass, such as 443, is the usual choice for a public deployment. 0 (default) offers no TCP candidates.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(0.0),
        max: Some(65535.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_ice_lite",
        kind: Kind::Bool,
        default: "False",
        help: "Run the server's ICE agent as ICE-lite: it offers host candidates only, takes the controlled role, and answers the client's connectivity checks instead of sending its own, which suits a server whose host candidates are reachable as advertised (a public address, a static 1:1 NAT with webrtc_public_ip, or forwarded mux ports). STUN and TURN are then unused by the server itself; clients still receive them for candidates of their own.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_cloudflare_turn",
        kind: Kind::Bool,
        default: "False",
        help: "Take the STUN and TURN servers from Cloudflare's TURN service, ahead of every other setting for them, rtc_config_json included. Needs cloudflare_turn_token_id and cloudflare_turn_api_token; where one is missing or the service does not answer as WebRTC starts, the others are used.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "cloudflare_turn_token_id",
        kind: Kind::Str,
        default: "",
        help: "The Cloudflare TURN App token ID.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "cloudflare_turn_api_token",
        kind: Kind::Str,
        default: "",
        help: "The Cloudflare TURN API token.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: false,
    },
    SettingDef {
        name: "app_wait_ready",
        kind: Kind::Bool,
        default: "False",
        help: "Wait for the file that app_ready_file names before the server starts. Until it is there, no port is open.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "app_ready_file",
        kind: Kind::Str,
        default: "/tmp/selkies-appready",
        help: "File set by sidecar used to indicate that app is initialized and ready. On Windows the default is appready in %LOCALAPPDATA%\\Selkies.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "uinput_mouse_socket",
        kind: Kind::Str,
        default: "",
        help: "On an X11 session, Unix datagram socket of a helper that moves a uinput mouse, which then gets the pointer's relative moves, its buttons, and its wheel; absolute moves stay with the X server. Empty (default) sends everything through the X server. No effect on Wayland or Windows.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "js_socket_path",
        kind: Kind::Str,
        default: "",
        help: "Directory for the Selkies Input Interposer sockets (selkies_js{0-3}.sock, selkies_event{1000-1003}.sock). Empty uses XDG_RUNTIME_DIR, the session's private directory, and where that is unset /tmp/selkies-<uid>, made for the user alone (mode 0700, refused otherwise); the interposer looks in the same place.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "webcam_socket_path",
        kind: Kind::Str,
        default: "",
        help: "Directory for the Selkies V4L2 Interposer webcam socket (selkies_webcam0.sock). Empty uses XDG_RUNTIME_DIR, the session's private directory, and where that is unset /tmp/selkies-<uid>, made for the user alone (mode 0700, refused otherwise); the interposer looks in the same place. No effect on Windows.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "webcam_width",
        kind: Kind::Int,
        default: "1280",
        help: "Width of the virtual webcam device, which the page also asks the browser's camera for; frames of another size are scaled and letterboxed to fit. A larger picture shares webcam_max_bitrate, so raise that with it.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_height",
        kind: Kind::Int,
        default: "720",
        help: "Height of the virtual webcam device, which the page also asks the browser's camera for; frames of another size are scaled and letterboxed to fit.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_pixel_format",
        kind: Kind::Str,
        default: "auto",
        help: "Pixel format of the virtual webcam device. \"auto\" follows the uplink: a browser sending JPEG (no WebCodecs) gets an MJPEG device that carries its frames as received, any other uplink an I420 device, and a later uplink of the other kind re-creates the device for itself while no application is reading it. Or pin \"I420\" (planar 4:2:0, the browsers' preference), \"NV12\", \"YUYV\", or \"MJPEG\", which is then kept whatever arrives. No effect on Windows.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_encoder",
        kind: Kind::Enum,
        default: "auto",
        help: "Codec clients encode the webcam uplink with. Over WebSockets \"auto\" runs the measured ladder (H.264, else VP8, then VP9, AV1, and H.265 where the engine encodes them, JPEG when none keeps up) on engines that stream camera frames through MediaStreamTrackProcessor, and JPEG on the `<video>`-element path (Firefox): its software encoders can hold the camera rate while costing a full core, which no client-side probe can price. A codec name runs that one codec on every path, trading client CPU for a fraction of the uplink bandwidth, still falling to JPEG where it cannot keep up or encodes the wrong colors; \"mjpeg\" pins JPEG everywhere. Over WebRTC the browser sends its camera as the named codec when the answer negotiated it, and otherwise, as for \"auto\" and \"mjpeg\", as the first codec negotiated. Clients may override per user unless the value is locked.",
        env_vars: &[],
        allowed: &["auto", "h264", "h265", "vp8", "vp9", "av1", "mjpeg"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_max_bitrate",
        kind: Kind::Int,
        default: "2500",
        help: "Ceiling, in kilobits per second (kbps), on the camera a browser sends. Over WebRTC it is the b=AS and x-google-max-bitrate lines of the offer's webcam section, which bound the browser's send rate whatever its bandwidth estimate allows; over WebSockets the page's WebCodecs encoder targets it and its send queue is sized by it, while the JPEG fallback, used where no codec keeps up, sends whole frames at the camera's rate. On a narrow client uplink a lower ceiling leaves room for the microphone and for the feedback the display's stream relies on.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(50.0),
        max: Some(300000.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webcam_device",
        kind: Kind::Str,
        default: "auto",
        help: "Also mirror the webcam into a v4l2loopback kernel device, which applications find without the V4L2 Interposer: \"auto\" uses the first v4l2loopback output device found (typically a desktop host or privileged container), a path such as \"/dev/video10\" uses that device, and \"false\" never does. The interposer socket is always served. No effect on Windows.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "uinput_gamepad",
        kind: Kind::Str,
        default: "auto",
        help: "Register gamepads as kernel devices through /dev/uinput, which applications (Steam, Proton, in-desktop browsers) find without the Input Interposer or fake-udev: \"auto\" does so only where the interposer is not configured for the session and /dev/uinput is writable — typically a desktop host rather than a container — while \"true\" always attempts it and \"false\" never does. No effect on Windows, where gamepad_driver decides.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    #[cfg(not(feature = "gamepad-driver"))]
    SettingDef {
        name: "gamepad_driver",
        kind: Kind::Enum,
        default: "none",
        help: "The driver that makes the gamepads on Windows, which has none of its own for it: \"none\" leaves the host without gamepads, which the page says, and \"vigembus\" uses ViGEmBus where it is installed, a kernel driver nobody maintains any more, so a defect in it is one of the whole machine. Selkies neither brings it nor uses it unasked where it is installed. No effect elsewhere.",
        env_vars: &[],
        allowed: &["none", "vigembus"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    #[cfg(feature = "gamepad-driver")]
    super::OWN_GAMEPAD_DRIVER,
    SettingDef {
        name: "publish_input_devices",
        kind: Kind::Bool,
        default: "False",
        help: "Mirror the session keyboard and pointer onto input devices applications can read, for the few that enumerate evdev instead of the display server (fullscreen games, remappers). The desktop is driven by the compositor's virtual keyboard or XTEST either way, so this adds a copy of each event and never carries it; it costs a kernel device where /dev/uinput is writable, else an Input Interposer one. No effect on Windows, under wayland_host_display, or with vnc_url.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "secure_desktop",
        kind: Kind::Bool,
        default: "False",
        help: "On Windows, show the lock screen and the prompts for administrator rights and let those who drive the session answer them, and let a controller press Ctrl+Alt+Del. It takes the service (selkies service install) and counts only among its arguments: the service then starts a helper that runs as SYSTEM beside the server, which keeps the user's rights. Who controls the session can then approve a prompt as the person at the keyboard can, and so can any program that runs as the signed-in user, by way of the server: with an administrator signed in, prompts then hold back no program of theirs. No effect elsewhere.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "privacy_screen",
        kind: Kind::Bool,
        default: "False",
        help: "On Windows, while a page streams, keep the host's monitors black and leave its own keyboard and mouse without effect, so that nobody beside it reads or disturbs the session. Ctrl+Alt+Del always gets through there, and all of it ends with the last page or the server. A touchscreen or a pen of the host's still works, and what Windows puts above every window is shown: the lock screen, prompts for administrator rights, the Start menu, and notifications. It takes Windows 10 version 2004 or later; where Windows refuses, the log says so and the session is streamed in sight. No effect elsewhere.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "gpu_id",
        kind: Kind::Str,
        default: "",
        help: "GPU ID for hardware video encoders: selects /dev/dri/renderD{128 + n} and the GPU-stats index. Empty (default) sets no explicit pick, encoding on ID 0 — the first GPU — or on the GPU chosen by --auto-gpu; -1 disables hardware encoding. Ignored when --encode-dri specifies a device path. On Windows it is the number of the graphics adapter in the order the system lists them.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "congestion_control",
        kind: Kind::Bool,
        default: "True",
        help: "Adapt a display's video rate to what its path carries, a CBR display's below the bitrate the client chose: over WebRTC from the transport-wide-cc receiver feedback (loss, and one-way delay standing past the path's own), over WebSockets from the queue a display's frame round trip shows past the path's own and its jitter. A stall, the path holding the stream a second or more and then delivering it at once, cuts the rate only until round trips are back at the path's own, which return it to the rate before the stall. A still screen whose rate was cut is padded up to that rate, so the path is tested and the rate climbs back without the screen moving; a probe that meets a queue waits 15 s before the next, longer each time one does. A page keeps the rate its display held for 10 s, and a restarted server starts that page's stream there, for a day or until the user sets a bitrate. In CRF rate-control mode the same steer sets the encoder's peak, where CBR's is its target, which the chosen bitrate does not move: the stream opens capped at the page's remembered rate, else 4000 kbps, and a still CRF screen is padded as a cut CBR one is, so its path is read before the next change of the screen is coded under the peak, as far as the rate at which the largest frame the stream has sent of late (key frames aside) would leave on every frame, within the video_bitrate range's high end: a display whose changes outgrow that takes a few of them to reach the peak they need. A peak a queue has shown its path is padded again only once content has filled it, and a page keeps only such a peak for its next stream; the CRF picks the picture wherever the path carries it. Software H.264 (x264), VP8 and VP9 (libvpx), AV1 (SVT-AV1), and NVENC take the peak and code as an uncapped CRF until the CRF's own output overflows it, then hold to it, x264 and SVT-AV1 by raising their quality index and libvpx and NVENC by switching to their constant rate at the peak, never finer than the CRF, until the content fits under it again, when the blocks they coded under it are coded again at the CRF, a share a frame within the peak; x265, VA-API, OpenH264, kvazaar, and Media Foundation have no capped CRF, so their CRF displays run unsteered at their CRF, as do the V4L2 M2M and Tegra encoders, which have no CRF and run at the chosen bitrate. False holds the chosen bitrate whatever the path carries, so a path slower than it lags or drops frames, and leaves a CRF stream uncapped.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "audio_channels",
        kind: Kind::Int,
        default: "2",
        help: "Channels of the session's sound: 1 for mono, 2 for stereo (the default), 6 for 5.1, or 8 for 7.1. With any other number there is no sound.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_resize",
        kind: Kind::Bool,
        default: "True",
        help: "Size the primary display to the browser's window, or to the size its user picks. False leaves it at the size the desktop has and takes none from a page. A second display follows its own window either way.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_cursors",
        kind: Kind::Bool,
        default: "True",
        help: "Enable passing remote cursors to client",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "debug_cursors",
        kind: Kind::Bool,
        default: "False",
        help: "Enable cursor debug logging",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "cursor_size",
        kind: Kind::Int,
        default: "-1",
        help: "Cursor size in points at 96 DPI (scaled with the session DPI) for the X11 server cursor and the Wayland compositor cursor theme; -1 leaves an X11 session the size its applications choose, and is 24 on Wayland. Independent of it, remote-cursor capture delivers an application's own cursor whole up to 128 points, the most a browser shows as a cursor, and a size set here beyond that raises the cap with it.",
        env_vars: &["XCURSOR_SIZE"],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "enable_webrtc_statistics",
        kind: Kind::Bool,
        default: "False",
        help: "Enable WebRTC Statistics CSV dumping to the directory --webrtc-statistics-dir with filenames selkies-stats-video-[timestamp].csv and selkies-stats-audio-[timestamp].csv",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "webrtc_statistics_dir",
        kind: Kind::Str,
        default: "/tmp",
        help: "Directory to save WebRTC Statistics CSV from client with filenames selkies-stats-video-[timestamp].csv and selkies-stats-audio-[timestamp].csv. On Windows the default is statistics in %LOCALAPPDATA%\\Selkies.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus",
        kind: Kind::Bool,
        default: "False",
        help: "Serve Pelorus, its page under /pelorus/ and its API under /api/pelorus: the desktop described as text (windows, their controls, and where to click them) and the actions on it, for an agent or a script. A caller there holds what the session's user holds, so it takes a controller's credential: in secure mode a controller's session token or the master token, as every other API route does. Locked (true|locked), the agent's model is the one these settings name and nothing of it is configured or shown in a browser.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_mcp",
        kind: Kind::Bool,
        default: "False",
        help: "With pelorus, serve its tools to agents that bring their own model, over the Model Context Protocol (Streamable HTTP) at /api/pelorus/mcp. Each agent takes a credential of its own, made and revoked in Pelorus's settings or at /api/pelorus/agents, which opens this route alone and lets it look, or look and act. Commands still take command_enabled.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_provider",
        kind: Kind::Enum,
        default: "anthropic",
        help: "Whose API the Pelorus agent's model is asked through: anthropic (the Messages API), or one of the others, each through its OpenAI-compatible chat completions endpoint at its own public address; ollama, lmstudio, and llamacpp are local servers at their usual addresses, http://localhost:11434/v1, http://localhost:1234/v1, and http://localhost:8080/v1, the last of which is also the default port of Selkies, so move one of the two; and custom is any other such server, named by pelorus_endpoint.",
        env_vars: &[],
        allowed: &[
            "anthropic",
            "openai",
            "gemini",
            "openrouter",
            "groq",
            "mistral",
            "deepseek",
            "xai",
            "together",
            "fireworks",
            "cerebras",
            "ollama",
            "lmstudio",
            "llamacpp",
            "custom",
        ],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_endpoint",
        kind: Kind::Str,
        default: "",
        help: "Base URL of the model API the Pelorus agent calls, without /v1 for anthropic and with it for the others, as http://localhost:11434/v1. Empty takes the provider's own; custom has none and needs one named.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_model",
        kind: Kind::Str,
        default: "",
        help: "Model the Pelorus agent runs on; empty for the provider's default, which only anthropic has (claude-opus-5-5): every other provider needs one named.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_api_key",
        kind: Kind::Str,
        default: "",
        help: "API key the Pelorus agent sends to its model API.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: true,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_vision",
        kind: Kind::Bool,
        default: "False",
        help: "Whether the Pelorus agent's model takes images, which gives it the screenshot tool for what applications do not describe as text.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_effort",
        kind: Kind::Enum,
        default: "default",
        help: "How much the Pelorus agent's model reasons per step: low is the fastest and cheapest, and default, which sends nothing of it, leaves it to the model. Anthropic's current models take every step, and older ones are not sent it; the other providers are sent low, medium, or high, high also for xhigh and max, and one whose model does not reason may refuse the request.",
        env_vars: &[],
        allowed: &["default", "low", "medium", "high", "xhigh", "max"],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "pelorus_max_steps",
        kind: Kind::Int,
        default: "50",
        help: "Most model turns one Pelorus agent run may take before it is stopped.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(500.0),
        default_value: None,
        sensitive: false,
        client_excluded: true,
    },
    SettingDef {
        name: "enable_metrics_http",
        kind: Kind::Bool,
        default: "False",
        help: "Enable the Prometheus endpoint, /api/metrics.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "backpressure_queue_size",
        kind: Kind::Int,
        default: "120",
        help: "Audio capture broadcast queue depth in packets, clamped to 1-65536 and rounded up to a power of two; lagging receivers lose overwritten packets. Applies to audio in every streaming mode, not to video. Higher values tolerate longer consumer stalls at the cost of latency.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: Some(1.0),
        max: Some(100000.0),
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "allowed_origins",
        kind: Kind::Str,
        default: "",
        help: "Comma-separated browser Origins allowed to open the stream, over WebSockets or WebTransport, and to change anything through the API, so that another site's page cannot use the login your browser holds. Empty (default) allows only same-origin plus non-browser clients that send no Origin; use '*' to allow any origin.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
    SettingDef {
        name: "frame_ancestors",
        kind: Kind::Str,
        default: "'self'",
        help: "Comma-separated pages allowed to show the client in a frame, sent as the Content-Security-Policy frame-ancestors directive: 'self' (the default, also what an empty value means) for this server's own origin, origins such as https://portal.example.com for a platform embedding the desktop from another, * for any page, or 'none' for no frame at all. A page the list does not name gets an empty frame, so it cannot lay the session under clicks meant for itself.",
        env_vars: &[],
        allowed: &[],
        value_range: None,
        min: None,
        max: None,
        default_value: None,
        sensitive: false,
        client_excluded: false,
    },
];

/// One typed reader per setting, named as the setting is; a bool carries its lock.
impl Settings {
    pub fn addr(&self) -> &str {
        self.str_value("addr")
    }

    pub fn public(&self) -> BoolSetting {
        self.bool_setting("public")
    }

    pub fn port(&self) -> i64 {
        self.int_value("port")
    }

    pub fn unix_socket(&self) -> &str {
        self.str_value("unix_socket")
    }

    pub fn web_root(&self) -> &str {
        self.str_value("web_root")
    }

    pub fn audio_enabled(&self) -> BoolSetting {
        self.bool_setting("audio_enabled")
    }

    pub fn microphone_enabled(&self) -> BoolSetting {
        self.bool_setting("microphone_enabled")
    }

    pub fn gamepad_enabled(&self) -> BoolSetting {
        self.bool_setting("gamepad_enabled")
    }

    pub fn webcam_enabled(&self) -> BoolSetting {
        self.bool_setting("webcam_enabled")
    }

    pub fn midi_enabled(&self) -> BoolSetting {
        self.bool_setting("midi_enabled")
    }

    pub fn video_on_start(&self) -> BoolSetting {
        self.bool_setting("video_on_start")
    }

    pub fn audio_on_start(&self) -> BoolSetting {
        self.bool_setting("audio_on_start")
    }

    pub fn microphone_on_start(&self) -> &str {
        self.str_value("microphone_on_start")
    }

    pub fn webcam_on_start(&self) -> &str {
        self.str_value("webcam_on_start")
    }

    pub fn gamepad_on_start(&self) -> BoolSetting {
        self.bool_setting("gamepad_on_start")
    }

    pub fn enable_clipboard(&self) -> &str {
        self.str_value("enable_clipboard")
    }

    pub fn command_enabled(&self) -> BoolSetting {
        self.bool_setting("command_enabled")
    }

    pub fn apps_repo_folder(&self) -> &str {
        self.str_value("apps_repo_folder")
    }

    pub fn apps_catalog(&self) -> &str {
        self.str_value("apps_catalog")
    }

    pub fn webrtc_pacer(&self) -> BoolSetting {
        self.bool_setting("webrtc_pacer")
    }

    pub fn file_transfers(&self) -> &[String] {
        self.list_value("file_transfers")
    }

    pub fn file_dialogs(&self) -> BoolSetting {
        self.bool_setting("file_dialogs")
    }

    pub fn printing_enabled(&self) -> BoolSetting {
        self.bool_setting("printing_enabled")
    }

    pub fn print_spool_path(&self) -> &str {
        self.str_value("print_spool_path")
    }

    pub fn print_queue_name(&self) -> &str {
        self.str_value("print_queue_name")
    }

    pub fn file_transfer_limit_mbps(&self) -> f64 {
        self.float_value("file_transfer_limit_mbps")
    }

    pub fn audit_webhook_url(&self) -> &str {
        self.str_value("audit_webhook_url")
    }

    pub fn audit_webhook_token(&self) -> &str {
        self.str_value("audit_webhook_token")
    }

    pub fn audit_webhook_timeout(&self) -> f64 {
        self.float_value("audit_webhook_timeout")
    }

    pub fn framerate(&self) -> (Num, Num) {
        self.range_value("framerate")
    }

    pub fn video_crf(&self) -> (Num, Num) {
        self.range_value("video_crf")
    }

    pub fn video_bitrate(&self) -> (Num, Num) {
        self.range_value("video_bitrate")
    }

    pub fn rate_control_mode(&self) -> &str {
        self.str_value("rate_control_mode")
    }

    pub fn enable_rate_control(&self) -> BoolSetting {
        self.bool_setting("enable_rate_control")
    }

    pub fn keyframe_interval(&self) -> f64 {
        self.float_value("keyframe_interval")
    }

    pub fn video_min_qp(&self) -> i64 {
        self.int_value("video_min_qp")
    }

    pub fn video_max_qp(&self) -> i64 {
        self.int_value("video_max_qp")
    }

    pub fn audio_frame_duration_ms(&self) -> &str {
        self.str_value("audio_frame_duration_ms")
    }

    pub fn audio_target_buffer_ms(&self) -> &str {
        self.str_value("audio_target_buffer_ms")
    }

    pub fn audio_codec(&self) -> &str {
        self.str_value("audio_codec")
    }

    pub fn audio_bitrate(&self) -> &str {
        self.str_value("audio_bitrate")
    }

    pub fn audio_redundancy(&self) -> BoolSetting {
        self.bool_setting("audio_redundancy")
    }

    pub fn audio_redundancy_distance(&self) -> i64 {
        self.int_value("audio_redundancy_distance")
    }

    pub fn manual_resolution(&self) -> BoolSetting {
        self.bool_setting("manual_resolution")
    }

    pub fn manual_width(&self) -> i64 {
        self.int_value("manual_width")
    }

    pub fn manual_height(&self) -> i64 {
        self.int_value("manual_height")
    }

    pub fn resize_min_short_side(&self) -> i64 {
        self.int_value("resize_min_short_side")
    }

    pub fn scaling_dpi(&self) -> &str {
        self.str_value("scaling_dpi")
    }

    pub fn force_aligned_resolution(&self) -> BoolSetting {
        self.bool_setting("force_aligned_resolution")
    }

    pub fn enable_binary_clipboard(&self) -> BoolSetting {
        self.bool_setting("enable_binary_clipboard")
    }

    pub fn clipboard_seamless(&self) -> BoolSetting {
        self.bool_setting("clipboard_seamless")
    }

    pub fn clipboard_crlf(&self) -> BoolSetting {
        self.bool_setting("clipboard_crlf")
    }

    pub fn keyboard_shortcuts(&self) -> BoolSetting {
        self.bool_setting("keyboard_shortcuts")
    }

    pub fn use_browser_cursors(&self) -> BoolSetting {
        self.bool_setting("use_browser_cursors")
    }

    pub fn raw_pointer_motion(&self) -> BoolSetting {
        self.bool_setting("raw_pointer_motion")
    }

    pub fn mac_cmd_as_ctrl(&self) -> BoolSetting {
        self.bool_setting("mac_cmd_as_ctrl")
    }

    pub fn mac_ctrl_click_as_right_click(&self) -> BoolSetting {
        self.bool_setting("mac_ctrl_click_as_right_click")
    }

    pub fn keyboard_keys_only(&self) -> BoolSetting {
        self.bool_setting("keyboard_keys_only")
    }

    pub fn ime_preedit(&self) -> &str {
        self.str_value("ime_preedit")
    }

    pub fn mac_option_as_alt(&self) -> BoolSetting {
        self.bool_setting("mac_option_as_alt")
    }

    pub fn media_player(&self) -> BoolSetting {
        self.bool_setting("media_player")
    }

    pub fn media_artwork(&self) -> BoolSetting {
        self.bool_setting("media_artwork")
    }

    pub fn media_keys(&self) -> BoolSetting {
        self.bool_setting("media_keys")
    }

    pub fn vm_controls(&self) -> BoolSetting {
        self.bool_setting("vm_controls")
    }

    pub fn physical_keys(&self) -> BoolSetting {
        self.bool_setting("physical_keys")
    }

    pub fn atspi_caret(&self) -> BoolSetting {
        self.bool_setting("atspi_caret")
    }

    pub fn use_css_scaling(&self) -> BoolSetting {
        self.bool_setting("use_css_scaling")
    }

    pub fn ui_title(&self) -> &str {
        self.str_value("ui_title")
    }

    pub fn ui_app_name(&self) -> &str {
        self.str_value("ui_app_name")
    }

    pub fn ui_icon(&self) -> &str {
        self.str_value("ui_icon")
    }

    pub fn ui_unfocused_image(&self) -> &str {
        self.str_value("ui_unfocused_image")
    }

    pub fn ui_show_logo(&self) -> BoolSetting {
        self.bool_setting("ui_show_logo")
    }

    pub fn ui_show_core_buttons(&self) -> BoolSetting {
        self.bool_setting("ui_show_core_buttons")
    }

    pub fn ui_show_sidebar(&self) -> BoolSetting {
        self.bool_setting("ui_show_sidebar")
    }

    pub fn ui_layout(&self) -> &str {
        self.str_value("ui_layout")
    }

    pub fn ui_rust(&self) -> BoolSetting {
        self.bool_setting("ui_rust")
    }

    pub fn ui_rust_shell(&self) -> &str {
        self.str_value("ui_rust_shell")
    }

    pub fn ui_presets_file(&self) -> &str {
        self.str_value("ui_presets_file")
    }

    pub fn ui_show_connection_indicator(&self) -> BoolSetting {
        self.bool_setting("ui_show_connection_indicator")
    }

    pub fn ui_sidebar_show_video_settings(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_video_settings")
    }

    pub fn ui_sidebar_show_screen_settings(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_screen_settings")
    }

    pub fn ui_sidebar_show_audio_settings(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_audio_settings")
    }

    pub fn ui_sidebar_show_stats(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_stats")
    }

    pub fn ui_sidebar_show_shortcuts(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_shortcuts")
    }

    pub fn ui_sidebar_show_clipboard(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_clipboard")
    }

    pub fn ui_sidebar_show_files(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_files")
    }

    pub fn ui_sidebar_show_apps(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_apps")
    }

    pub fn ui_sidebar_show_sharing(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_sharing")
    }

    pub fn ui_sidebar_show_gamepads(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_gamepads")
    }

    pub fn ui_sidebar_show_webcam(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_webcam")
    }

    pub fn ui_sidebar_show_fullscreen(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_fullscreen")
    }

    pub fn ui_sidebar_show_gaming_mode(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_gaming_mode")
    }

    pub fn ui_sidebar_show_trackpad(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_trackpad")
    }

    pub fn ui_sidebar_show_keyboard_button(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_keyboard_button")
    }

    pub fn ui_sidebar_show_soft_buttons(&self) -> BoolSetting {
        self.bool_setting("ui_sidebar_show_soft_buttons")
    }

    pub fn enable_sharing(&self) -> BoolSetting {
        self.bool_setting("enable_sharing")
    }

    pub fn enable_collab(&self) -> BoolSetting {
        self.bool_setting("enable_collab")
    }

    pub fn enable_shared(&self) -> BoolSetting {
        self.bool_setting("enable_shared")
    }

    pub fn max_controllers(&self) -> i64 {
        self.int_value("max_controllers")
    }

    pub fn max_viewers(&self) -> i64 {
        self.int_value("max_viewers")
    }

    pub fn enable_player2(&self) -> BoolSetting {
        self.bool_setting("enable_player2")
    }

    pub fn enable_player3(&self) -> BoolSetting {
        self.bool_setting("enable_player3")
    }

    pub fn enable_player4(&self) -> BoolSetting {
        self.bool_setting("enable_player4")
    }

    pub fn debug(&self) -> BoolSetting {
        self.bool_setting("debug")
    }

    pub fn mode(&self) -> &str {
        self.str_value("mode")
    }

    pub fn enable_dual_mode(&self) -> BoolSetting {
        self.bool_setting("enable_dual_mode")
    }

    pub fn audio_device_name(&self) -> &str {
        self.str_value("audio_device_name")
    }

    pub fn master_token(&self) -> &str {
        self.str_value("master_token")
    }

    pub fn tokens_file(&self) -> &str {
        self.str_value("tokens_file")
    }

    pub fn enable_https(&self) -> BoolSetting {
        self.bool_setting("enable_https")
    }

    pub fn https_port(&self) -> i64 {
        self.int_value("https_port")
    }

    /// `0` takes the HTTP listener's port.
    pub fn webtransport_port(&self) -> i64 {
        self.int_value("webtransport_port")
    }

    pub fn https_cert(&self) -> &str {
        self.str_value("https_cert")
    }

    pub fn https_key(&self) -> &str {
        self.str_value("https_key")
    }

    pub fn cert_reload_interval(&self) -> i64 {
        self.int_value("cert_reload_interval")
    }

    pub fn enable_basic_auth(&self) -> BoolSetting {
        self.bool_setting("enable_basic_auth")
    }

    pub fn basic_auth_user(&self) -> &str {
        self.str_value("basic_auth_user")
    }

    pub fn basic_auth_password(&self) -> &str {
        self.str_value("basic_auth_password")
    }

    pub fn basic_auth_password_file(&self) -> &str {
        self.str_value("basic_auth_password_file")
    }

    pub fn basic_auth_viewonly_password(&self) -> &str {
        self.str_value("basic_auth_viewonly_password")
    }

    pub fn subfolder(&self) -> &str {
        self.str_value("subfolder")
    }

    pub fn run_after_connect(&self) -> &str {
        self.str_value("run_after_connect")
    }

    pub fn run_after_disconnect(&self) -> &str {
        self.str_value("run_after_disconnect")
    }

    pub fn encoder(&self) -> &str {
        self.str_value("encoder")
    }

    pub fn jpeg_quality(&self) -> (Num, Num) {
        self.range_value("jpeg_quality")
    }

    pub fn video_fullcolor(&self) -> BoolSetting {
        self.bool_setting("video_fullcolor")
    }

    pub fn video_10bit(&self) -> BoolSetting {
        self.bool_setting("video_10bit")
    }

    pub fn video_streaming_mode(&self) -> BoolSetting {
        self.bool_setting("video_streaming_mode")
    }

    pub fn use_cpu(&self) -> BoolSetting {
        self.bool_setting("use_cpu")
    }

    pub fn cpu_encode_threading(&self) -> BoolSetting {
        self.bool_setting("cpu_encode_threading")
    }

    pub fn use_paint_over_quality(&self) -> BoolSetting {
        self.bool_setting("use_paint_over_quality")
    }

    pub fn paint_over_jpeg_quality(&self) -> (Num, Num) {
        self.range_value("paint_over_jpeg_quality")
    }

    pub fn video_paintover_crf(&self) -> (Num, Num) {
        self.range_value("video_paintover_crf")
    }

    pub fn video_paintover_burst_frames(&self) -> (Num, Num) {
        self.range_value("video_paintover_burst_frames")
    }

    pub fn video_lossless_still(&self) -> BoolSetting {
        self.bool_setting("video_lossless_still")
    }

    pub fn video_png_still_max_mib(&self) -> i64 {
        self.int_value("video_png_still_max_mib")
    }

    pub fn second_screen(&self) -> BoolSetting {
        self.bool_setting("second_screen")
    }

    pub fn max_displays(&self) -> i64 {
        self.int_value("max_displays")
    }

    pub fn encode_dri(&self) -> &str {
        self.str_value("encode_dri")
    }

    pub fn render_dri(&self) -> &str {
        self.str_value("render_dri")
    }

    pub fn auto_gpu(&self) -> &str {
        self.str_value("auto_gpu")
    }

    pub fn wayland(&self) -> BoolSetting {
        self.bool_setting("wayland")
    }

    pub fn wm(&self) -> BoolSetting {
        self.bool_setting("wm")
    }

    pub fn desktop(&self) -> BoolSetting {
        self.bool_setting("desktop")
    }

    pub fn session_switch(&self) -> BoolSetting {
        self.bool_setting("session_switch")
    }

    pub fn app_restart(&self) -> BoolSetting {
        self.bool_setting("app_restart")
    }

    pub fn app_logs(&self) -> BoolSetting {
        self.bool_setting("app_logs")
    }

    pub fn quarantine_xdg(&self) -> &str {
        self.str_value("quarantine_xdg")
    }

    pub fn wm_maximize(&self) -> BoolSetting {
        self.bool_setting("wm_maximize")
    }

    pub fn wm_decorations(&self) -> BoolSetting {
        self.bool_setting("wm_decorations")
    }

    pub fn wm_buttons(&self) -> &str {
        self.str_value("wm_buttons")
    }

    pub fn wm_menus(&self) -> BoolSetting {
        self.bool_setting("wm_menus")
    }

    pub fn wm_keybinds(&self) -> BoolSetting {
        self.bool_setting("wm_keybinds")
    }

    pub fn app_wayland_display(&self) -> &str {
        self.str_value("app_wayland_display")
    }

    pub fn computer_use_bind(&self) -> &str {
        self.str_value("computer_use_bind")
    }

    pub fn computer_use_token(&self) -> &str {
        self.str_value("computer_use_token")
    }

    pub fn agent_screen(&self) -> &str {
        self.str_value("agent_screen")
    }

    pub fn wayland_host_display(&self) -> &str {
        self.str_value("wayland_host_display")
    }

    pub fn vnc_url(&self) -> &str {
        self.str_value("vnc_url").trim()
    }

    pub fn vnc_password(&self) -> &str {
        self.str_value("vnc_password")
    }

    pub fn vnc_username(&self) -> &str {
        self.str_value("vnc_username")
    }

    pub fn vnc_certificate(&self) -> &str {
        self.str_value("vnc_certificate")
    }

    pub fn vnc_keyboard_layout(&self) -> &str {
        self.str_value("vnc_keyboard_layout").trim()
    }

    pub fn vnc_weak_login(&self) -> bool {
        self.bool_setting("vnc_weak_login").on
    }

    pub fn recording_socket(&self) -> &str {
        self.str_value("recording_socket")
    }

    pub fn file_manager_path(&self) -> &str {
        self.str_value("file_manager_path")
    }

    pub fn watermark_path(&self) -> &str {
        self.str_value("watermark_path")
    }

    pub fn watermark_location(&self) -> i64 {
        self.int_value("watermark_location")
    }

    /// The socket `wayland_socket_index` asks the built-in compositor to listen on,
    /// `wayland-<N>`; `None` where it is negative, leaving the compositor the first free one.
    pub fn wayland_socket(&self) -> Option<String> {
        u32::try_from(self.int_value("wayland_socket_index"))
            .ok()
            .map(|index| format!("wayland-{index}"))
    }

    pub fn rtc_config_json(&self) -> &str {
        self.str_value("rtc_config_json")
    }

    pub fn turn_rest_uri(&self) -> &str {
        self.str_value("turn_rest_uri")
    }

    pub fn turn_rest_api_key(&self) -> &str {
        self.str_value("turn_rest_api_key")
    }

    pub fn turn_rest_username(&self) -> &str {
        self.str_value("turn_rest_username")
    }

    pub fn turn_rest_username_auth_header(&self) -> &str {
        self.str_value("turn_rest_username_auth_header")
    }

    pub fn turn_rest_protocol_header(&self) -> &str {
        self.str_value("turn_rest_protocol_header")
    }

    pub fn turn_rest_tls_header(&self) -> &str {
        self.str_value("turn_rest_tls_header")
    }

    pub fn turn_host(&self) -> &str {
        self.str_value("turn_host")
    }

    pub fn turn_host_command(&self) -> &str {
        self.str_value("turn_host_command")
    }

    pub fn turn_port(&self) -> i64 {
        self.int_value("turn_port")
    }

    pub fn turn_protocol(&self) -> &str {
        self.str_value("turn_protocol")
    }

    pub fn turn_tls(&self) -> BoolSetting {
        self.bool_setting("turn_tls")
    }

    pub fn turn_shared_secret(&self) -> &str {
        self.str_value("turn_shared_secret")
    }

    pub fn turn_username(&self) -> &str {
        self.str_value("turn_username")
    }

    /// The long-term TURN password, none where unset.
    pub fn turn_password(&self) -> Option<&str> {
        match self.value("turn_password") {
            Some(Value::Str(password)) if !password.is_empty() => Some(password),
            _ => None,
        }
    }

    pub fn stun_host(&self) -> &str {
        self.str_value("stun_host")
    }

    pub fn stun_port(&self) -> i64 {
        self.int_value("stun_port")
    }

    pub fn webrtc_public_ip(&self) -> &str {
        self.str_value("webrtc_public_ip")
    }

    pub fn webrtc_ignore_interfaces(&self) -> &str {
        self.str_value("webrtc_ignore_interfaces")
    }

    pub fn webrtc_port_range(&self) -> &str {
        self.str_value("webrtc_port_range")
    }

    pub fn webrtc_udp_mux_port(&self) -> i64 {
        self.int_value("webrtc_udp_mux_port")
    }

    pub fn webrtc_tcp_mux_port(&self) -> i64 {
        self.int_value("webrtc_tcp_mux_port")
    }

    pub fn webrtc_ice_lite(&self) -> BoolSetting {
        self.bool_setting("webrtc_ice_lite")
    }

    pub fn enable_cloudflare_turn(&self) -> BoolSetting {
        self.bool_setting("enable_cloudflare_turn")
    }

    pub fn cloudflare_turn_token_id(&self) -> &str {
        self.str_value("cloudflare_turn_token_id")
    }

    pub fn cloudflare_turn_api_token(&self) -> &str {
        self.str_value("cloudflare_turn_api_token")
    }

    pub fn app_wait_ready(&self) -> BoolSetting {
        self.bool_setting("app_wait_ready")
    }

    pub fn app_ready_file(&self) -> &str {
        self.str_value("app_ready_file")
    }

    pub fn uinput_mouse_socket(&self) -> &str {
        self.str_value("uinput_mouse_socket")
    }

    pub fn js_socket_path(&self) -> &str {
        self.str_value("js_socket_path")
    }

    pub fn webcam_socket_path(&self) -> &str {
        self.str_value("webcam_socket_path")
    }

    pub fn webcam_width(&self) -> i64 {
        self.int_value("webcam_width")
    }

    pub fn webcam_height(&self) -> i64 {
        self.int_value("webcam_height")
    }

    pub fn webcam_pixel_format(&self) -> &str {
        self.str_value("webcam_pixel_format")
    }

    pub fn webcam_encoder(&self) -> &str {
        self.str_value("webcam_encoder")
    }

    /// `webcam_max_bitrate` in kbit/s. Parsing clamps it to its definition's 50 to 300000, so
    /// the conversion cannot fail; `u32::MAX`, no ceiling, stands for a value it could not hold.
    pub fn webcam_max_bitrate(&self) -> u32 {
        u32::try_from(self.int_value("webcam_max_bitrate")).unwrap_or(u32::MAX)
    }

    pub fn webcam_device(&self) -> &str {
        self.str_value("webcam_device")
    }

    pub fn uinput_gamepad(&self) -> &str {
        self.str_value("uinput_gamepad")
    }

    pub fn gamepad_driver(&self) -> &str {
        self.str_value("gamepad_driver")
    }

    pub fn publish_input_devices(&self) -> BoolSetting {
        self.bool_setting("publish_input_devices")
    }

    pub fn secure_desktop(&self) -> BoolSetting {
        self.bool_setting("secure_desktop")
    }

    pub fn privacy_screen(&self) -> BoolSetting {
        self.bool_setting("privacy_screen")
    }

    pub fn gpu_id(&self) -> &str {
        self.str_value("gpu_id")
    }

    pub fn congestion_control(&self) -> BoolSetting {
        self.bool_setting("congestion_control")
    }

    pub fn audio_channels(&self) -> i64 {
        self.int_value("audio_channels")
    }

    pub fn enable_resize(&self) -> BoolSetting {
        self.bool_setting("enable_resize")
    }

    pub fn enable_cursors(&self) -> BoolSetting {
        self.bool_setting("enable_cursors")
    }

    pub fn debug_cursors(&self) -> BoolSetting {
        self.bool_setting("debug_cursors")
    }

    pub fn cursor_size(&self) -> i64 {
        self.int_value("cursor_size")
    }

    pub fn enable_webrtc_statistics(&self) -> BoolSetting {
        self.bool_setting("enable_webrtc_statistics")
    }

    pub fn webrtc_statistics_dir(&self) -> &str {
        self.str_value("webrtc_statistics_dir")
    }

    pub fn pelorus(&self) -> BoolSetting {
        self.bool_setting("pelorus")
    }

    pub fn pelorus_mcp(&self) -> BoolSetting {
        self.bool_setting("pelorus_mcp")
    }

    pub fn pelorus_provider(&self) -> &str {
        self.str_value("pelorus_provider")
    }

    pub fn pelorus_endpoint(&self) -> &str {
        self.str_value("pelorus_endpoint")
    }

    pub fn pelorus_model(&self) -> &str {
        self.str_value("pelorus_model")
    }

    pub fn pelorus_api_key(&self) -> &str {
        self.str_value("pelorus_api_key")
    }

    pub fn pelorus_vision(&self) -> BoolSetting {
        self.bool_setting("pelorus_vision")
    }

    pub fn pelorus_effort(&self) -> &str {
        self.str_value("pelorus_effort")
    }

    pub fn pelorus_max_steps(&self) -> i64 {
        self.int_value("pelorus_max_steps")
    }

    pub fn enable_metrics_http(&self) -> BoolSetting {
        self.bool_setting("enable_metrics_http")
    }

    pub fn backpressure_queue_size(&self) -> i64 {
        self.int_value("backpressure_queue_size")
    }

    pub fn allowed_origins(&self) -> &str {
        self.str_value("allowed_origins")
    }

    pub fn frame_ancestors(&self) -> &str {
        self.str_value("frame_ancestors")
    }
}
