/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Selkies window manager and desktop in the server: what `--wm` and `--desktop` start.
//!
//! Under `--wm` the server owns the session's window management on the backend it runs on. On
//! Wayland the window manager's engine is installed in the capture compositor as its window
//! policy and Xwayland is started for the X11 clients, so nothing nests inside the compositor;
//! on X11 the engine runs on a thread of its own with its own connection to the Xvfb and claims
//! the screen's manager selection. Under `--desktop` the `selkies-desktop` shell is started on top
//! and kept running, as its own process, once the display it needs is up: the compositor's
//! socket and Xwayland's display on Wayland, the X display on X11.
//!
//! Every program the manager starts, the shell included, shares one environment: the display
//! sockets, the session bus (started here where the environment names none), the session
//! type, and the device interposers the server keeps out of its own process
//! ([`application_preload`]), so what the menus and the shell launch finds the same desktop and
//! the session's gamepads and camera. The bus is started in that environment too, so an
//! application it activates gets them as well, and what the server launches from elsewhere (the
//! apps panel, a client's command) starts in it as well ([`launch_env`]); what runs beside the
//! server as the same user reads it from [`SESSION_ENV_FILE`] in the runtime directory, written
//! once the session's displays are known ([`publish_session_env`]), when a bus Selkies started
//! is also told them for the services it starts on demand ([`update_activation_environment`]).
//! The backend's `autostart` file is the session's application: it runs once the manager is up,
//! with that environment, and again when everything it started exited where `--app-restart` asks
//! ([`selkies_wm::session::start_autostart`]). The handles live for the process, since the
//! manager does: a session's window management is never handed back.
//!
//! The manager keeps the session's appearance in either mode: the toolkit settings and the
//! Settings portal on the session bus, and the light or dark scheme the primary display's
//! browser asks for, which the desktop follows until its user picks one of their own
//! ([`browser_color_scheme`], [`selkies_wm::appearance`]).
//!
//! The session is the desktop or the application alone, `--desktop` deciding which a session
//! starts in. Unless `--session-switch` is off or the desktop setting is locked, the window
//! manager's root menu and window menu switch between the two at runtime: the shell is started
//! or stopped, the application keeps running, and the choice is kept for the next session
//! ([`selkies_wm::session::SessionControl`]). The server's operator switches it too, through
//! `/api/session` ([`set_desktop_mode`]), wherever the desktop setting is not locked, whether or
//! not the menus offer it; that switch goes through the window manager as the menus' does, so it
//! lays the windows out the same way, and is not kept for the next session.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use selkies_wm::config::{Backend, Policy};
pub use selkies_wm::core::SessionMode;
use selkies_wm::frame::Buttons;
use selkies_wm::session::{
    SessionBus, SessionControl, SessionEnv, SessionPolicy, ShellLauncher, ShellSupervisor,
    start_autostart,
};

use crate::commands::session::application_preload;
use crate::settings::settings;

/// The shell binary the server starts under `--desktop`.
const SHELL: &str = "selkies-desktop";

/// How long the shell waits for Xwayland's display before it starts without one.
const XWAYLAND_WAIT: Duration = Duration::from_secs(15);

/// The file in `$XDG_RUNTIME_DIR` the session's launch environment ([`launch_env`]) is written
/// to, a JSON object of the variables, readable by the session user alone.
pub const SESSION_ENV_FILE: &str = "selkies-session-env.json";

/// What the mode keeps alive: the session bus, and on X11 the manager's thread.
struct Session {
    /// The environment every program the manager starts runs in.
    env: Arc<Mutex<SessionEnv>>,
    /// The session's mode, as the window manager switches it.
    control: Arc<SessionControl>,
    _bus: Option<SessionBus>,
    _x11: Option<selkies_wm::x11::ManagerHandle>,
    /// What reaches the X11 manager's thread.
    x11_remote: Option<selkies_wm::x11::Remote>,
    /// Whether the capture compositor runs the policy and its Xwayland.
    wayland: bool,
}

/// The desktop as the window manager holds it: every window's place, state, and stacking, in
/// logical layout coordinates with each output's scale. `None` where no window manager runs
/// (`--wm` off, or one that failed or panicked), which is how a consumer learns that only the
/// picture describes the session. Blocks for up to two seconds on the thread that owns the
/// window manager, so an async caller runs it on a blocking thread.
pub fn desktop_view() -> Option<pixelflux::wm::DesktopView> {
    let (wayland, x11_remote) = backend()?;
    if wayland {
        pixelflux::desktop_view()
    } else {
        x11_remote?.view()
    }
}

