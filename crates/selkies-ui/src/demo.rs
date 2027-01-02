/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Filled-in interfaces for the agent and the tests: a session as a native program and as a page
//! would show it, with nothing behind them.

use crate::contract::*;
use crate::input::ViewportPreset;
use crate::runtime::SelkiesUi;
use crate::state::*;

impl SelkiesUi {
    /// Constructs a pre-populated desktop native runtime for headless testing and `--agent`.
    pub fn demo_desktop() -> Self {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        state.active_shell = UiShellId::Tactile;
        state.dashboard_open = true;
        state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connected,
            transport: TransportKind::WebRtc,
            role: SessionRole::Controller,
            active_shell: UiShellId::Tactile,
            shell_policy: state.shell_policy.clone(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::OsdCaptured,
            capabilities: ClientCapabilities::desktop_native(),
            viewer_grants: Default::default(),
            recording_active: false,
            active_preset: Some("placeholder_balanced".to_owned()),
            telemetry: TelemetrySnapshot {
                rtt_ms: 11.4,
                jitter_ms: 1.1,
                decode_ms: 2.4,
                fps: 60.0,
                video_bitrate_kbps: 8_400,
                audio_bitrate_kbps: 128,
                packet_loss_pct: 0.05,
                width: 1920,
                height: 1080,
            },
        };
        state.active_preset_id = Some("placeholder_balanced".to_owned());
        state.recording.available = true;
        seed_demo_settings(&mut state);
        seed_demo_telemetry(&mut state);
        seed_demo_grants(&mut state);
        seed_demo_hub(&mut state);

        Self::new(state, ViewportPreset::Desktop1080p.metrics())
    }

    /// Constructs a pre-populated browser WebAssembly runtime for headless testing and `--agent`.
    pub fn demo_web() -> Self {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        state.active_shell = UiShellId::Tactile;
        state.dashboard_open = true;
        state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connected,
            transport: TransportKind::WebSockets,
            role: SessionRole::Controller,
            active_shell: UiShellId::Tactile,
            shell_policy: state.shell_policy.clone(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::OsdCaptured,
            capabilities: ClientCapabilities::web(),
            viewer_grants: Default::default(),
            recording_active: false,
            active_preset: Some("placeholder_balanced".to_owned()),
            telemetry: TelemetrySnapshot {
                rtt_ms: 14.2,
                jitter_ms: 1.8,
                decode_ms: 3.1,
                fps: 60.0,
                video_bitrate_kbps: 8_000,
                audio_bitrate_kbps: 128,
                packet_loss_pct: 0.0,
                width: 1920,
                height: 1080,
            },
        };
        state.active_preset_id = Some("placeholder_balanced".to_owned());
        state.recording.available = true;
        seed_demo_settings(&mut state);
        seed_demo_telemetry(&mut state);
        seed_demo_grants(&mut state);

        Self::new(state, ViewportPreset::Desktop1080p.metrics())
    }
}

/// Populates realistic default server settings for demo and headless audit constructors.
fn seed_demo_settings(state: &mut UiState) {
    use crate::settings::ServerSettingState;
    for (key, value) in [
        ("video_bitrate", serde_json::json!(8_000)),
        ("framerate", serde_json::json!(60)),
        ("video_crf", serde_json::json!(25)),
        ("video_paintover_crf", serde_json::json!(20)),
        ("audio_bitrate", serde_json::json!(128_000)),
    ] {
        state.settings.set_server_setting(
            key,
            ServerSettingState {
                value,
                locked: false,
                overridden: false,
                allowed: None,
                min: None,
                max: None,
            },
        );
    }
}

/// Populates realistic 12-second telemetry history for demo and headless audit constructors.
fn seed_demo_telemetry(state: &mut UiState) {
    for step in 0_u64..12 {
        let wave = (step % 4) as f32;
        state.telemetry.push(TelemetrySample {
            timestamp_ms: 1_700_000_000_000 + step * 1000,
            fps: 59.0 + (step % 2) as f32,
            encoded_fps: Some(60.0),
            rtt_ms: 10.5 + wave * 0.6,
            video_bitrate_kbps: 8_000 + u32::try_from(step % 3).unwrap_or(0) * 350,
            audio_bitrate_kbps: 128,
            capture_ms: 1.4,
            encode_ms: 2.9 + wave * 0.2,
            wire_ms: 5.5 + wave * 0.3,
            decode_ms: 2.2,
            present_ms: 1.6,
            packet_loss_pct: 0.05,
            jitter_ms: 1.1,
            lost_frames: 0,
            frames_dropped: 0,
            freezes: 0,
            nacks: 1,
            gpu_pct: 36.0 + wave * 2.0,
            cpu_pct: 22.0 + wave,
            mem_pct: 48.0,
        });
    }
}

