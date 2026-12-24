/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stream server: the one HTTP application every deployment fronts and the supervisor of the
//! active streaming service (websockets or webrtc), so only one owns capture at a time.
//!
//! `run` publishes the socket directories the interposers read, waits for the app's ready
//! file, settles the desktop's density on X11 before any page can compare against it, starts
//! the probe of the encoders this host serves beside the compositor, the window manager, and
//! the listener (`settings::encoder_probe`), logs the one startup line, switches to the configured mode, opens the Computer Use listener
//! where a bind names one, and serves until SIGTERM, SIGHUP, or Ctrl-C, when the first signal
//! wins and the teardown runs once.

pub mod stack;

use log::{info, warn};

use crate::settings::{settings, socket_dir};

/// The one line that says what this server came up as: transport, capture backend, encoder
/// and rate, how the desktop is sized, and which of audio, gamepads, and access control are
/// on; the facts a log reader needs before any client line makes sense.
pub fn startup_summary() -> String {
    let s = settings();
    #[cfg(target_os = "linux")]
    let backend = if s.wayland().on {
        let host = s.wayland_host_display();
        if host.is_empty() {
            "Wayland".to_string()
        } else {
            format!("Wayland (host compositor '{host}')")
        }
    } else {
        format!(
            "X11 ({})",
            std::env::var("DISPLAY")
                .ok()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "no DISPLAY".into())
        )
    };
    #[cfg(not(target_os = "linux"))]
    let backend = "Windows".to_string();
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

/// Fix glibc's mmap threshold at 1 MiB and its trim threshold at 2 MiB for the streaming server.
///
/// Left dynamic, freeing a large video buffer raises both, and later buffers stay on the heap
/// after disconnect. Per-frame buffers under 1 MiB stay on the heap, and the 2 MiB trim threshold
/// keeps its top from being returned and faulted back in every frame.
/// Leave explicit threshold assignments, even empty or malformed ones, to glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn configure_video_allocations() {
    let tunables = std::env::var_os("GLIBC_TUNABLES").unwrap_or_default();
    for (name, param, bytes) in [
        ("mmap", libc::M_MMAP_THRESHOLD, 1 << 20),
        ("trim", libc::M_TRIM_THRESHOLD, 2 << 20),
    ] {
        let tunable = format!("glibc.malloc.{name}_threshold=");
        let explicit = std::env::var_os(format!("MALLOC_{}_THRESHOLD_", name.to_uppercase()))
            .is_some()
            || tunables
                .as_encoded_bytes()
                .split(|&byte| byte == b':')
                .any(|entry| entry.starts_with(tunable.as_bytes()));
        // SAFETY: called during single-threaded startup, before the runtime starts any workers.
        if !explicit && unsafe { libc::mallopt(param, bytes) } == 0 {
            warn!(target: "main", "glibc rejected the {bytes}-byte {name} threshold");
        }
    }
}

/// Resolve until the first of SIGTERM, SIGHUP, or Ctrl-C; later signals are absorbed while
/// the teardown runs.
#[cfg(target_os = "linux")]
pub async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).ok();
    let mut hup = signal(SignalKind::hangup()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = async { match term.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => "SIGTERM",
        _ = async { match hup.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => "SIGHUP",
    }
}

/// Resolve until Ctrl-C, the one signal the console carries on this OS; later signals are
/// absorbed while the teardown runs.
#[cfg(not(target_os = "linux"))]
pub async fn shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "Ctrl-C"
}