/// Ask the window manager to act on a window (activate, close, minimize, and the like), as a
/// taskbar asks. False where no window manager runs or it does not know the window. Blocks as
/// [`desktop_view`] does.
pub fn window_request(id: pixelflux::wm::WindowId, request: pixelflux::wm::Request) -> bool {
    match backend() {
        Some((true, _)) => pixelflux::window_request(id, request),
        Some((false, Some(remote))) => remote.request(id, request),
        _ => false,
    }
}

/// Tell the window manager whether a client shows each window as one of its own. False where no
/// window manager runs. Blocks as [`desktop_view`] does.
pub fn shown_apart(on: bool) -> bool {
    match backend() {
        Some((true, _)) => pixelflux::shown_apart(on),
        Some((false, Some(remote))) => remote.shown_apart(on),
        _ => false,
    }
}

/// The agent screen the window manager keeps a seat of its own for: none where the seat is turned
/// off, as the agent's keys are the user's then and have to follow the one focus.
fn agent_screen_with_seat(
    rect: Option<pixelflux::wm::Rect>,
    seat_off: bool,
) -> Option<pixelflux::wm::Rect> {
    rect.filter(|_| !seat_off)
}

/// Push the active X11 agent-screen pixel rectangle in-process to the window manager without
/// blocking on an X server grab.
pub fn notify_agent_screen(rect: Option<pixelflux::wm::Rect>) -> bool {
    let rect = agent_screen_with_seat(rect, pixelflux::x11::computer_use::agent_seat_off());
    match backend() {
        Some((false, Some(remote))) => remote.notify_agent_screen(rect),
        _ => false,
    }
}

/// The session's mode: whether the shell runs, whether the menus or the server may switch it,
/// and whether the session's application runs; `None` where no window manager runs.
pub fn session_mode() -> Option<SessionMode> {
    let slot = SESSION.get()?.lock().ok()?;
    Some(slot.as_ref()?.control.mode())
}

/// Why the server's switch of the session's mode was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModeRefusal {
    #[error("No window manager runs")]
    NoWindowManager,
    #[error("The session's mode is locked or no desktop shell is installed")]
    Locked,
    #[error("The window manager did not answer")]
    NoAnswer,
}

/// Switch the session to the desktop or to the application alone for the server's operator,
/// through the window manager as its menus switch it, so the shell starts or stops and the
/// windows are laid out the same way; the switch is not kept for the next session. Answers the
/// mode as it stands after the switch. Blocks as [`desktop_view`] does.
pub fn set_desktop_mode(on: bool) -> Result<SessionMode, ModeRefusal> {
    let (wayland, x11_remote, control) = {
        let slot = SESSION
            .get()
            .ok_or(ModeRefusal::NoWindowManager)?
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let session = slot.as_ref().ok_or(ModeRefusal::NoWindowManager)?;
        (
            session.wayland,
            session.x11_remote.clone(),
            session.control.clone(),
        )
    };
    if !control.mode().server_switch {
        return Err(ModeRefusal::Locked);
    }
    let answered = if wayland {
        pixelflux::desktop_mode(on)
    } else {
        x11_remote.is_some_and(|remote| remote.desktop_mode(on))
    };
    if !answered {
        return Err(ModeRefusal::NoAnswer);
    }
    Ok(control.mode())
}

/// The address of the session bus the session's programs are started on, which is the one the
/// window manager started where the server's own environment named none; `None` where no
/// window manager runs.
pub fn session_bus_address() -> Option<String> {
    let env = SESSION.get()?.lock().ok()?.as_ref()?.env.clone();
    let env = env.lock().ok()?;
    env.get("DBUS_SESSION_BUS_ADDRESS").map(str::to_string)
}

/// The environment the session's programs are started in, as it stands now; `None` where no
/// window manager runs.
pub fn session_env() -> Option<SessionEnv> {
    let env = SESSION.get()?.lock().ok()?.as_ref()?.env.clone();
    let env = env.lock().ok()?;
    Some(env.clone())
}

/// Which backend the window manager runs on (true for the capture compositor) and, on X11,
/// what reaches its thread; `None` where the session started none.
fn backend() -> Option<(bool, Option<selkies_wm::x11::Remote>)> {
    let slot = SESSION.get()?.lock().ok()?;
    let session = slot.as_ref()?;
    Some((session.wayland, session.x11_remote.clone()))
}

