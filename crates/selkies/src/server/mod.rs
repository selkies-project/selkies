/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stream server: the one HTTP application every deployment fronts and the supervisor of the
//! active streaming service (websockets, which webtransport is a second link of, or webrtc), so
//! only one owns capture at a time.
//!
//! `run` publishes the socket directories the interposers read, waits for the app's ready
//! file, settles the desktop's density on X11 before any page can compare against it, starts
//! the probe of the encoders this host serves beside the compositor, the window manager, and
//! the listener (`settings::encoder_probe`), logs the one startup line, switches to the configured mode, opens the Computer Use listener
//! where a bind names one, and serves until SIGTERM, SIGHUP, or Ctrl-C, when the first signal
//! wins and the teardown runs once. On Windows the console closing and the session ending are such
//! signals too.

#[cfg_attr(windows, path = "devices_win.rs")]
pub mod devices;
#[cfg(windows)]
#[path = "job_win.rs"]
pub mod job;
#[cfg_attr(windows, path = "platform_win.rs")]
pub(crate) mod platform;
#[cfg(windows)]
#[path = "session_end_win.rs"]
mod session_end;
pub mod stack;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use platform::configure_video_allocations;
pub use platform::shutdown_signal;
#[cfg(windows)]
pub use platform::{SUPERVISED, hold_window, keep_log, owns_console};

use log::{info, warn};

use crate::places::{Limits, Places};
use crate::settings::{settings, socket_dir};

/// The one line that says what this server came up as: transport, capture backend, encoder
/// and rate, how the desktop is sized, and which of audio, gamepads, and access control are
/// on; the facts a log reader needs before any client line makes sense.
pub fn startup_summary() -> String {
    let s = settings();
    let backend = if s.vnc_url().is_empty() {
        platform::backend(&s)
    } else {
        "another machine over VNC".into()
    };
    let (lo, hi) = s.framerate();
    let fps = if lo == hi {
        format!("{lo}")
    } else {
        format!("{lo}-{hi}")
    };
    let size = if s.manual_resolution().on {
        format!("fixed {}x{}", s.manual_width(), s.manual_height())
    } else if s.enable_resize().on {
        "sized by the client".to_string()
    } else {
        "desktop size kept".to_string()
    };
    let access = if !s.master_token().is_empty() {
        "token"
    } else if s.enable_basic_auth().on {
        "basic auth"
    } else {
        "open"
    };
    format!(
        "Selkies {} starting: {} transport, {backend} capture, encoder {} at {fps} fps, {size}, audio {}, gamepads {}, access {access}.",
        env!("CARGO_PKG_VERSION"),
        s.mode(),
        s.encoder(),
        if s.audio_enabled().on { "on" } else { "off" },
        if s.gamepad_enabled().on { "on" } else { "off" },
    )
}

/// Wait for the streaming app's ready signal: returns `true` once ready (or immediately when
/// `app_wait_ready` is off), or `false` if external `shutdown` fired first.
async fn wait_for_app_ready(mut shutdown: Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    let (ready_file, wait) = {
        let s = settings();
        (s.app_ready_file().to_string(), s.app_wait_ready().on)
    };
    if !wait {
        return true;
    }
    info!(target: "main", "Waiting for streaming app ready file: {ready_file}");
    while !std::path::Path::new(&ready_file).exists() {
        if let Some(rx) = shutdown.as_mut() {
            if *rx.borrow() {
                return false;
            }
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        return false;
                    }
                }
            }
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    true
}

/// Say where Computer Use is served and open the listener a bind names
/// (`http::computer_use`); a listener that cannot come up is a warning, and the session goes
/// on without it.
async fn serve_computer_use(
    config: &crate::http::HttpConfig,
) -> Option<crate::http::listen::Listener> {
    use crate::http::computer_use::{self, Serving};
    let serving = Serving::from_settings(&settings());
    if serving.bind.is_empty() {
        if !serving.token.is_empty() {
            info!(target: "server", "Computer Use served at {}{} on the server's listeners", config.subfolder, computer_use::API_ROUTE);
        }
        return None;
    }
    match computer_use::listen(&serving).await {
        Ok(listener) => {
            info!(target: "server", "Computer Use served on {}", listener.endpoint());
            Some(listener)
        }
        Err(e) => {
            warn!(target: "server", "Computer Use not served on '{}': {e}", serving.bind);
            None
        }
    }
}