/// Bring the pixelflux compositor socket up on Wayland before any session app starts, so an
/// early-launched app finds `WAYLAND_DISPLAY`. The socket is `wayland-<N>` where
/// `wayland_socket_index` names one, so an image can give its applications the `wayland-0`
/// they look for. Its own screen starts at the size an X11 session's does
/// ([`crate::commands::session::start_size`]), so an application started before a client
/// connects meets the same screen on either backend, and `selkies resize` reaches it through
/// the display control socket ([`crate::display::control`]). Under the built-in window manager or
/// desktop, whose applications are this compositor's own clients, it starts at the configured
/// DPI's scale too; a session compositor an image runs is scaled once the service starts
/// ([`crate::session_screens::SessionScreens::realize_startup_dpi`]).
/// Linux alone: the compositor it brings up is the in-process Wayland one.
#[cfg(target_os = "linux")]
fn bring_up_wayland() -> Option<String> {
    let ((width, height), render, auto_gpu, cursor, host, socket, scale) = {
        let s = settings();
        if !s.wayland().on {
            return None;
        }
        let host = s.wayland_host_display().to_string();
        let size = if host.is_empty() {
            let (w, h) = crate::commands::session::start_size(&s);
            (
                i32::try_from(w).unwrap_or(i32::MAX),
                i32::try_from(h).unwrap_or(i32::MAX),
            )
        } else {
            (
                i32::try_from(s.manual_width()).unwrap_or(i32::MAX),
                i32::try_from(s.manual_height()).unwrap_or(i32::MAX),
            )
        };
        (
            size,
            s.render_dri().to_string(),
            s.auto_gpu().to_string(),
            s.cursor_size() as i32,
            host,
            s.wayland_socket(),
            (s.wm().on || s.desktop().on)
                .then(|| s.scaling_dpi().trim().parse::<f64>().ok())
                .flatten()
                .filter(|dpi| dpi.is_finite() && *dpi != 96.0)
                .map(|dpi| (dpi / 96.0).max(0.1)),
        )
    };
    let own_screen = host.is_empty();
    match pixelflux::ensure_wayland_display(width, height, render, auto_gpu, cursor, socket) {
        Ok(name) if !name.is_empty() => {
            let shown = if host.is_empty() { name.clone() } else { host };
            // Before any task reads the environment: nothing else runs yet.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", &shown) };
            info!(target: "server", "Wayland compositor socket: {name}");
            if own_screen {
                if let Some(scale) = scale
                    && let Some(compositor) = pixelflux::running_compositor()
                    && !matches!(
                        compositor.resize_output(
                            crate::display::WAYLAND_SCREEN_OUTPUT_ID,
                            width,
                            height,
                            scale
                        ),
                        Ok(true)
                    )
                {
                    warn!(target: "server", "Wayland screen not scaled to {scale} before the session starts.");
                }
                crate::display::control::serve(&name);
            }
            Some(name)
        }
        Ok(_) => {
            warn!(target: "server", "Wayland compositor socket did not come up within its startup window; WAYLAND_DISPLAY left unchanged.");
            None
        }
        Err(e) => {
            warn!(target: "server", "Wayland display not initialized: {e}");
            None
        }
    }
}