/// Whether the capture compositor manages the session's X11 clients itself: its Xwayland is
/// rootless, bridged, and no screen of its own, so a second display is a second output and the
/// selection watchers have nothing to add.
pub fn owns_x11_session() -> bool {
    SESSION
        .get()
        .and_then(|slot| {
            slot.lock()
                .ok()
                .map(|s| s.as_ref().is_some_and(|s| s.wayland))
        })
        .unwrap_or(false)
}

static SESSION: OnceLock<Mutex<Option<Session>>> = OnceLock::new();

/// The environment the window manager starts programs in, as it stands now (Xwayland's display
/// joins it once that is up), for what the server launches from elsewhere, so an application
/// the apps panel starts finds the same desktop as one the shell or a menu starts: its session
/// bus and the Settings portal on it, `XDG_CURRENT_DESKTOP`, both display sockets, and the
/// device interposers. `None` where no window manager runs.
pub fn launch_env() -> Option<HashMap<String, String>> {
    let slot = SESSION.get()?.lock().unwrap_or_else(|p| p.into_inner());
    let env = slot.as_ref()?.env.lock().unwrap_or_else(|p| p.into_inner());
    Some(env.vars().into_iter().collect())
}

/// Write the launch environment to [`SESSION_ENV_FILE`] in the runtime directory, for what runs
/// beside the server as the same user and starts programs into the session.
///
/// The file is written to a temporary name of mode 0600 and renamed over the old one, so a
/// reader never sees half of it. It holds what the process environment holds, which every
/// process of the session user reads from `/proc` anyway, so it widens no one's reach. Nothing
/// is written without a runtime directory.
fn publish_session_env(env: &SessionEnv) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let Some(dir) = env
        .get("XDG_RUNTIME_DIR")
        .filter(|dir| dir.starts_with('/'))
        .map(std::path::PathBuf::from)
    else {
        debug!(target: "wm", "no runtime directory; the session's launch environment is not written");
        return;
    };
    let vars: std::collections::BTreeMap<String, String> = env.vars().into_iter().collect();
    let Ok(text) = serde_json::to_string_pretty(&vars) else {
        return;
    };
    let target = dir.join(SESSION_ENV_FILE);
    let tmp = dir.join(format!(".{SESSION_ENV_FILE}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, &target));
    match written {
        Ok(()) => {
            debug!(target: "wm", "the session's launch environment is in {}", target.display())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            warn!(target: "wm", "{}: the session's launch environment is not written: {e}", target.display());
        }
    }
}

/// What a service the session bus starts on demand is told of the session's displays, each
/// emptied where the session has none, since the bus cannot unset a variable it was started
/// with.
const ACTIVATION_DISPLAY_VARS: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];

/// What a service the session bus starts on demand is told of what the session is, where the
/// session names it, as `dbus-update-activation-environment` passes them.
const ACTIVATION_VARS: &[&str] = &[
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_DESKTOP",
    "DESKTOP_SESSION",
    "XDG_RUNTIME_DIR",
];

/// How long the session bus is given to take the session's displays.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether the session's bus is Selkies' own, which alone is told the session's displays
/// ([`update_activation_environment`]): one the window manager started, or the one the session
/// launcher started and named in [`crate::commands::session::OWN_BUS_VAR`]. A bus inherited
/// from a desktop the server runs inside is that desktop's, and what it activates belongs on
/// that desktop's displays, after the server has gone as well.
fn owns_bus(env: &SessionEnv, bus: Option<&SessionBus>) -> bool {
    bus.is_some_and(SessionBus::started)
        || env
            .get(crate::commands::session::OWN_BUS_VAR)
            .is_some_and(|own| !own.is_empty() && env.get("DBUS_SESSION_BUS_ADDRESS") == Some(own))
}

