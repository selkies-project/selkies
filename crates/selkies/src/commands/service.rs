/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies service`: the Windows service that keeps a server running in the session a user is in.
//!
//! A server streams the desktop of its own session, and a service has none. So the service only
//! supervises: it runs as LocalSystem, opens no socket, reads nothing a client sends, and starts the
//! server in the active session with the token of the user there ([`session`](Windows::session),
//! [`start`](Windows::start)), whose files, sound, clipboard, and rights the server then has and no
//! more. It listens to what becomes of the sessions (a console connect, a logon, a logoff, a lock,
//! and an unlock) and looks by itself every [`LOOK`], since a notice can be missed:
//!
//! - The console's session comes first, then one a remote desktop shows. Where another becomes the
//!   active one, the server is ended in the old and started in the new.
//! - A server that ends is started again after a pause that doubles ([`Backoff`]). A session's change
//!   ends the pause.
//! - Before a logon and after a logoff there is no user, and nothing runs.
//!
//! The server ends in order when the service closes its standard input, and by its job object when it
//! does not, or when the service itself is killed. It writes its log into the state directory of its
//! user; the service writes to the system's event log.
//!
//! The service runs the program from where `install` found it, so `install` refuses one that an
//! account without administrator rights could exchange for its own, and an argument that is a secret or
//! an address that carries one, since every account may read how a service is started.
//!
//! The lock screen and the prompt for administrator rights are drawn on a desktop of their own that a
//! user's program neither sees nor reaches; the server streams the session again once that is gone.
//! Where the arguments turn `secure_desktop` on, the service starts a helper beside the server that
//! shows it (`secure_desktop`): this program with the service's own token, in the server's session.
//! Only the arguments decide, which only an administrator sets; the user's environment and settings
//! do not. Of the helper the service reads one byte ([`helper::PRESS`]), which says that Ctrl+Alt+Del
//! was asked for at the console, and presses it, since the console takes it from a service and from no
//! program of its session. A helper that says anything else is ended.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE, HANDLE,
    HANDLE_FLAG_INHERIT, HLOCAL, LocalFree, NO_ERROR, SetHandleInformation, WAIT_TIMEOUT,
    WIN32_ERROR,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS,
    TOKEN_DUPLICATE, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::READ_CONTROL;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE, REPORT_EVENT_TYPE,
    RegisterEventSourceW, ReportEventW,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_SESSION_INFOW, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_SESSIONCHANGE,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SESSIONCHANGE,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG,
    SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_RUNNING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::CommandLineToArgvW;
use windows::core::{Error, HSTRING, PCWSTR, PWSTR, w};

use selkies_winsec::acl::{Descriptor, SYSTEM, token_user};
use selkies_winsec::files::{Others, check_for_one_user};

use crate::http::listen::{ListenError, bind_listen_sockets, resolve_listen_addresses};
use crate::secure_desktop::helper;
use crate::secure_desktop::wire::Refusal;
use crate::server::SUPERVISED;
use crate::server::job::Job;
use crate::settings::{SECRET_FILES, Settings, refuse_open_args, scan_args};

mod attention;
mod forget;
mod password;
mod source;

/// The service's name, for the service control manager and the event log.
const NAME: PCWSTR = w!("Selkies");
/// How often the service looks for a session it was told nothing of.
const LOOK: Duration = Duration::from_secs(30);
/// How long a server has to end in order.
const ORDERLY: Duration = Duration::from_secs(10);
/// How long a helper has.
const HELPER_ORDERLY: Duration = Duration::from_secs(3);
/// What the service starts the helper with, before the numbers of the server's process and of the
/// handle the helper asks through.
const HELPER: &str = "secure-desktop";
/// What the service needs of LocalSystem's privileges, everything else being taken from it: reading a
/// session's token, and starting a process with it.
const PRIVILEGES: &str =
    "SeTcbPrivilege\0SeAssignPrimaryTokenPrivilege\0SeIncreaseQuotaPrivilege\0\0";
/// `DELETE`, the right to remove a service.
const DELETE: u32 = 0x1_0000;

const USAGE: &str = "usage: selkies service <command>
commands:
  install [server arguments]  keep a server with these arguments running in the session of whoever is signed in
  uninstall                   stop the service and remove it
  password                    ask for the password of this user's server and keep it in the user's profile
  forget                      remove the certificate, the password, Pelorus's models and agents, the logs, and, once put back, the saved display layout of this user
  run [server arguments]      what the service control manager runs
install and uninstall need a prompt that was started as administrator. `password` puts the password of the user who runs it
into AppData\\Local\\Selkies\\password.txt in their profile, which --basic-auth-password-file names; the user's
environment variables may hold it as well.";

/// Run `selkies service` with the arguments after the command's name; its exit status.
pub fn main(args: &[String], prog: &str) -> i32 {
    let done = match args.split_first() {
        Some((verb, rest)) if verb == "install" => install(rest),
        Some((verb, rest)) if verb == "uninstall" && rest.is_empty() => uninstall(),
        Some((verb, rest)) if verb == "password" && rest.is_empty() => password::set(),
        Some((verb, rest)) if verb == "forget" && rest.is_empty() => forget::forget(),
        Some((verb, rest)) if verb == "run" => run(rest),
        // It prints nothing, however it ends.
        Some((verb, [server, asks])) if verb == HELPER => {
            let ended = match (server.parse(), asks.parse()) {
                (Ok(server), Ok(asks)) => helper::run(server, asks),
                _ => Err("only the service starts this".to_string()),
            };
            return match ended {
                Ok(()) => 0,
                Err(error) => {
                    note_warning(&format!("The secure-desktop helper ended: {error}"));
                    1
                }
            };
        }
        Some((verb, _)) if verb == "--help" || verb == "-h" => {
            println!("{USAGE}");
            return 0;
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match done {
        Ok(text) => {
            println!("{prog}: {text}");
            0
        }
        Err(error) => {
            eprintln!("{prog}: {error}");
            if args.first().is_some_and(|verb| verb == "install") {
                // The Windows installer runs this and shows nothing of what it prints.
                note_warning(&format!("The service was not installed: {error}."));
            }
            1
        }
    }
}

/// The settings of a server that Explorer started, resolved by `resolve`: a password is asked for
/// where none is set, and the window says where the page is. None where the service serves it, or where
/// something else has the port, which the window then says until it is closed.
pub fn from_explorer(resolve: impl Fn() -> Settings) -> Option<Settings> {
    // Windows keeps a folder that a program runs in, and the installer could not remove its own.
    let _ = std::env::set_current_dir(crate::core::expand_user("~"));
    let mut settings = resolve();
    let mut set = None;
    if crate::http::lacks_password(&settings) {
        match password::first() {
            Ok(path) => {
                settings = resolve();
                set = Some(path);
            }
            Err(error) => println!("\nNo password is set: {error}."),
        }
    }
    let env = |name: &str| std::env::var(name).ok();
    if runs()
        && let Some(args) = installed_with()
        && let Some(text) =
            password::left_to_the_service(&args, set.as_deref(), &settings, &env, answers)
    {
        println!("\nSelkies: {text}.");
        crate::server::hold_window();
        return None;
    }
    if !crate::http::lacks_password(&settings) {
        if let Some(port) = taken(&settings) {
            println!(
                "\nSelkies: nothing was started: port {port} is taken on this computer, by another program, by \
                 Selkies in another window, or by Windows. Close what has it, or start the server in a prompt with \
                 another port, as in \"selkies.exe --port=9000\"."
            );
            crate::server::hold_window();
            return None;
        }
        println!(
            "Open {} in a browser on this computer and sign in as {}. Closing this window ends the server.",
            crate::http::local_page(&settings),
            settings.basic_auth_user()
        );
    }
    Some(settings)
}

/// The port a server with the settings `s` would open and something on this computer has already.
fn taken(s: &Settings) -> Option<u16> {
    let ports = crate::http::ports(s).into_iter();
    ports
        .filter_map(|port| u16::try_from(port).ok())
        .find(|port| {
            let opened = resolve_listen_addresses(s.addr(), *port)
                .and_then(|at| bind_listen_sockets(s.addr(), &at));
            // The other program may keep the port to itself, and Windows some for its own use.
            let taken = [io::ErrorKind::AddrInUse, io::ErrorKind::PermissionDenied];
            matches!(opened, Err(ListenError::Bind { errno, .. }) if taken.contains(&errno.kind()))
        })
}

/// Whether something on this computer answers at the TCP port `port`.
fn answers(port: i64) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    let Ok(port) = u16::try_from(port) else {
        return false;
    };
    [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ]
    .into_iter()
    .any(|host| {
        // Windows tries a refused address again for two seconds.
        let within = Duration::from_millis(500);
        TcpStream::connect_timeout(&SocketAddr::new(host, port), within).is_ok()
    })
}

/// What `error` means to whoever asked for `what`.
fn explain(what: &str, error: Error) -> String {
    let is = |known: WIN32_ERROR| error.code() == known.to_hresult();
    if is(ERROR_ACCESS_DENIED) {
        format!("{what} needs administrator rights; start the prompt with \"Run as administrator\"")
    } else if is(ERROR_SERVICE_EXISTS) {
        "the service is installed already; uninstall it to change how it starts the server".into()
    } else if is(ERROR_SERVICE_MARKED_FOR_DELETE) {
        "the service that was removed is still held open; close the Services window and Task Manager, or restart \
         Windows, and try again"
            .into()
    } else if is(ERROR_SERVICE_DOES_NOT_EXIST) {
        "the service is not installed".into()
    } else if is(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) {
        "only the service control manager runs this; use `selkies service install`".into()
    } else {
        format!("{what} failed: {error}")
    }
}

/// `argument` as one word of a command line, the way a C program's start-up code parts it again: a
/// quote is escaped, and so are the backslashes before one.
fn quoted(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_string();
    }
    let mut word = String::from("\"");
    let mut slashes = 0;
    for letter in argument.chars() {
        if letter == '\\' {
            slashes += 1;
            continue;
        }
        let kept = if letter == '"' {
            slashes * 2 + 1
        } else {
            slashes
        };
        word.extend(std::iter::repeat_n('\\', kept));
        word.push(letter);
        slashes = 0;
    }
    word.extend(std::iter::repeat_n('\\', slashes * 2));
    word.push('"');
    word
}

/// The command line that runs `program` with `args`.
fn command_line(program: &Path, args: &[&str]) -> String {
    let mut line = format!("\"{}\"", program.display());
    for argument in args {
        line.push(' ');
        line.push_str(&quoted(argument));
    }
    line
}

/// Refuse a file of `args` with a secret in it that more than one user may read, since no server the
/// service starts would believe it ([`SECRET_FILES`]). One that is not there yet, and one named from
/// the profile of whoever is signed in, is left to the server, which looks for itself.
fn check_files(args: &[String]) -> Result<(), String> {
    let (given, _) = scan_args(args);
    for name in SECRET_FILES {
        let Some(path) = given.get(name).map(|path| Path::new(path.trim())) else {
            continue;
        };
        if !path.is_absolute() {
            continue;
        }
        match check_for_one_user(path, Others::MayNothing) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(format!(
                    "{name} names a file with a secret in it, which no one may read but SYSTEM, the Administrators, \
                     and the one user who streams: {error}; set that with icacls \"{}\" /inheritance:r /grant:r \
                     \"USER:R\" \"*S-1-5-18:F\" \"*S-1-5-32-544:F\", or name a file from the user's own profile, \
                     such as AppData\\Local\\Selkies\\{}",
                    path.display(),
                    path.file_name().unwrap_or_default().display()
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The variable an argument names as `%NAME%`, if any. Windows fills those in as it starts a service,
/// with SYSTEM's values, whoever the server then runs as.
fn variable(argument: &str) -> Option<&str> {
    let mut parts = argument.split('%').skip(1).peekable();
    while let Some(name) = parts.next() {
        // Without a second sign behind it, it is no name.
        parts.peek()?;
        if std::env::var_os(name).is_some_and(|_| !name.is_empty()) {
            return Some(name);
        }
    }
    None
}

/// Whether the service's arguments ask for a helper beside the server. The other settings are left
/// alone: resolving them all opens the password file, and the service, as SYSTEM, would follow
/// whatever link the user left at that name.
fn helped(args: &[String]) -> bool {
    let (given, _) = scan_args(args);
    given.get("secure_desktop").is_some_and(|value| {
        let own = [format!("--secure-desktop={value}")];
        Settings::parse(&own, &|_| None).secure_desktop().on
    })
}

/// The program itself, at the path the service is to run it from.
fn program() -> Result<PathBuf, String> {
    let found = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("the program's own path is unknown: {error}"))?;
    let text = found.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(network) if network.starts_with("UNC") => {
            Err("a service does not run from a network share".to_string())
        }
        Some(plain) => Ok(PathBuf::from(plain)),
        None => Ok(found),
    }
}

/// A handle of the service control manager's, closed on drop.
struct Service(SC_HANDLE);

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// The service control manager, opened for `access`.
fn manager(access: u32) -> windows::core::Result<Service> {
    // SAFETY: no pointer but the null ones that name this machine and its database.
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Service)
}

/// Install the service, starting the server with `args`, and start it.
fn install(args: &[String]) -> Result<String, String> {
    refuse_open_args(args).map_err(|why| {
        format!(
            "every account can read how a service is started, and {why}; set it in the environment variables of the \
             user who streams"
        )
    })?;
    check_files(args)?;
    if let Some(name) = args.iter().find_map(|argument| variable(argument)) {
        return Err(format!(
            "Windows fills in %{name}% as it starts the service, with the value SYSTEM has and not the user who \
             streams: set the setting that has it in the environment variables of that user, or write it out"
        ));
    }
    let program = program()?;
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
        .map_err(|error| explain("installing the service", error))?;
    selkies_winsec::files::check_program(&program).map_err(|error| {
        format!(
            "the service would run a program that others can exchange: {error}; put Selkies into a folder only \
             administrators change, such as one in Program Files, from a prompt started as administrator"
        )
    })?;
    let mut line = vec!["service", "run"];
    line.extend(args.iter().map(String::as_str));
    let configured = |error| explain("setting the service up", error);
    // SAFETY: every string and structure outlives the call it is handed to.
    unsafe {
        let service = Service(
            CreateServiceW(
                manager.0,
                NAME,
                w!("Selkies"),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &HSTRING::from(command_line(&program, &line)),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .map_err(|error| explain("installing the service", error))?,
        );
        if let Err(error) = configure(&service) {
            // Half set up it would run with every privilege and stay down once it failed.
            let _ = DeleteService(service.0);
            return Err(configured(error));
        }
        // Where it fails, the Event Viewer says of an entry that its description cannot be found and
        // shows the text below that, so the service is installed all the same.
        let _ = source::register(&program);
        StartServiceW(service.0, None).map_err(|error| explain("starting the service", error))?;
    }
    Ok("installed and started; the server runs in the session of whoever is signed in".to_string())
}

/// Describe `service`, have it started again whenever it fails, and take from it what it does not
/// need.
fn configure(service: &Service) -> windows::core::Result<()> {
    let set = |what: SERVICE_CONFIG, info: *const std::ffi::c_void| {
        // SAFETY: `info` is the structure `what` names, and outlives the call.
        unsafe { ChangeServiceConfig2W(service.0, what, Some(info)) }
    };
    let mut text: Vec<u16> =
        "Keeps the Selkies server running in the session of the user who is signed in.\0"
            .encode_utf16()
            .collect();
    let description = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(text.as_mut_ptr()),
    };
    set(SERVICE_CONFIG_DESCRIPTION, (&raw const description).cast())?;
    let mut again = [5_000, 30_000, 120_000].map(|delay| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: delay,
    });
    let actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        cActions: again.len() as u32,
        lpsaActions: again.as_mut_ptr(),
        ..Default::default()
    };
    set(SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const actions).cast())?;
    // An end with an error counts as a failure too, not a crash alone.
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: true.into(),
    };
    set(
        SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
        (&raw const flag).cast(),
    )?;
    let mut names: Vec<u16> = PRIVILEGES.encode_utf16().collect();
    let privileges = SERVICE_REQUIRED_PRIVILEGES_INFOW {
        pmszRequiredPrivileges: PWSTR(names.as_mut_ptr()),
    };
    set(
        SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
        (&raw const privileges).cast(),
    )
}

/// Stop the service, wait for its end, and remove it.
fn uninstall() -> Result<String, String> {
    let failed = |error| explain("removing the service", error);
    let manager = manager(SC_MANAGER_CONNECT).map_err(failed)?;
    // SAFETY: the handles are open, and the status outlives the calls that fill it.
    unsafe {
        let service = Service(
            OpenServiceW(
                manager.0,
                NAME,
                SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE,
            )
            .map_err(failed)?,
        );
        let mut status = SERVICE_STATUS::default();
        match ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) {
            Err(error) if error.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {}
            stopped => stopped.map_err(failed)?,
        }
        let by = Instant::now() + ORDERLY * 2;
        while QueryServiceStatus(service.0, &mut status).is_ok()
            && status.dwCurrentState != SERVICE_STOPPED
            && Instant::now() < by
        {
            std::thread::sleep(Duration::from_millis(200));
        }
        DeleteService(service.0).map_err(failed)?;
    }
    source::forget();
    Ok("removed".to_string())
}

/// The arguments the service starts the server with, which every account may read; none where there is
/// no service.
fn installed_with() -> Option<Vec<String>> {
    let manager = manager(SC_MANAGER_CONNECT).ok()?;
    let mut size = 0;
    // SAFETY: the handles are open. The first call is told of no room and says how much it needs; the
    // second fills a buffer of that size, aligned as the structure is, whose strings are read while it
    // is there.
    let line = unsafe {
        let service = Service(OpenServiceW(manager.0, NAME, SERVICE_QUERY_CONFIG).ok()?);
        let _ = QueryServiceConfigW(service.0, None, 0, &mut size);
        let mut room = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        let config = room.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        QueryServiceConfigW(service.0, Some(config), size, &mut size).ok()?;
        (*config).lpBinaryPathName.to_string().ok()?
    };
    Some(server_arguments(&line))
}

/// The arguments after `service run` in the command line of a service, the reverse of
/// [`command_line`].
fn server_arguments(line: &str) -> Vec<String> {
    let mut count = 0;
    // SAFETY: the list is the callee's allocation of `count` strings, read and freed here.
    let words: Vec<String> = unsafe {
        let words = CommandLineToArgvW(&HSTRING::from(line), &mut count);
        if words.is_null() {
            return Vec::new();
        }
        let found = std::slice::from_raw_parts(words, count as usize)
            .iter()
            .map(|word| word.to_string().unwrap_or_default())
            .collect();
        LocalFree(Some(HLOCAL(words.cast())));
        found
    };
    words.into_iter().skip(3).collect()
}

/// Whether the service is installed and runs.
pub(super) fn runs() -> bool {
    let Ok(manager) = manager(SC_MANAGER_CONNECT) else {
        return false;
    };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handles are open, and the status outlives the call that fills it.
    let asked = unsafe {
        OpenServiceW(manager.0, NAME, SERVICE_QUERY_STATUS)
            .map(Service)
            .and_then(|service| QueryServiceStatus(service.0, &mut status))
    };
    asked.is_ok() && status.dwCurrentState == SERVICE_RUNNING
}

/// What the supervisor hears of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// The service is to stop.
    Stop,
    /// Something became of a session.
    Session,
    /// The server started as the one of this number ended.
    Ended(u64),
}

/// The pause before a server is started again: one second, doubling to a minute with every one that
/// did not run for a minute.
#[derive(Default)]
struct Backoff {
    failures: u32,
    started: Option<Instant>,
}

impl Backoff {
    const SETTLED: Duration = Duration::from_secs(60);
    /// The failures in a row that bring the pause to its longest.
    const DOUBLINGS: u32 = 7;

    /// A server started at `now`.
    fn started(&mut self, now: Instant) {
        self.started = Some(now);
    }

    /// Whether what becomes of the server is worth an entry: not once it keeps failing at the longest
    /// pause, which would be two a minute for as long as somebody is signed in.
    fn told(&self) -> bool {
        self.failures <= Self::DOUBLINGS
    }

    /// It ended, or never started, at `now`; how long to wait.
    fn failed(&mut self, now: Instant) -> Duration {
        let ran = self.started.take().map(|then| now.duration_since(then));
        if ran.is_some_and(|ran| ran >= Self::SETTLED) {
            self.failures = 0;
        }
        self.failures += 1;
        Duration::from_secs(1 << (self.failures - 1).min(Self::DOUBLINGS - 1)).min(Self::SETTLED)
    }
}

/// What the supervisor acts on: Windows, or a test's stand-in.
trait Host {
    /// A running server; dropping it ends it.
    type Server;
    /// The session a server belongs in now, if a user is in one.
    fn session(&mut self) -> Option<u32>;
    /// Start a server in `session`, whose end is told as [`Event::Ended`] with `number`.
    fn start(&mut self, session: u32, number: u64) -> Result<Self::Server, String>;
    /// Look after what runs beside `server`.
    fn tend(&mut self, server: &mut Self::Server);
    /// End `server` in order, or by force where it does not.
    fn stop(&mut self, server: Self::Server);
    /// Note what happened.
    fn note(&mut self, warning: bool, text: &str);
}

/// Keep a server in the session a user is in until [`Event::Stop`].
fn supervise<H: Host>(host: &mut H, events: &Receiver<Event>) {
    let mut running: Option<(u32, u64, H::Server)> = None;
    let mut backoff = Backoff::default();
    let mut not_before = Instant::now();
    let mut number = 0;
    loop {
        let wanted = host.session();
        if let Some((session, _, server)) =
            running.take_if(|(session, ..)| Some(*session) != wanted)
        {
            host.stop(server);
            host.note(
                false,
                &format!("The server of session {session} was ended."),
            );
            backoff = Backoff::default();
            not_before = Instant::now();
        }
        let now = Instant::now();
        if let Some(session) = wanted
            && running.is_none()
            && now >= not_before
        {
            number += 1;
            match host.start(session, number) {
                Ok(server) => {
                    if backoff.told() {
                        host.note(false, &format!("A server runs in session {session}."));
                    }
                    backoff.started(now);
                    running = Some((session, number, server));
                }
                Err(error) => {
                    let pause = backoff.failed(now);
                    if backoff.told() {
                        host.note(
                            true,
                            &format!(
                                "No server could be started in session {session}, again in {} s: {error}",
                                pause.as_secs()
                            ),
                        );
                    }
                    not_before = now + pause;
                }
            }
        }
        if let Some((_, _, server)) = &mut running {
            host.tend(server);
        }
        let wait = if wanted.is_some() && running.is_none() {
            not_before.saturating_duration_since(Instant::now())
        } else {
            LOOK
        };
        match events.recv_timeout(wait) {
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => {
                if let Some((_, _, server)) = running {
                    host.stop(server);
                }
                return;
            }
            Ok(Event::Session) => {
                if running.is_none() {
                    backoff = Backoff::default();
                    not_before = Instant::now();
                }
            }
            Ok(Event::Ended(which)) => {
                if running.take_if(|(_, number, _)| *number == which).is_some() {
                    let now = Instant::now();
                    let pause = backoff.failed(now);
                    if backoff.told() {
                        host.note(true, &ended(pause));
                    }
                    not_before = now + pause;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// What is noted of a server that ended and is started again after `pause`.
fn ended(pause: Duration) -> String {
    let more = if pause < Backoff::SETTLED {
        ""
    } else {
        " It is started again each minute from now on, which is noted no more until one runs for a minute."
    };
    format!(
        "The server ended, again in {} s. Why, its log says: AppData\\Local\\Selkies\\server.log in the profile of \
         the user who is signed in.{more}",
        pause.as_secs()
    )
}

/// The session a server belongs in: the console's where a user is in it, else the first of `active`,
/// the ones a screen shows. Session 0 is the services'.
fn active_session(console: u32, active: &[u32], has_user: impl Fn(u32) -> bool) -> Option<u32> {
    std::iter::once(console)
        .chain(active.iter().copied())
        .find(|session| !matches!(*session, 0 | u32::MAX) && has_user(*session))
}

/// The entries of the environment block at `block`.
///
/// # Safety
/// `block` is one: strings that each end with a NUL, and an empty one behind the last.
unsafe fn entries(mut block: *const u16) -> Vec<String> {
    let mut found = Vec::new();
    // SAFETY: the caller's; the walk ends at the empty string.
    unsafe {
        while *block != 0 {
            let entry = PCWSTR(block);
            let length = entry.len();
            found.push(String::from_utf16_lossy(entry.as_wide()));
            block = block.add(length + 1);
        }
    }
    found
}

/// The environment block of `entries` with `name` set to `value`, in the order Windows keeps one in.
fn environment(mut entries: Vec<String>, name: &str, value: &str) -> Vec<u16> {
    let named = |entry: &String| {
        // The entries that hold a drive's folder start with the sign itself (`=C:=C:\`).
        let end = entry.char_indices().skip(1).find(|(_, sign)| *sign == '=');
        entry[..end.map_or(entry.len(), |(at, _)| at)].to_uppercase()
    };
    entries.retain(|entry| named(entry) != name.to_uppercase());
    entries.push(format!("{name}={value}"));
    entries.sort_by_cached_key(named);
    let mut block: Vec<u16> = Vec::new();
    for entry in entries {
        block.extend(entry.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// The sessions, tokens, and processes of this machine.
struct Windows {
    program: PathBuf,
    args: Vec<String>,
    /// Whether a helper runs beside the server.
    helped: bool,
    events: Sender<Event>,
}

/// A server the service started. The job goes last, so that a drop alone ends it.
struct Running {
    /// Closing it asks the server to end.
    input: Option<io::PipeWriter>,
    process: Arc<OwnedHandle>,
    session: u32,
    /// The number of its process.
    number: u32,
    helper: Option<Helper>,
    /// No helper could be started, which was said.
    alone: bool,
    _job: Job,
}

/// A helper the service started beside a server. The job goes last here too.
struct Helper {
    /// Its input, which its answers go through. Closing it asks the helper to end.
    input: Arc<Mutex<Option<io::PipeWriter>>>,
    process: OwnedHandle,
    _job: Job,
}

impl Helper {
    fn runs(&self) -> bool {
        // SAFETY: the handle is the helper's and open.
        unsafe { WaitForSingleObject(HANDLE(self.process.as_raw_handle()), 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Helper {
    /// Let it release the keys that are down before its job ends it.
    fn drop(&mut self) {
        drop(self.input.lock().unwrap_or_else(|e| e.into_inner()).take());
        // SAFETY: as above.
        unsafe {
            WaitForSingleObject(
                HANDLE(self.process.as_raw_handle()),
                HELPER_ORDERLY.as_millis() as u32,
            )
        };
        // One that ended while it pressed Ctrl+Alt+Del has left the policy for that set.
        attention::recover();
    }
}

/// What a program is started with.
struct Start<'a> {
    token: HANDLE,
    args: &'a [&'a str],
    /// The environment block, or the service's own.
    environment: Option<&'a [u16]>,
    /// The folder to start in, or the service's own.
    folder: Option<&'a HSTRING>,
    /// What it reads. It has no output: what it prints goes nowhere.
    input: &'a io::PipeReader,
    /// Another pipe it inherits, whose handle its arguments name.
    asks: Option<&'a io::PipeWriter>,
    /// Who may do what to the process, or the default: its user may do everything.
    list: Option<&'a Descriptor>,
}

/// What a user's programs may do to a server that has a helper: see it, wait for it, and end it.
/// Writing its memory, starting a thread in it, and taking its handles, the helper's pipe among them,
/// are left out.
const WATCH: u32 = PROCESS_QUERY_INFORMATION.0
    | PROCESS_QUERY_LIMITED_INFORMATION.0
    | PROCESS_SYNCHRONIZE.0
    | PROCESS_TERMINATE.0
    | READ_CONTROL.0;

/// The list of the process of a server that has a helper, for a server of `user`'s: SYSTEM's, so that
/// the user's programs cannot change it back. It makes taking the server over dearer and keeps
/// nobody from it: the threads the server starts are open to its user, whose environment and files
/// steer it too.
fn watched_list(user: &str) -> String {
    format!("O:{SYSTEM}D:P(A;;GA;;;{SYSTEM})(A;;{WATCH:#x};;;{user})")
}

/// A process of the service's, in a job of its own.
struct Started {
    process: OwnedHandle,
    number: u32,
    job: Job,
}

/// Do `press` for each request in `asked`, until that ends or `press` finds nobody to answer. A byte
/// that is none ends it too, and comes back: whoever wrote it is not a helper that works, and what
/// follows is no more of a request.
fn hear(asked: &mut impl Read, mut press: impl FnMut() -> bool) -> Option<u8> {
    let mut said = [0];
    while asked.read_exact(&mut said).is_ok() {
        if said[0] != helper::PRESS {
            return Some(said[0]);
        }
        if !press() {
            break;
        }
    }
    None
}

impl Windows {
    /// The token of the user in `session`, whom only LocalSystem may ask for.
    fn token(session: u32) -> windows::core::Result<OwnedHandle> {
        let mut token = HANDLE::default();
        // SAFETY: the token is this function's to give.
        unsafe {
            WTSQueryUserToken(session, &mut token)?;
            Ok(OwnedHandle::from_raw_handle(token.0))
        }
    }

    /// The sessions a screen shows.
    fn active() -> Vec<u32> {
        let mut found: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count = 0;
        // SAFETY: the list is the callee's allocation of `count` entries, read and freed here.
        unsafe {
            if WTSEnumerateSessionsW(None, 0, 1, &mut found, &mut count).is_err() {
                return Vec::new();
            }
            let active = std::slice::from_raw_parts(found, count as usize)
                .iter()
                .filter(|session| session.State == WTSActive)
                .map(|session| session.SessionId)
                .collect();
            WTSFreeMemory(found.cast());
            active
        }
    }

    /// The environment a program of the user behind `token` starts with, the mark of a supervised
    /// server in it, and the folder of the user's profile.
    fn surroundings(token: HANDLE) -> windows::core::Result<(Vec<u16>, HSTRING)> {
        let mut block = std::ptr::null_mut();
        // SAFETY: the block is the callee's allocation, read and freed here.
        let found = unsafe {
            CreateEnvironmentBlock(&mut block, Some(token), false)?;
            let found = entries(block.cast());
            let _ = DestroyEnvironmentBlock(block);
            found
        };
        let home = found
            .iter()
            .find_map(|entry| entry.strip_prefix("USERPROFILE="))
            .map(HSTRING::from)
            .unwrap_or_default();
        Ok((environment(found, SUPERVISED, "1"), home))
    }

    /// The service's own token for a process in `session`.
    fn own_token(session: u32) -> windows::core::Result<OwnedHandle> {
        let (mut own, mut token) = (HANDLE::default(), HANDLE::default());
        // SAFETY: both tokens are this function's, and the number is as long as it says.
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut own)?;
            let own = OwnedHandle::from_raw_handle(own.0);
            DuplicateTokenEx(
                HANDLE(own.as_raw_handle()),
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            )?;
            let token = OwnedHandle::from_raw_handle(token.0);
            SetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenSessionId,
                (&raw const session).cast(),
                size_of::<u32>() as u32,
            )?;
            Ok(token)
        }
    }

    /// Start this program on the user's desktop of its token's session, in a job.
    fn launch(&self, start: &Start<'_>) -> Result<Started, String> {
        let mut line: Vec<u16> = command_line(&self.program, start.args)
            .encode_utf16()
            .chain([0])
            .collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let job = Job::new().map_err(|error| format!("no job object: {error}"))?;
        let asks = start.asks.map(|asks| HANDLE(asks.as_raw_handle()));
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: HANDLE(start.input.as_raw_handle()),
            ..Default::default()
        };
        let list = start.list.map(Descriptor::attributes);
        let inherit = |handle| {
            // SAFETY: the handle is open for as long as `start` borrows it.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        };
        let mut started = PROCESS_INFORMATION::default();
        // SAFETY: every string and structure outlives the call, the block and the command line end
        // with their NULs, and the two handles are this function's own. The handles that are
        // inherited are the ends of the pipes the process is given, since the service starts one
        // process at a time and lets those ends go before the next.
        unsafe {
            inherit(startup.hStdInput)
                .and_then(|()| asks.map_or(Ok(()), inherit))
                .and_then(|()| {
                    CreateProcessAsUserW(
                        Some(start.token),
                        PCWSTR::null(),
                        Some(PWSTR(line.as_mut_ptr())),
                        list.as_ref().map(std::ptr::from_ref),
                        None,
                        true,
                        CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
                        start.environment.map(|block| block.as_ptr().cast()),
                        start
                            .folder
                            .map_or(PCWSTR::null(), |folder| PCWSTR(folder.as_ptr())),
                        &raw const startup,
                        &raw mut started,
                    )
                })
                .map_err(|error| error.to_string())?;
            let process = OwnedHandle::from_raw_handle(started.hProcess.0);
            let thread = OwnedHandle::from_raw_handle(started.hThread.0);
            // It runs no instruction before it is in the job.
            if let Err(error) = job.take(started.hProcess) {
                let _ = TerminateProcess(started.hProcess, 1);
                return Err(format!(
                    "the process could not be put into its job: {error}"
                ));
            }
            ResumeThread(HANDLE(thread.as_raw_handle()));
            Ok(Started {
                process,
                number: started.dwProcessId,
                job,
            })
        }
    }

    /// Start the helper of the server whose process is `server`, and press Ctrl+Alt+Del for `session`
    /// whenever it says so.
    fn help(&self, session: u32, server: u32) -> Result<Helper, String> {
        let token = Self::own_token(session)
            .map_err(|error| format!("no token for the helper: {error}"))?;
        let no_pipe = |error: io::Error| format!("no pipe: {error}");
        let (reads, answers) = io::pipe().map_err(no_pipe)?;
        let (mut asked, writes) = io::pipe().map_err(no_pipe)?;
        let number = server.to_string();
        let handle = writes.as_raw_handle().addr().to_string();
        let started = self.launch(&Start {
            token: HANDLE(token.as_raw_handle()),
            args: &["service", HELPER, &number, &handle],
            environment: None,
            folder: None,
            input: &reads,
            asks: Some(&writes),
            list: None,
        })?;
        drop((reads, writes));
        let input = Arc::new(Mutex::new(Some(answers)));
        let answers = input.clone();
        std::thread::spawn(move || {
            let heard = hear(&mut asked, || {
                let answer = press_attention(session).map_or_else(|refusal| refusal as u8, |()| 0);
                let mut input = answers.lock().unwrap_or_else(|e| e.into_inner());
                input
                    .as_mut()
                    .is_some_and(|input| input.write_all(&[answer]).is_ok())
            });
            if let Some(said) = heard {
                note_warning(&format!(
                    "The secure-desktop helper was ended: it said {said}, which asks for nothing."
                ));
                drop(answers.lock().unwrap_or_else(|e| e.into_inner()).take());
            }
        });
        Ok(Helper {
            input,
            process: started.process,
            _job: started.job,
        })
    }
}

impl Host for Windows {
    type Server = Running;

    fn session(&mut self) -> Option<u32> {
        // SAFETY: takes and returns plain numbers.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        active_session(console, &Self::active(), |session| {
            Self::token(session).is_ok()
        })
    }

    fn start(&mut self, session: u32, number: u64) -> Result<Running, String> {
        let token = Self::token(session).map_err(|error| format!("no user token: {error}"))?;
        let token = HANDLE(token.as_raw_handle());
        let (block, home) =
            Self::surroundings(token).map_err(|error| format!("no user environment: {error}"))?;
        let list = if self.helped {
            let list = token_user(token).and_then(|user| Descriptor::parse(&watched_list(&user)));
            Some(list.map_err(|error| format!("no list for the server: {error}"))?)
        } else {
            None
        };
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        let (output, input) = io::pipe().map_err(|error| format!("no pipe: {error}"))?;
        // Its log goes into its user's state directory, which the server opens itself: the service
        // would follow whatever link the user left there.
        let started = self.launch(&Start {
            token,
            args: &args,
            environment: Some(&block),
            folder: (!home.is_empty()).then_some(&home),
            input: &output,
            asks: None,
            list: list.as_ref(),
        })?;
        let process = Arc::new(started.process);
        let (awaited, events) = (process.clone(), self.events.clone());
        std::thread::spawn(move || {
            // SAFETY: the handle is held open by this thread.
            unsafe { WaitForSingleObject(HANDLE(awaited.as_raw_handle()), INFINITE) };
            let _ = events.send(Event::Ended(number));
        });
        Ok(Running {
            input: Some(input),
            process,
            session,
            number: started.number,
            helper: None,
            alone: false,
            _job: started.job,
        })
    }

    /// Have a helper run beside `server`, where the service's arguments ask for one.
    fn tend(&mut self, server: &mut Running) {
        if !self.helped || server.helper.as_ref().is_some_and(Helper::runs) {
            return;
        }
        server.helper = None;
        match self.help(server.session, server.number) {
            Ok(helper) => {
                server.helper = Some(helper);
                server.alone = false;
            }
            Err(error) => {
                if !std::mem::replace(&mut server.alone, true) {
                    self.note(true, &format!("The secure desktop is not shown: {error}"));
                }
            }
        }
    }

    fn stop(&mut self, mut server: Running) {
        drop(server.input.take());
        let process = HANDLE(server.process.as_raw_handle());
        // SAFETY: the handle is the server's and open.
        unsafe { WaitForSingleObject(process, ORDERLY.as_millis() as u32) };
        let mut code = 0;
        // SAFETY: as above.
        let _ = unsafe { GetExitCodeProcess(process, &mut code) };
        if code != 0 {
            self.note(true, "The server did not end in order.");
        }
    }

    fn note(&mut self, warning: bool, text: &str) {
        note(
            if warning {
                EVENTLOG_WARNING_TYPE
            } else {
                EVENTLOG_INFORMATION_TYPE
            },
            text,
        );
    }
}

/// Press Ctrl+Alt+Del and write it to the system's event log. `session` is the one that the call of
/// this process reaches: for the service the one at the console, for its helper its own.
pub(crate) fn press_attention(session: u32) -> Result<(), Refusal> {
    let done = attention::press();
    let (kind, outcome) = match done {
        Ok(()) => (EVENTLOG_INFORMATION_TYPE, "was pressed".to_string()),
        Err(refusal) => (
            EVENTLOG_WARNING_TYPE,
            format!("was asked for and not pressed: {refusal}"),
        ),
    };
    note(
        kind,
        &format!("Ctrl+Alt+Del {outcome}, for the server of session {session}."),
    );
    done
}

/// Write the warning `text` to the system's event log.
pub(crate) fn note_warning(text: &str) {
    note(EVENTLOG_WARNING_TYPE, text);
}

/// Write `text` to the system's event log.
fn note(kind: REPORT_EVENT_TYPE, text: &str) {
    let text = HSTRING::from(text);
    // SAFETY: the text outlives the call, and the source is closed once.
    unsafe {
        let Ok(log) = RegisterEventSourceW(PCWSTR::null(), NAME) else {
            return;
        };
        let _ = ReportEventW(
            log,
            kind,
            0,
            source::MESSAGE,
            None,
            0,
            Some(&[PCWSTR(text.as_ptr())]),
            None,
        );
        let _ = DeregisterEventSource(log);
    }
}

/// What the service control manager's calls find of this process: the arguments of the server, where
/// the supervisor hears, and the handle its state is told by.
static ARGS: OnceLock<Vec<String>> = OnceLock::new();
static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();
static STATUS: OnceLock<usize> = OnceLock::new();

/// Be the service, until the service control manager stops it.
fn run(args: &[String]) -> Result<String, String> {
    let _ = ARGS.set(args.to_vec());
    let mut name: Vec<u16> = "Selkies\0".encode_utf16().collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry and outlives the call, which returns at the end of
    // the service.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|error| explain("running the service", error))?;
    Ok("stopped".to_string())
}

/// Tell the service control manager that the service is in `state`.
fn tell(status: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE, code: WIN32_ERROR) {
    let now = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: code.0,
        dwWaitHint: if state == SERVICE_STOP_PENDING {
            (ORDERLY * 2).as_millis() as u32
        } else {
            0
        },
        ..Default::default()
    };
    // SAFETY: the handle is the one this service was given.
    let _ = unsafe { SetServiceStatus(status, &raw const now) };
}

/// The service's own thread, which the service control manager starts.
unsafe extern "system" fn service_main(_count: u32, _args: *mut PWSTR) {
    let (sender, events) = channel();
    let _ = EVENTS.set(sender.clone());
    // SAFETY: the handler is a function of this program, which reads nothing it is handed.
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(handler), None) }) else {
        return;
    };
    let _ = STATUS.set(status.0.addr());
    let program = match program() {
        Ok(program) => program,
        Err(error) => {
            note(EVENTLOG_WARNING_TYPE, &error);
            tell(status, SERVICE_STOPPED, ERROR_ACCESS_DENIED);
            return;
        }
    };
    attention::recover();
    tell(status, SERVICE_RUNNING, NO_ERROR);
    let args = ARGS.get().cloned().unwrap_or_default();
    let mut host = Windows {
        program,
        helped: helped(&args),
        args,
        events: sender,
    };
    let waited = std::thread::spawn(move || supervise(&mut host, &events)).join();
    // One that panicked is a failure the service control manager starts again.
    let code = if waited.is_ok() {
        NO_ERROR
    } else {
        windows::Win32::Foundation::ERROR_PROCESS_ABORTED
    };
    tell(status, SERVICE_STOP_PENDING, NO_ERROR);
    tell(status, SERVICE_STOPPED, code);
}

/// What the service control manager has to say.
unsafe extern "system" fn handler(
    control: u32,
    _kind: u32,
    _data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    let event = match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => Event::Stop,
        SERVICE_CONTROL_SESSIONCHANGE => Event::Session,
        SERVICE_CONTROL_INTERROGATE => return NO_ERROR.0,
        _ => return windows::Win32::Foundation::ERROR_CALL_NOT_IMPLEMENTED.0,
    };
    // Said before the server is asked to end, which takes a while: a service that seems to run on after
    // a stop is given up by who asked for one, and a restart then never starts it again.
    if event == Event::Stop
        && let Some(status) = STATUS.get()
    {
        let status = SERVICE_STATUS_HANDLE(std::ptr::without_provenance_mut(*status));
        tell(status, SERVICE_STOP_PENDING, NO_ERROR);
    }
    if let Some(events) = EVENTS.get() {
        let _ = events.send(event);
    }
    NO_ERROR.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn texts(args: &[&str]) -> Vec<String> {
        args.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_argument_comes_back_as_it_was() {
        assert_eq!(quoted("--port=8080"), "--port=8080");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r#"a\" b"#), r#""a\\\" b""#);
        let program = Path::new(r"C:\Program Files\s.exe");
        assert_eq!(
            command_line(program, &["service", "a b"]),
            r#""C:\Program Files\s.exe" service "a b""#
        );
        let given = ["--port=1", r"C:\a b\", r#"say "hi""#, ""];
        let line = command_line(program, &[&["service", "run"], &given[..]].concat());
        assert_eq!(server_arguments(&line), given);
        assert!(server_arguments(&command_line(program, &["service", "run"])).is_empty());
    }

    #[test]
    fn a_port_that_something_has_is_known_before_the_page_is_named() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let args = texts(&["--addr=127.0.0.1", &format!("--port={port}")]);
        let settings = Settings::parse(&args, &|_| None);
        assert_eq!(taken(&settings), Some(port));
        drop(held);
        assert_eq!(taken(&settings), None);
        assert_eq!(taken(&settings), None, "asking does not take it");
    }

    #[test]
    fn what_keeps_a_service_from_being_made_is_said_with_its_cure() {
        let said =
            |error: WIN32_ERROR| explain("installing the service", error.to_hresult().into());
        assert!(said(ERROR_ACCESS_DENIED).contains("Run as administrator"));
        assert!(said(ERROR_SERVICE_MARKED_FOR_DELETE).contains("close the Services window"));
    }

    #[test]
    fn a_port_answers_while_somebody_listens() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = i64::from(listener.local_addr().unwrap().port());
        assert!(answers(port));
        drop(listener);
        assert!(!answers(port));
    }

    #[test]
    fn a_secret_is_no_argument_of_a_service() {
        for secret in ["--master-tok=x", "--vnc-url=wss://h/p?vncticket=x"] {
            let error = install(&texts(&["--port=1", secret])).unwrap_err();
            assert!(error.contains("every account can read"), "{error}");
        }
    }

    #[test]
    fn a_variable_windows_would_fill_in_as_system_is_no_argument_of_a_service() {
        for (argument, name) in [
            (r"--run-after-connect=echo on > %PATH%\on.txt", Some("PATH")),
            ("--run-after-connect=100% of %PATH%", Some("PATH")),
            ("--run-after-connect=%PATH", None),
            ("--run-after-connect=100%% sure", None),
            ("--apps-catalog=https://h/a%20b%2Fc", None),
            ("--port=8080", None),
        ] {
            assert_eq!(variable(argument), name, "{argument}");
        }
        let error = install(&texts(&["--run-after-connect=echo %PATH%"])).unwrap_err();
        assert!(error.contains("%PATH%"), "{error}");
    }

    #[test]
    fn a_file_with_a_secret_every_account_may_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        for name in SECRET_FILES {
            let args = texts(&["--port=1", &format!("--{name}={}", path.display())]);
            drop(selkies_winsec::files::create_private(&path).unwrap());
            check_files(&args).unwrap();
            crate::http::testing::let_users_read(&path);
            let refused = check_files(&args).unwrap_err();
            assert!(refused.contains(name), "{refused}");
            assert!(refused.contains("icacls"), "{refused}");
        }
        for later in [r"AppData\Local\Selkies\password.txt", r"C:\none\p.txt"] {
            check_files(&texts(&["--basic-auth-password-file", later])).unwrap();
        }
    }

    #[test]
    fn only_the_arguments_ask_for_a_helper() {
        assert!(!helped(&[]));
        assert!(!helped(&texts(&["--port=8080", "--secure-desktop=false"])));
        assert!(helped(&texts(&["--port=8080", "--secure-desktop=true"])));
        assert!(helped(&texts(&["--secure-desktop", "true"])));
        assert!(helped(&texts(&["--secure-d"])));
    }

    /// One that cannot be read is told where it is opened.
    #[test]
    fn the_service_does_not_open_the_password_file_to_know_whether_it_helps() {
        if crate::http::testing::rerun_alone(
            "commands::service::tests::the_service_does_not_open_the_password_file_to_know_whether_it_helps",
        ) {
            return;
        }
        let log = crate::http::testing::Capture::install();
        let args = [
            "--secure-desktop=true",
            r"--basic-auth-password-file=C:\none\p",
        ];
        assert!(helped(&texts(&args)));
        let told = log.lines_for("settings");
        assert!(!told.iter().any(|line| line.contains("p:")), "{told:?}");
        log.remove();
    }

    #[test]
    fn the_console_comes_before_a_remote_desktop_and_a_session_without_a_user_not_at_all() {
        assert_eq!(active_session(1, &[1, 3], |_| true), Some(1));
        assert_eq!(active_session(1, &[1, 3], |s| s == 3), Some(3));
        assert_eq!(active_session(u32::MAX, &[], |_| true), None);
        assert_eq!(active_session(0, &[0], |_| true), None);
        assert_eq!(active_session(2, &[], |_| false), None);
    }

    #[test]
    fn the_environment_is_the_users_with_the_mark_in_its_place() {
        let block: Vec<u16> = "=C:=C:\\\0PATH=C:\\x\0Temp=C:\\t\0selkies_supervised=no\0\0"
            .encode_utf16()
            .collect();
        // SAFETY: the block ends as one does.
        let found = unsafe { entries(block.as_ptr()) };
        assert_eq!(found.len(), 4);
        let made = String::from_utf16(&environment(found, SUPERVISED, "1")).unwrap();
        assert_eq!(
            made,
            "=C:=C:\\\0PATH=C:\\x\0SELKIES_SUPERVISED=1\0Temp=C:\\t\0\0"
        );
    }

    #[test]
    fn the_pause_doubles_to_a_minute_and_a_long_run_ends_it() {
        let start = Instant::now();
        let mut backoff = Backoff::default();
        let pauses: Vec<u64> = (0..8).map(|_| backoff.failed(start).as_secs()).collect();
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 60, 60]);
        backoff.started(start);
        assert_eq!(backoff.failed(start + Duration::from_secs(5)).as_secs(), 60);
        assert!(!backoff.told());
        backoff.started(start);
        assert_eq!(backoff.failed(start + Duration::from_secs(61)).as_secs(), 1);
        assert!(backoff.told());
        let said = |pause| ended(Duration::from_secs(pause));
        assert!(said(32).ends_with("of the user who is signed in."));
        assert!(said(60).contains("noted no more"));
    }

    /// A machine whose user is in the sessions of `sessions` one after the other, a look each.
    struct Fake {
        sessions: VecDeque<Option<u32>>,
        events: Sender<Event>,
        /// How many servers end as soon as they started.
        short: usize,
        did: Vec<String>,
    }

    impl Host for Fake {
        type Server = u32;

        fn session(&mut self) -> Option<u32> {
            let now = self.sessions.pop_front();
            if self.sessions.is_empty() {
                let _ = self.events.send(Event::Stop);
            } else {
                let _ = self.events.send(Event::Session);
            }
            now.flatten()
        }

        fn start(&mut self, session: u32, number: u64) -> Result<u32, String> {
            self.did.push(format!("start {session}"));
            if self.short > 0 {
                self.short -= 1;
                let _ = self.events.send(Event::Ended(number));
            }
            Ok(session)
        }

        fn tend(&mut self, _server: &mut u32) {}

        fn stop(&mut self, server: u32) {
            self.did.push(format!("stop {server}"));
        }

        fn note(&mut self, _warning: bool, _text: &str) {}
    }

    fn supervised(sessions: &[Option<u32>], short: usize) -> Vec<String> {
        let (events, heard) = channel();
        let mut host = Fake {
            sessions: sessions.iter().copied().collect(),
            events,
            short,
            did: Vec::new(),
        };
        supervise(&mut host, &heard);
        host.did
    }

    #[test]
    fn the_server_follows_the_user_through_the_sessions() {
        let sessions = [None, Some(1), Some(1), Some(2), None, Some(2)];
        assert_eq!(
            supervised(&sessions, 0),
            [
                "start 1", "stop 1", "start 2", "stop 2", "start 2", "stop 2"
            ]
        );
    }

    #[test]
    fn a_server_that_ended_is_started_again() {
        let did = supervised(&[Some(1); 6], 1);
        assert_eq!(did, ["start 1", "start 1", "stop 1"]);
    }

    #[test]
    fn one_byte_presses_ctrl_alt_del_and_any_other_ends_the_helper() {
        let heard = |mut said: &[u8]| {
            let mut pressed = 0;
            let ended = hear(&mut said, || {
                pressed += 1;
                true
            });
            (pressed, ended)
        };
        assert_eq!(heard(&[helper::PRESS; 3]), (3, None));
        assert_eq!(heard(b"selkies service: ended\r\n"), (0, Some(b's')));
        assert_eq!(heard(&[helper::PRESS, 0, helper::PRESS]), (1, Some(0)));
        assert_eq!(hear(&mut &[helper::PRESS; 2][..], || false), None);
    }

    /// A service that starts this program, and the token it does so with, this process's own.
    fn own() -> (Windows, OwnedHandle) {
        let host = Windows {
            program: std::env::current_exe().unwrap(),
            args: Vec::new(),
            helped: true,
            events: channel().0,
        };
        let mut token = HANDLE::default();
        // SAFETY: the token of this process, which is the caller's to close.
        let token = unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token).unwrap();
            OwnedHandle::from_raw_handle(token.0)
        };
        (host, token)
    }

    /// Without the owner, whom only SYSTEM may name.
    #[test]
    fn a_users_program_watches_a_server_with_a_helper_and_does_not_reach_into_it() {
        use windows::Win32::Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, SE_DEBUG_NAME, TOKEN_PRIVILEGES,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE, PROCESS_VM_OPERATION,
            PROCESS_VM_READ, PROCESS_VM_WRITE,
        };
        let (host, token) = own();
        let (reads, _writes) = io::pipe().unwrap();
        let user = token_user(HANDLE(token.as_raw_handle())).unwrap();
        let list = watched_list(&user);
        let list = Descriptor::parse(&list[list.find("D:").unwrap()..]).unwrap();
        let started = host
            .launch(&Start {
                token: HANDLE(token.as_raw_handle()),
                args: &["no_test_of_this_name"],
                environment: None,
                folder: None,
                input: &reads,
                asks: None,
                list: Some(&list),
            })
            .unwrap();
        // An administrator's shell may hand down the privilege that opens every process there is.
        let mut privilege = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        // SAFETY: the calls read and write the one privilege, and the token is held open.
        unsafe {
            LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut privilege.Privileges[0].Luid).unwrap();
            let token = HANDLE(token.as_raw_handle());
            AdjustTokenPrivileges(token, false, Some(&privilege), 0, None, None).unwrap();
        }
        let may = |rights| {
            // SAFETY: the process is held open, so the number is its own, and the handle is closed.
            unsafe { OpenProcess(rights, false, started.number) }
                .map(|process| drop(unsafe { OwnedHandle::from_raw_handle(process.0) }))
                .is_ok()
        };
        for right in [
            PROCESS_VM_WRITE,
            PROCESS_VM_OPERATION,
            PROCESS_VM_READ,
            PROCESS_CREATE_THREAD,
            PROCESS_DUP_HANDLE,
        ] {
            assert!(!may(right), "{right:?}");
        }
        assert!(may(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE));
        assert!(may(PROCESS_QUERY_INFORMATION | PROCESS_TERMINATE));
    }

    /// The helper of a test, which this program is when the test starts itself with the number of the
    /// handle it may ask through.
    const ASKS: &str = "SELKIES_TEST_HELPER_ASKS";

    #[test]
    fn a_helper_that_prints_asks_for_nothing() {
        if let Ok(asks) = std::env::var(ASKS) {
            println!("a line");
            eprintln!("another");
            // SAFETY: the parent has this process inherit the pipe and names it alone.
            let mut asks =
                unsafe { std::fs::File::from_raw_handle(asks.parse::<usize>().unwrap() as *mut _) };
            asks.write_all(&[helper::PRESS]).unwrap();
            std::process::exit(0);
        }
        let (host, token) = own();
        let (reads, _answers) = io::pipe().unwrap();
        let (mut asked, writes) = io::pipe().unwrap();
        let handle = writes.as_raw_handle().addr().to_string();
        let own = std::env::vars().map(|(name, value)| format!("{name}={value}"));
        let started = host
            .launch(&Start {
                token: HANDLE(token.as_raw_handle()),
                args: &["a_helper_that_prints_asks_for_nothing", "--nocapture"],
                environment: Some(&environment(own.collect(), ASKS, &handle)),
                folder: None,
                input: &reads,
                asks: Some(&writes),
                list: None,
            })
            .unwrap();
        drop(writes);
        let mut said = Vec::new();
        asked.read_to_end(&mut said).unwrap();
        assert_eq!(said, [helper::PRESS]);
        drop(started);
    }

    #[test]
    fn a_service_is_not_run_by_hand() {
        let error = run(&[]).unwrap_err();
        assert!(error.contains("service control manager"), "{error}");
    }
}