/// Populates sample viewer grant entries for demo and headless audit constructors.
fn seed_demo_grants(state: &mut UiState) {
    state.viewer_grants = vec![
        ViewerGrantEntry {
            client_id: "viewer-1".to_owned(),
            label: "Alex (Browser)".to_owned(),
            has_input: true,
            has_pad: false,
            pad_slot: None,
        },
        ViewerGrantEntry {
            client_id: "viewer-2".to_owned(),
            label: "Sam (Handheld)".to_owned(),
            has_input: false,
            has_pad: true,
            pad_slot: Some(1),
        },
    ];
}

/// Populates saved direct hosts and a SealSkin catalog for native desktop demo constructors.
pub(crate) fn seed_demo_hub(state: &mut UiState) {
    state.hub.saved_hosts = vec![
        SavedHost {
            id: "workstation".to_owned(),
            name: "Linux Workstation".to_owned(),
            url: "https://workstation.lan:8080".to_owned(),
            transport: TransportKind::WebRtc,
            tls_fingerprint: Some("sha256:9f86d081884c7d659a2feaa0c55ad015".to_owned()),
            last_connected_ms: Some(1_700_000_010_000),
        },
        SavedHost {
            id: "render-node".to_owned(),
            name: "Studio Render Node".to_owned(),
            url: "https://render.lan:8443".to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: Some("sha256:4b227777d4dd1fc61c6f884f48641d02".to_owned()),
            last_connected_ms: Some(1_699_999_000_000),
        },
        SavedHost {
            id: "cloud-gpu".to_owned(),
            name: "Cloud GPU Rig".to_owned(),
            url: "https://gpu.example.net".to_owned(),
            transport: TransportKind::WebRtc,
            tls_fingerprint: None,
            last_connected_ms: None,
        },
    ];
    state.hub.sealskin = Some(SealSkinWorkspace {
        server_url: "https://sealskin.example.net".to_owned(),
        auth_kind: SealSkinAuthKind::KeyFileE2eeV2,
        connected: true,
        apps: vec![
            SealSkinAppCard {
                id: "firefox".to_owned(),
                name: "Firefox".to_owned(),
                category: "Browser".to_owned(),
                running_count: 1,
                logo_path: Some("/icons/firefox.png".to_owned()),
                nvidia_support: true,
                url_support: true,
                dri3_support: true,
                keeps_home: true,
                extensions: Vec::new(),
            },
            SealSkinAppCard {
                id: "vscode".to_owned(),
                name: "VS Code".to_owned(),
                category: "Development".to_owned(),
                running_count: 1,
                logo_path: Some("/icons/vscode.png".to_owned()),
                nvidia_support: false,
                url_support: false,
                dri3_support: true,
                keeps_home: true,
                extensions: Vec::new(),
            },
            SealSkinAppCard {
                id: "blender".to_owned(),
                name: "Blender".to_owned(),
                category: "3D Studio".to_owned(),
                running_count: 0,
                logo_path: Some("/icons/blender.png".to_owned()),
                nvidia_support: true,
                url_support: false,
                dri3_support: true,
                keeps_home: true,
                extensions: Vec::new(),
            },
            SealSkinAppCard {
                id: "steam".to_owned(),
                name: "Steam Big Picture".to_owned(),
                category: "Gaming".to_owned(),
                running_count: 0,
                logo_path: Some("/icons/steam.png".to_owned()),
                nvidia_support: true,
                url_support: false,
                dri3_support: true,
                keeps_home: true,
                extensions: Vec::new(),
            },
        ],
        homes: Some(Homes {
            names: vec!["work".to_owned(), "family".to_owned()],
            picked: "auto".to_owned(),
        }),
        opening: None,
        in_room: false,
        running: vec![
            RunningSessionCard {
                session_id: "sess-ff-01".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            },
            RunningSessionCard {
                session_id: "sess-code-02".to_owned(),
                app_id: "vscode".to_owned(),
                app_name: "VS Code".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            },
        ],
        active_launch: Some(LaunchProgress {
            launch_id: "launch-demo".to_owned(),
            app_name: "Blender".to_owned(),
            stage: "Preparing GPU".to_owned(),
            pct: 65,
            error: None,
        }),
    });
}