/// Tell the session bus the session's displays, for the services it starts on demand.
///
/// The bus a launcher or a container's init starts comes up before any display, and the one
/// [`SessionBus::ensure`] starts before Xwayland's, so a service it activates (a portal's
/// backend that opens a file dialog, any other helper with a window) would otherwise run with
/// the bus's own environment: no display, or a container's default that names nothing. Only a
/// bus Selkies started is told ([`owns_bus`]), and a bus that does not answer within
/// [`ACTIVATION_TIMEOUT`] is left as it was.
fn update_activation_environment(env: &SessionEnv) {
    let Some(address) = env
        .get("DBUS_SESSION_BUS_ADDRESS")
        .filter(|a| !a.is_empty())
    else {
        return;
    };
    let displays = ACTIVATION_DISPLAY_VARS
        .iter()
        .map(|var| (*var, env.get(var).unwrap_or("")));
    let named = ACTIVATION_VARS
        .iter()
        .filter_map(|var| env.get(var).map(|value| (*var, value)));
    let vars: HashMap<&str, &str> = displays.chain(named).collect();
    let updated = zbus::block_on(async {
        let connection = zbus::connection::Builder::address(address)
            .method_timeout(ACTIVATION_TIMEOUT)
            .build()
            .await?;
        zbus::fdo::DBusProxy::new(&connection)
            .await?
            .update_activation_environment(vars)
            .await
            .map_err(zbus::Error::from)
    });
    match updated {
        Ok(()) => {
            debug!(target: "wm", "the session bus starts its services on the session's displays")
        }
        Err(e) => warn!(target: "wm", "the session bus was not told the session's displays: {e}"),
    }
}

/// Start the window manager and, under `--desktop`, the shell, for the backend in use. Runs on
/// a blocking thread at startup, after the display is up and before the transports bind.
pub fn start(is_wayland: bool) {
    let (wm, desktop, policy, initial_agent_rect) = {
        let s = settings();
        let desktop = s.desktop();
        let initial_agent_rect = crate::display::active_agent_screen_rect(
            is_wayland,
            cfg!(windows),
            crate::remote::Machine::from_settings(&s).is_some(),
        )
        .map(|(x, y, w, h)| pixelflux::wm::Rect::new(x, y, w, h));
        let policy = SessionPolicy {
            desktop: desktop.on,
            locked: desktop.locked,
            switch: s.session_switch().on,
            maximize: s.wm_maximize().on,
            keep_maximized: s.wm_maximize().locked,
            restart_app: s.app_restart().on,
            shell: SHELL.to_string(),
            wm: Policy {
                decorations: s.wm_decorations().on,
                buttons: Buttons::parse(s.wm_buttons()),
                menus: s.wm_menus().on,
                keybinds: s.wm_keybinds().on,
                frame_rate: s
                    .range_default("framerate")
                    .map(|rate| rate.as_f64())
                    .filter(|rate| rate.is_finite() && *rate >= 1.0)
                    .map_or(60, |rate| rate.round().min(1000.0) as u32),
            },
        };
        (s.wm().on, desktop.on, policy, initial_agent_rect)
    };
    if !wm && !desktop {
        return;
    }
    let control = SessionControl::new(policy);
    let wayland_display = is_wayland
        .then(|| std::env::var("WAYLAND_DISPLAY").ok())
        .flatten();
    let x11_display = (!is_wayland)
        .then(|| std::env::var("DISPLAY").ok())
        .flatten();
    let mut env = SessionEnv::new(wayland_display.as_deref(), x11_display.as_deref());
    env.set_quiet_apps(!settings().app_logs().on);
    let preload = application_preload(|var| env.get(var).map(str::to_string));
    if !preload.is_empty() {
        env.set("LD_PRELOAD", &preload);
    }
    let bus = SessionBus::ensure(&mut env);
    let tell_bus = owns_bus(&env, bus.as_ref());
    if settings().pelorus().on {
        enable_accessibility(env.get("DBUS_SESSION_BUS_ADDRESS"));
        env.set(selkies_draw::apps::DESCRIBED_ENV, "1");
        selkies_draw::apps::describe_applications();
    }
    selkies_wm::appearance::start(&env, crate::files::dialogs::portal_hook());
    let env = Arc::new(Mutex::new(env));
    let session_env = env.clone();
    let session_control = control.clone();
    let x11 = if is_wayland {
        if !start_wayland(env, control, tell_bus) {
            return;
        }
        None
    } else {
        let Some(display) = x11_display else {
            error!(target: "wm", "window manager not started: no DISPLAY");
            return;
        };
        match selkies_wm::x11::spawn(&display, env.clone(), control.clone()) {
            Ok(handle) => {
                let seat_off = pixelflux::x11::computer_use::agent_seat_off();
                let rect = agent_screen_with_seat(initial_agent_rect, seat_off);
                let _ = handle.remote().set_agent_screen(rect);
                info!(target: "wm", "window manager on {display}{}", mode_words(&control));
                let known = env.lock().unwrap_or_else(|p| p.into_inner()).clone();
                publish_session_env(&known);
                if tell_bus {
                    update_activation_environment(&known);
                }
                start_autostart(env, Backend::X11, control);
                Some(handle)
            }
            Err(e) => {
                error!(target: "wm", "window manager not started: {e}");
                None
            }
        }
    };
    let slot = SESSION.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Session {
        env: session_env,
        control: session_control,
        _bus: bus,
        x11_remote: x11.as_ref().map(selkies_wm::x11::ManagerHandle::remote),
        _x11: x11,
        wayland: is_wayland,
    });
}