/// Nothing to bring up where no compositor runs: the Wayland socket is Linux's.
#[cfg(not(target_os = "linux"))]
fn bring_up_wayland() -> Option<String> {
    None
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
    use crate::input::{Dispatcher, GamepadSink, InputConfig, WaylandSeat};
    use crate::session_screens::{AppScreens, SessionScreens};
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
    if !wait_for_app_ready(run_hooks.shutdown.clone()).await {
        info!(target: "main", "Shutdown requested while waiting for app ready file");
        return Ok(());
    }

    let is_wayland = settings().wayland().on;
    if !is_wayland {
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
    }

    crate::settings::encoder_probe::start();
    let wayland_socket = tokio::task::spawn_blocking(bring_up_wayland)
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
    let modes = Arc::new(http::supervisor::ModeSupervisor::new(vec![
        (
            "websockets".to_string(),
            late_ws.clone() as Arc<dyn http::supervisor::StreamingService>,
        ),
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
    let screens_backend = Arc::new(pixelflux::ScreenCapture::new());
    let screens = SessionScreens::new(
        is_wayland.then(|| screens_backend.clone() as Arc<dyn AppScreens>),
        is_wayland,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
    );
    let transport_supervisor = Arc::new(stack::TransportSupervisor {
        modes: modes.clone(),
        files: files_state.clone(),
        present: AtomicBool::new(false),
    });
    let late_clipboard = Arc::new(stack::LateClipboard::default());
    let service = WsService::new(WsDeps {
        tokens: Arc::new(state.tokens.clone()),
        clipboard: late_clipboard.clone(),
        display: Arc::new(wiring::ServerDisplay::new(screens.clone())),
        captures: Arc::new(wiring::Captures),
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
    let devices = Arc::new(stack::PublishedDevices::default());
    let pointer = stack::WsPointerSink(service.clone().into());
    let apps = Arc::new(crate::session_screens::AppsRunner::default());
    let dispatcher = Dispatcher::new(
        InputConfig::from_settings(),
        Arc::new(wiring::WsInputHost {
            service: service.clone(),
            screens: screens.clone(),
        }),
        gamepads.clone() as Arc<dyn GamepadSink>,
        Arc::new(pointer),
        is_wayland.then(|| screens_backend.clone() as Arc<dyn WaylandSeat>),
        Some(devices.clone()),
        apps.clone(),
    );
    screens.attach(&dispatcher);
    let clipboard = Clipboard::new(
        service.clone(),
        dispatcher.clone(),
        is_wayland.then(|| screens_backend.clone() as Arc<dyn CompositorClipboard>),
        Policy::from_settings(),
    );
    dispatcher.set_clipboard(Arc::new(clipboard.clone()));
    let _ = late_clipboard.0.set(clipboard.clone());
    service.attach_input(Arc::new(wiring::DispatcherInput(dispatcher.clone())));
    state.tokens.add_reconcile_hook(service.clone());
    late_ws.bind(Arc::new(stack::WsStreaming {
        service: service.clone(),
        dispatcher: dispatcher.clone(),
        clipboard,
        gamepads: gamepads.clone(),
        devices: devices.clone(),
        screens: screens.clone(),
        stop: tokio::sync::Notify::new(),
    }));

    // The WebRTC transport has its own input stack and clipboard over the same seat, gamepads, and
    // devices, and a session ladder of its own; only one transport runs at a time.
    let rtc_screens = SessionScreens::new(
        is_wayland.then(|| screens_backend.clone() as Arc<dyn AppScreens>),
        is_wayland,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
    );
    let rtc_policy = Arc::new(RtcClipboardPolicy(std::sync::OnceLock::new()));
    let rtc_service = WebRtcService::new(
        WebRtcDeps {
            tokens: Arc::new(state.tokens.clone()),
            clipboard: rtc_policy.clone(),
            display: Arc::new(ServerPlane(Arc::new(wiring::ServerDisplay::new(
                rtc_screens.clone(),
            )))),
            pipelines: Arc::new(PixelPipelines {
                captures: Arc::new(wiring::Captures),
            }),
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
    let rtc_dispatcher = Dispatcher::new(
        InputConfig::from_settings(),
        Arc::new(RtcInputHost {
            service: rtc_service.clone(),
            screens: rtc_screens.clone(),
        }),
        gamepads.clone() as Arc<dyn GamepadSink>,
        Arc::new(RtcPointerSink(Arc::downgrade(&rtc_service))),
        is_wayland.then(|| screens_backend.clone() as Arc<dyn WaylandSeat>),
        Some(devices.clone()),
        apps.clone(),
    );
    apps.set_host(Arc::new(stack::ActiveApps {
        modes: modes.clone(),
        websockets: Arc::downgrade(&dispatcher),
        webrtc: Arc::downgrade(&rtc_dispatcher),
    }));
    rtc_screens.attach(&rtc_dispatcher);
    let rtc_clipboard = Clipboard::new(
        RtcClipboardHost::new(rtc_service.engine().clone()),
        rtc_dispatcher.clone(),
        is_wayland.then(|| screens_backend.clone() as Arc<dyn CompositorClipboard>),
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
    };
    files_state.set_hooks(hooks);
    files::dialogs::clear_earlier_runs();
    files::dialogs::attach(&files_state);
    if settings().media_player().on {
        let input = Arc::downgrade(&dispatcher);
        let (pages, announce) = (files_state.clone(), files_state.clone());
        crate::media::watch(
            tokio::runtime::Handle::current(),
            move || {
                let input = input.upgrade();
                async move { input?.session_bus().await }
            },
            crate::media::sound_server(),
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
    ];
    if settings().pelorus().on {
        crate::pelorus::apps::install(apps);
        extra.push(crate::pelorus::routes());
    }
    let router = http::build(state.clone(), extra);

    // The service comes up before the port opens, so a page connecting the moment it accepts
    // finds its transport in force and has its first SETTINGS read.
    info!(target: "main", "{}", startup_summary());
    let mode = settings().mode().to_string();
    crate::http::Supervisor::switch_to_mode(&*modes, &mode).await?;
    let server = Server::start(&state, router)
        .await
        .map_err(|e| e.to_string())?;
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
    crate::webcam::stop_shared_webcam().await;
    http::audit::close().await;
    tokio::task::spawn_blocking(pixelflux::shutdown).await.ok();
    Ok(())
}