/// Optional coordination hooks for an in-process caller (such as `selkies qemu`) that runs
/// beside the embedded streaming server in the same process.
#[derive(Default)]
pub struct RunHooks {
    /// Signaled once `bring_up_wayland()` completes with the Wayland socket name (or `None` if
    /// Wayland did not come up).
    pub wayland_ready: Option<tokio::sync::oneshot::Sender<Option<String>>>,
    /// External shutdown watch; flipping to `true` (or closing the sender) triggers the normal
    /// server teardown without installing a second OS signal handler.
    pub shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    /// Takes the DPI of the primary display and of the second, for a session that scales itself
    /// by them; the server then leaves its screens at a scale of 1.
    pub densities: Option<tokio::sync::watch::Sender<[u32; 2]>>,
    /// Takes the uploads in place of this machine's user.
    pub recipient: Option<std::sync::Arc<dyn crate::files::Recipient>>,
}

/// The addresses of WebTransport beside the listener's `addrs`: on their last port, the HTTPS one
/// where there are two, or on the port of its own the settings name.
fn webtransport_addrs(addrs: &[std::net::SocketAddr]) -> Vec<std::net::SocketAddr> {
    let last = addrs.last().map_or(0, std::net::SocketAddr::port);
    let port = u16::try_from(settings().webtransport_port())
        .ok()
        .filter(|port| *port != 0);
    let own = addrs.iter().filter(|a| a.port() == last);
    own.map(|a| std::net::SocketAddr::new(a.ip(), port.unwrap_or(last)))
        .collect()
}

/// Build the stream server, register its services, and run until a signal.
pub async fn run() -> Result<(), String> {
    run_with_hooks(RunHooks::default()).await
}