/// Turn accessibility on for the session before any of its applications start, which is when
/// Chromium-based ones decide whether to describe themselves at all (`pelorus::atspi`). The
/// session's environment then carries `selkies_draw::apps::DESCRIBED_ENV`, under which the
/// window manager's menus and the shell start those applications with the switch they fill
/// their trees under; one started any other way (a terminal, the `autostart` file) has to be
/// given the switch by what starts it.
fn enable_accessibility(session_bus: Option<&str>) {
    match pelorus::atspi::enable(session_bus) {
        Ok(_) => debug!(target: "pelorus", "accessibility is on for the session"),
        Err(e) => warn!(
            target: "pelorus",
            "applications will not describe their windows ({e}); Pelorus has screenshots alone"
        ),
    }
}

/// Hand the window manager the primary display's sanitized `color_scheme` (`light`, `dark`, or
/// `off` for none), which the desktop follows unless its user picked a scheme of their own
/// ([`selkies_wm::appearance`]). Returns at once. Without `--wm` nothing keeps the desktop's
/// appearance and the scheme is dropped.
pub fn browser_color_scheme(scheme: &str) {
    let scheme = match scheme {
        "light" => selkies_wm::appearance::BrowserScheme::Light,
        "dark" => selkies_wm::appearance::BrowserScheme::Dark,
        _ => return,
    };
    if !selkies_wm::appearance::browser_scheme(scheme) {
        debug!(target: "wm", "The browser asks for the {} scheme; no window manager keeps the desktop's appearance", scheme.name());
    }
}

/// How the startup line names the session's mode.
fn mode_words(control: &SessionControl) -> &'static str {
    match (control.desktop(), control.mode().switchable) {
        (true, true) => " with the desktop, switchable to the application alone",
        (true, false) => " with the desktop",
        (false, true) => " with the application alone, switchable to the desktop",
        (false, false) => " with the application alone",
    }
}

/// Install the engine in the compositor, start Xwayland, and run the shell under the session's
/// mode once Xwayland's display is known, on a thread of its own, after the `autostart` file;
/// `tell_bus` tells the session bus the displays then ([`owns_bus`]). False where the policy
/// could not be installed.
fn start_wayland(
    env: Arc<Mutex<SessionEnv>>,
    control: Arc<SessionControl>,
    tell_bus: bool,
) -> bool {
    let launcher = ShellLauncher::new(env.clone(), control.clone());
    let engine = selkies_wm::Engine::new(Backend::Wayland, Box::new(launcher));
    if let Err(e) = pixelflux::install_window_policy(Box::new(engine)) {
        error!(target: "wm", "window manager not installed: {e}");
        return false;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    if let Err(e) = pixelflux::start_xwayland(Some(tx)) {
        warn!(target: "wm", "Xwayland not started: {e}; X11 clients have no server");
    }
    info!(target: "wm", "window manager on the capture compositor{}", mode_words(&control));
    let result = std::thread::Builder::new()
        .name("selkies-wm-session".to_string())
        .spawn(move || {
            match rx.recv_timeout(XWAYLAND_WAIT) {
                Ok(display) => {
                    env.lock().unwrap_or_else(|p| p.into_inner()).set("DISPLAY", &format!(":{display}"));
                    info!(target: "wm", "Xwayland on display :{display}");
                }
                Err(_) => warn!(target: "wm", "Xwayland gave no display within {XWAYLAND_WAIT:?}; the desktop starts without one"),
            }
            let known = env.lock().unwrap_or_else(|p| p.into_inner()).clone();
            publish_session_env(&known);
            if tell_bus {
                update_activation_environment(&known);
            }
            start_autostart(env.clone(), Backend::Wayland, control.clone());
            let mut supervisor = ShellSupervisor::new(env, control);
            loop {
                let next = supervisor.poll(Instant::now());
                std::thread::sleep(next.saturating_duration_since(Instant::now()).max(Duration::from_millis(200)));
            }
        });
    if let Err(e) = result {
        error!(target: "wm", "session thread not started: {e}");
    }
    true
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use selkies_draw::appearance::{FOLLOW_BROWSER, user_changes};
    use selkies_draw::style;
    use selkies_wm::session::SessionEnv;

    use crate::session_screens::testing::{Owned, Scratch, isolated, run_isolated};

    #[test]
    fn a_seat_turned_off_leaves_the_manager_without_an_agent_screen() {
        let rect = Some(pixelflux::wm::Rect::new(7688, 0, 1280, 800));
        assert_eq!(super::agent_screen_with_seat(rect, false), rect);
        assert_eq!(super::agent_screen_with_seat(rect, true), None);
    }

    /// Waits up to five seconds for `check` to hold, the appearance looking at its configuration
    /// once a second.
    fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The scheme the Settings portal on a bus answers, as the portal numbers it.
    fn portal_scheme(address: &str) -> Option<u32> {
        zbus::block_on(async {
            let connection = zbus::connection::Builder::address(address)
                .build()
                .await
                .ok()?;
            let reply = connection
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Settings"),
                    "ReadOne",
                    &("org.freedesktop.appearance", "color-scheme"),
                )
                .await
                .ok()?;
            let value: zbus::OwnedVariant = reply.body().deserialize().ok()?;
            match &*value {
                zbus::Variant::U32(scheme) => Some(*scheme),
                _ => None,
            }
        })
    }

    #[test]
    #[ignore = "run by the_browsers_scheme_reaches_the_desktop_until_its_user_picks_one, in a process of its own"]
    fn the_browsers_scheme_reaches_the_desktop_until_its_user_picks_one_in_its_process() {
        if !isolated() {
            return;
        }
        let Ok(mut daemon) = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .map(Owned)
        else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let mut address = String::new();
        std::io::BufReader::new(daemon.0.stdout.take().expect("the daemon's address"))
            .read_line(&mut address)
            .expect("the daemon prints its address");
        let address = address.trim().to_string();
        let mut env = SessionEnv::new(None, None);
        env.set("DBUS_SESSION_BUS_ADDRESS", &address);
        selkies_wm::appearance::start(&env, None);

        let config = style::desktop_config_file();
        let value = |key: &str| {
            style::parse_values(&std::fs::read_to_string(&config).unwrap_or_default()).remove(key)
        };
        let gtk3 = selkies_draw::dirs::config_home().join("gtk-3.0/settings.ini");
        let gtk3_light = || {
            std::fs::read_to_string(&gtk3)
                .is_ok_and(|text| text.contains("gtk-application-prefer-dark-theme=0"))
        };
        eventually("the portal serves the default Dark scheme", || {
            portal_scheme(&address) == Some(1)
        });

        super::browser_color_scheme("light");
        eventually(
            "a light browser puts the Light scheme in the configuration",
            || value("color_popup").as_deref() == Some("#eff0f1"),
        );
        eventually("GTK is told the light scheme", gtk3_light);
        eventually("the portal serves the light scheme", || {
            portal_scheme(&address) == Some(2)
        });

        let picked = user_changes(&[("color_accent", "#b9671b".to_string())]);
        style::save_values(&config, &picked).expect("the user's pick is written");
        super::browser_color_scheme("dark");
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(
            value("color_accent").as_deref(),
            Some("#b9671b"),
            "the user's color stays"
        );
        assert_eq!(
            value("color_popup").as_deref(),
            Some("#eff0f1"),
            "a dark browser is not followed"
        );
        assert_eq!(value(FOLLOW_BROWSER).as_deref(), Some("false"));
        assert_eq!(portal_scheme(&address), Some(2));

        style::save_values(&config, &[(FOLLOW_BROWSER, "true".to_string())])
            .expect("following is turned back on");
        eventually("following again takes the browser's last scheme", || {
            value("color_popup").as_deref() == Some("#202326")
        });
        eventually("the portal serves the dark scheme", || {
            portal_scheme(&address) == Some(1)
        });
    }

    #[test]
    fn the_browsers_scheme_reaches_the_desktop_until_its_user_picks_one() {
        let home = Scratch::new("scheme");
        let config = home.path("config").display().to_string();
        let system = home.path("etc").display().to_string();
        let data = home.path("data").display().to_string();
        run_isolated(
            "wm::tests::the_browsers_scheme_reaches_the_desktop_until_its_user_picks_one_in_its_process",
            &[
                ("HOME", &home.text()),
                ("XDG_CONFIG_HOME", &config),
                ("XDG_CONFIG_DIRS", &system),
                ("XDG_DATA_HOME", &data),
            ],
        );
    }
}