/// Build the stream server, register its services, and run with optional in-process lifecycle
/// hooks.
pub async fn run_with_hooks(mut run_hooks: RunHooks) -> Result<(), String> {
    use crate::clipboard::{Clipboard, CompositorClipboard, Policy};
    use crate::files::{self, FilesConfig, FilesState, Hooks};
    use crate::gamepad::GamepadSlots;
    use crate::http::{self, AppState, HttpConfig, Server};
    use crate::input::{Dispatcher, GamepadSink, InputConfig};
    use crate::midi::MidiInputs;
    use crate::remote::Machine;
    use crate::remote::display::RemoteDisplay;
    use crate::session_screens::SessionScreens;
    use crate::webrtc::WebRtcService;
    use crate::webrtc::host::{PixelPipelines, ServerPlane, WebRtcDeps};
    use crate::webrtc::wiring::{
        RtcClipboardHost, RtcClipboardPolicy, RtcInputHost, RtcPointerSink, RtcStreaming,
        ice_topology,
    };
    use crate::ws::host::WsDeps;
    use crate::ws::{self, WsService, wiring};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    {
        let s = settings();
        http::require_configured_credentials(&s).map_err(|e| e.to_string())?;
        http::require_one_listen_setting(&s).map_err(|e| e.to_string())?;
        // The LD_PRELOAD interposers in app processes read these, so they use the same
        // directories selkies does however the settings were supplied.
        unsafe {
            std::env::set_var("SELKIES_JS_SOCKET_PATH", socket_dir(s.js_socket_path()));
            std::env::set_var(
                "SELKIES_WEBCAM_SOCKET_PATH",
                socket_dir(s.webcam_socket_path()),
            );
        }
    }
    #[cfg(windows)]
    tokio::task::spawn_blocking(platform::prepare)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(not(windows))]
    if settings().secure_desktop().on {
        warn!(target: "main", "secure_desktop has no effect here: only Windows has a lock screen and prompts of its own to show.");
    }
    if !wait_for_app_ready(run_hooks.shutdown.clone()).await {
        info!(target: "main", "Shutdown requested while waiting for app ready file");
        return Ok(());
    }

    let is_wayland = settings().wayland().on;
    // A session that shows another machine leaves this host's desktop as it is.
    let machine = Machine::from_settings(&settings());
    if !is_wayland && machine.is_none() {
        let (dpi, locked, cursor) = {
            let s = settings();
            (
                s.scaling_dpi().parse::<f64>().unwrap_or(96.0) as i32,
                s.was_provided("scaling_dpi"),
                s.cursor_size() as i32,
            )
        };
        let startup_dpi = crate::display::dpi::restore_dpi(dpi, locked).await;
        if cursor > 0 {
            crate::display::dpi::set_cursor_size(crate::display::cursor_size_for_dpi(
                f64::from(startup_dpi),
                cursor,
            ))
            .await;
        }
        crate::display::setup_agent_screen().await;
    } else if !settings().agent_screen().trim().is_empty() {
        warn!(
            target: "main",
            "agent_screen has no effect here: currently supported only on local X11 sessions."
        );
    }

    crate::settings::encoder_probe::start();
    let wayland_socket = tokio::task::spawn_blocking(platform::bring_up_wayland)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(tx) = run_hooks.wayland_ready.take() {
        let _ = tx.send(wayland_socket);
    }
    if run_hooks.shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
        info!(target: "main", "Shutdown requested during startup");
        tokio::task::spawn_blocking(pixelflux::shutdown).await.ok();
        return Ok(());
    }

    tokio::task::spawn_blocking(move || crate::wm::start(is_wayland))
        .await
        .map_err(|e| e.to_string())?;
    if !settings().wm().on && !settings().desktop().on {
        tokio::task::spawn_blocking(files::dialogs::serve_alone)
            .await
            .map_err(|e| e.to_string())?;
    }

    let cfg = HttpConfig::from_settings(&settings());
    http::audit::install(http::audit::AuditConfig {
        url: settings().audit_webhook_url().to_string(),
        token: settings().audit_webhook_token().to_string(),
        timeout: std::time::Duration::from_secs_f64(settings().audit_webhook_timeout().max(0.1)),
    });
    let web_client = http::static_files::resolve(&cfg.web_root);

    let late_ws = Arc::new(stack::LateService::default());
    let late_rtc = Arc::new(stack::LateService::default());
    let over_sockets: Arc<dyn http::supervisor::StreamingService> = late_ws.clone();
    let modes = Arc::new(http::supervisor::ModeSupervisor::new(vec![
        ("websockets".to_string(), over_sockets.clone()),
        ("webtransport".to_string(), over_sockets),
        (
            "webrtc".to_string(),
            late_rtc.clone() as Arc<dyn http::supervisor::StreamingService>,
        ),
    ]));
    let metrics = settings().enable_metrics_http().on.then(|| {
        Arc::new(stack::ServerMetrics(Arc::new(
            crate::stats::metrics::Metrics::new(false),
        )))
    });
    let mut state = AppState::new(cfg, modes.clone()).with_web_client(web_client);
    if let Some(m) = &metrics {
        state = state.with_metrics(m.clone());
    }

    let files_state = Arc::new(FilesState::new(
        FilesConfig::from_settings(&settings()),
        Hooks::default(),
    ));
    let compositor = platform::Compositor::new(is_wayland);
    let screens = SessionScreens::telling(
        compositor.screens(),
        is_wayland,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
        run_hooks.densities.clone(),
    );
    let transport_supervisor = Arc::new(stack::TransportSupervisor {
        modes: modes.clone(),
        files: files_state.clone(),
        present: AtomicBool::new(false),
    });
    #[cfg(windows)]
    if machine.is_none() {
        let modes = modes.clone();
        tokio::spawn(async move {
            use http::Supervisor as _;
            let mut watch = crate::display::geometry::MonitorWatch::default();
            loop {
                crate::display::win32_display::monitors_changed(&mut watch).await;
                info!(target: "display", "The host's monitors changed.");
                modes.refresh_displays().await;
            }
        });
    }
    let display = |screens: Arc<SessionScreens>| -> Arc<dyn ws::host::Display> {
        match &machine {
            Some(machine) => Arc::new(RemoteDisplay::new(machine.clone())),
            None => Arc::new(wiring::ServerDisplay::new(screens)),
        }
    };
    let captures = Arc::new(wiring::Captures {
        remote: machine.clone(),
    });
    let copies = || match &machine {
        Some(machine) => Some(machine.clone() as Arc<dyn CompositorClipboard>),
        None => compositor.clipboard(),
    };
    let late_clipboard = Arc::new(stack::LateClipboard::default());
    let places = Places::new(Limits::from_settings());
    let service = WsService::new(WsDeps {
        places: places.clone(),
        tokens: Arc::new(state.tokens.clone()),
        clipboard: late_clipboard.clone(),
        display: display(screens.clone()),
        captures: captures.clone(),
        audio: Arc::new(wiring::EngineAudio(crate::audio::AudioEngine::new(
            crate::audio::Framing::Headered,
        ))),
        webcam: Arc::new(wiring::SharedWebcam),
        stats: Arc::new(wiring::MonitorStats::default()),
        supervisor: transport_supervisor.clone(),
        metrics: metrics.clone().map(|m| m as Arc<dyn ws::host::Metrics>),
    });

    let gamepads = GamepadSlots::from_settings();
    gamepads.start().await;
    gamepads.run_sweeper();
    let midi = MidiInputs::from_settings();
    let devices = Arc::new(devices::PublishedDevices::default());
    let pointer = stack::WsPointerSink(service.clone().into());
    let apps = Arc::new(crate::session_screens::AppsRunner::default());
    let dispatcher = Dispatcher::new(
        InputConfig::from_settings().driving(machine.clone()),
        Arc::new(wiring::WsInputHost {
            service: service.clone(),
            screens: screens.clone(),
        }),
        gamepads.clone() as Arc<dyn GamepadSink>,
        Arc::new(pointer),
        compositor.seat(),
        Some(devices.clone()),
        apps.clone(),
    );
    dispatcher.set_midi(midi.clone());
    screens.attach(&dispatcher);
    let clipboard = Clipboard::new(
        service.clone(),
        dispatcher.clone(),
        copies(),
        Policy::from_settings(),
    );
    dispatcher.set_clipboard(Arc::new(clipboard.clone()));
    let _ = late_clipboard.0.set(clipboard.clone());
    service.attach_input(Arc::new(wiring::DispatcherInput(dispatcher.clone())));
    state.tokens.add_reconcile_hook(service.clone());
    let webtransport =
        crate::wt::WebTransport::new(service.clone(), state.config.allowed_origins.clone());
    late_ws.bind(Arc::new(stack::WsStreaming {
        service: service.clone(),
        webtransport: webtransport.clone(),
        dispatcher: dispatcher.clone(),
        clipboard,
        gamepads: gamepads.clone(),
        devices: devices.clone(),
        screens: screens.clone(),
        stop: tokio::sync::Notify::new(),
    }));

    // The WebRTC transport has its own input stack and clipboard over the same seat, gamepads,
    // MIDI inputs, and devices, and a session ladder of its own; only one transport runs at a time.
    let rtc_screens = SessionScreens::telling(
        compositor.screens(),
        is_wayland,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
        run_hooks.densities.clone(),
    );
    let rtc_policy = Arc::new(RtcClipboardPolicy(std::sync::OnceLock::new()));
    let rtc_service = WebRtcService::new(
        WebRtcDeps {
            places,
            tokens: Arc::new(state.tokens.clone()),
            clipboard: rtc_policy.clone(),
            display: Arc::new(ServerPlane(display(rtc_screens.clone()))),
            pipelines: Arc::new(PixelPipelines { captures }),
            audio: Some(Arc::new(crate::audio::AudioEngine::new(
                crate::audio::Framing::Raw,
            ))),
            webcam: Arc::new(wiring::SharedWebcam),
            stats: Arc::new(wiring::MonitorStats::default()),
            supervisor: transport_supervisor.clone(),
            metrics: metrics.clone().map(|m| m as Arc<dyn ws::host::Metrics>),
            rtc_metrics: metrics
                .clone()
                .map(|m| Arc::new(m.0.clone()) as Arc<dyn crate::webrtc::host::RtcMetrics>),
        },
        ice_topology(Vec::new())?,
    )?;
    if let Some(machine) = &machine {
        tokio::spawn(
            machine
                .clone()
                .watch([service.clone(), rtc_service.clone()]),
        );
    }
    let rtc_dispatcher = Dispatcher::new(
        InputConfig::from_settings().driving(machine.clone()),
        Arc::new(RtcInputHost {
            service: rtc_service.clone(),
            screens: rtc_screens.clone(),
        }),
        gamepads.clone() as Arc<dyn GamepadSink>,
        Arc::new(RtcPointerSink(Arc::downgrade(&rtc_service))),
        compositor.seat(),
        Some(devices.clone()),
        apps.clone(),
    );
    apps.set_host(Arc::new(stack::ActiveApps {
        modes: modes.clone(),
        websockets: Arc::downgrade(&dispatcher),
        webrtc: Arc::downgrade(&rtc_dispatcher),
    }));
    rtc_dispatcher.set_midi(midi.clone());
    rtc_screens.attach(&rtc_dispatcher);
    let rtc_clipboard = Clipboard::new(
        RtcClipboardHost::new(rtc_service.engine().clone()),
        rtc_dispatcher.clone(),
        copies(),
        Policy::from_settings(),
    );
    rtc_dispatcher.set_clipboard(Arc::new(rtc_clipboard.clone()));
    let _ = rtc_policy.0.set(rtc_clipboard.clone());
    rtc_service.attach_input(Arc::new(wiring::DispatcherInput(rtc_dispatcher.clone())));
    state.tokens.add_reconcile_hook(rtc_service.clone());
    late_rtc.bind(Arc::new(RtcStreaming {
        service: rtc_service.clone(),
        dispatcher: rtc_dispatcher,
        clipboard: rtc_clipboard,
        gamepads: gamepads.clone(),
        devices: devices.clone(),
        screens: rtc_screens,
        stop: tokio::sync::Notify::new(),
    }));
    let rtc_sessions = Arc::new(crate::webrtc::wiring::RtcSessions::default());
    rtc_sessions.bind(rtc_service.clone());
    rtc_sessions.keep_floors();
    let state = state.with_turn(rtc_service.clone());

    let tokens = state.tokens.clone();
    let hooks = Hooks {
        sessions: Some(Arc::new(stack::ActiveSessions {
            modes: modes.clone(),
            ws: service.clone(),
            rtc: rtc_sessions,
        })),
        audit: http::audit::current().map(|a| a as Arc<dyn files::AuditSink>),
        capture_sink: Some(Arc::new(stack::SinkProvisioner)),
        wayland_output_id: Some(|name: &str| crate::display::wayland_output_id(Some(name))),
        controls: Some(Arc::new(move |token| {
            tokens
                .lookup(token)
                .is_some_and(|entry| entry.role == crate::core::Role::Controller)
        })),
        #[cfg(windows)]
        uploaded: machine
            .is_none()
            .then(|| files::copied::watch(&files_state)),
        #[cfg(not(windows))]
        uploaded: None,
        recipient: run_hooks.recipient.take(),
    };
    files_state.set_hooks(hooks);
    files::dialogs::clear_earlier_runs();
    files::dialogs::attach(&files_state);
    // A machine reached over VNC has players of its own, which nothing tells of.
    if settings().media_player().on && machine.is_none() {
        let (pages, announce) = (files_state.clone(), files_state.clone());
        #[cfg(target_os = "linux")]
        let (connect, sounds) = {
            let input = Arc::downgrade(&dispatcher);
            let connect = crate::media::mpris::connect(move || {
                let input = input.upgrade();
                async move { input?.session_bus().await }
            });
            (connect, crate::media::sound_server())
        };
        #[cfg(windows)]
        let (connect, sounds): (_, crate::media::Listen) = (
            crate::media::sessions_win::connect,
            Arc::new(|| Box::pin(std::future::ready(None))),
        );
        crate::media::watch(
            tokio::runtime::Handle::current(),
            connect,
            sounds,
            move || pages.hooks().sessions.map_or(0, |s| s.controller_pages()),
            move |kind, payload| {
                if let Some(sessions) = announce.hooks().sessions {
                    sessions.announce(kind, payload);
                }
            },
        );
    }
    if let Some(audit) = http::audit::current() {
        crate::webcam::demand::install_audit_sink(Arc::new(stack::DemandAudit(audit)));
    }
    crate::webcam::demand::install_recorders(Arc::new(stack::SoundRecorders(
        tokio::runtime::Handle::current(),
    )));

    let mut extra = vec![
        files::routes().with_state(files_state.clone()),
        ws::routes().with_state(service.clone()),
        crate::webrtc::routes().with_state(rtc_service.clone()),
        crate::media::routes(),
        crate::wt::routes().with_state(webtransport.clone()),
    ];
    if settings().pelorus().on {
        crate::pelorus::apps::install(apps);
        extra.push(crate::pelorus::routes());
        if settings().pelorus_mcp().on {
            extra.push(crate::pelorus::agent_routes().with_state(state.clone()));
        }
        let there = files_state.clone();
        crate::pelorus::presence::install_pages(move || {
            there.hooks().sessions.map_or(0, |s| s.controller_pages())
        });
        let pages = files_state.clone();
        tokio::spawn(crate::pelorus::presence::tell(move |kind, payload| {
            if let Some(sessions) = pages.hooks().sessions {
                sessions.announce(kind, payload);
            }
        }));
    }
    let router = http::build(state.clone(), extra);

    // The service comes up before the port opens, so a page connecting the moment it accepts
    // finds its transport in force and has its first SETTINGS read.
    info!(target: "main", "{}", startup_summary());
    let mode = settings().mode().to_string();
    // WebTransport takes the listener's addresses, so its mode follows once those are bound.
    let over_quic = mode == "webtransport";
    let first = if over_quic { "websockets" } else { &mode };
    crate::http::Supervisor::switch_to_mode(&*modes, first).await?;
    let server = Server::start(&state, router)
        .await
        .map_err(|e| e.to_string())?;
    webtransport.beside(webtransport_addrs(server.local_addrs()));
    if over_quic
        && let Err(e) = crate::http::Supervisor::switch_to_mode(&*modes, "webtransport").await
    {
        warn!(target: "server", "{e} Pages stay on the WebSocket.");
    }
    let computer_use = serve_computer_use(&state.config).await;

    let mut print_watcher = None;
    let mut print_queue = None;
    if settings().printing_enabled().on {
        let spool = files_state.print_spool().clone();
        let announce = files_state.clone();
        match files::printing::SpoolWatcher::start(
            spool.clone(),
            |name| files::printing::document_name(name).is_some(),
            Arc::new(move |name: &str, size: u64| {
                if let Some(sessions) = announce.hooks().sessions {
                    sessions.announce(
                        "print_document",
                        serde_json::json!({"name": name, "size_bytes": size}),
                    );
                }
            }),
        ) {
            Ok(watcher) => {
                files_state.set_print_watching(true);
                let mut queue = files::printing::PrintQueue::new(spool)
                    .with_name(settings().print_queue_name());
                queue.start().await;
                print_queue = Some(queue);
                print_watcher = Some(watcher);
            }
            Err(e) => {
                warn!(target: "printing", "Printing is off: the spool cannot be watched ({e}).")
            }
        }
    }

    if let Some(mut rx) = run_hooks.shutdown {
        if !*rx.borrow() {
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    break;
                }
            }
        }
        info!(target: "main", "Shutting down streaming server");
    } else {
        let name = shutdown_signal().await;
        info!(target: "main", "Received {name}, shutting down");
    }
    if let Some(mut queue) = print_queue {
        queue.stop().await;
    }
    if let Some(mut watcher) = print_watcher {
        watcher.stop();
    }
    modes.stop().await;
    if let Some(listener) = computer_use {
        listener.stop().await;
    }
    server.stop().await;
    gamepads.close().await;
    if let Some(midi) = midi {
        tokio::task::spawn_blocking(move || midi.close()).await.ok();
    }
    crate::webcam::stop_shared_webcam().await;
    http::audit::close().await;
    tokio::task::spawn_blocking(pixelflux::shutdown).await.ok();
    Ok(())
}
