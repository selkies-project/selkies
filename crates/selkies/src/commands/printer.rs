/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies printer`: make and remove the printer whose documents go to the page.
//!
//! It brings no driver. The printer takes the one Windows prints into a PDF with, on a port that is
//! a file in the print spool of one user ([`crate::files::winspool`]), where that user's server
//! finds each document. Windows lets an administrator alone make a printer.
//!
//! The spooler writes that file with the rights of whoever prints, but with those of SYSTEM where it
//! was started again while a document waited. So the port is made in the profile Windows has for the
//! account, never where the environment says, and only where no link leads out of it; one that is
//! laid there later the spooler refuses by itself. The printer takes documents from that user alone,
//! beside SYSTEM and the Administrators: the spool is closed to anyone else, whose document would
//! stand in the queue and hold up the user's.

use std::path::{Path, PathBuf};
use std::time::Duration;

use selkies_winsec::{acl, files};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_PRINTER_ALREADY_EXISTS, MAX_PATH, WIN32_ERROR,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{Error, HSTRING, w};

use crate::files::winspool::{self, Queue};

/// What the printer is called.
const NAME: &str = "Selkies";
const COMMENT: &str = "Documents go to the page that streams this desktop";
/// The end of every port the command makes, whoever it is for: what tells its printers from others.
const PORT_END: &str = r"\AppData\Local\Selkies\print\job.part";
/// What a question to a spooler that does not run ends with: `RPC_S_SERVER_UNAVAILABLE`, or for the
/// first one after it stopped `RPC_S_CALL_CANCELLED`.
const NO_SPOOLER: [WIN32_ERROR; 2] = [WIN32_ERROR(1722), WIN32_ERROR(1818)];
/// How often, and how far apart, a port is tried to be removed that the spooler has not let go of.
const TRIES: u32 = 20;
const PAUSE: Duration = Duration::from_millis(250);

const USAGE: &str = "\
usage: selkies printer install [--user ACCOUNT]
       selkies printer uninstall

install     make the printer \"Selkies\", whose documents open in the page, for the server of
            ACCOUNT, by default your own. There is one on a computer: run it again to give it to
            another account. It uses the PDF driver of Windows and installs none.
uninstall   remove the printer, its port, and the documents that wait in it.

Both take a prompt started as administrator.";

/// Runs `selkies printer`; its exit status.
pub fn main(args: &[String], prog: &str) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match words.as_slice() {
        ["install"] => install(None),
        ["install", "--user", account] => install(Some(account)),
        ["uninstall"] => uninstall(),
        ["--help" | "-h", ..] => {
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
            1
        }
    }
}

fn is(error: &Error, known: WIN32_ERROR) -> bool {
    error.code() == known.to_hresult()
}

/// What a failure of Windows' while doing `what` means to whoever asked for it.
fn explain(what: &str, error: Error) -> String {
    if is(&error, ERROR_ACCESS_DENIED) {
        format!("{what}: Windows refused it; run it in a prompt started as administrator")
    } else if NO_SPOOLER.iter().any(|known| is(&error, *known)) {
        "Windows' print spooler does not run: start the service \"Print Spooler\" and run it again"
            .to_string()
    } else {
        format!("{what}: {error}")
    }
}

fn elevated() -> Result<(), String> {
    match acl::is_elevated() {
        Ok(true) => Ok(()),
        Ok(false) => Err("run it in a prompt started as administrator".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// The profile Windows has for the account `sid`.
fn profile(sid: &str) -> Option<PathBuf> {
    let key = format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}");
    let mut path = [0u16; MAX_PATH as usize];
    let mut length = size_of_val(&path) as u32;
    // SAFETY: the room is as long as it says, and what is read ends with a zero.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            w!("ProfileImagePath"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&raw mut length),
        )
    }
    .ok()
    .ok()?;
    let end = path.iter().position(|unit| *unit == 0)?;
    Some(PathBuf::from(String::from_utf16_lossy(&path[..end])))
}

/// The print spool in `profile`, there and reached without a link, in the spelling of its disk.
fn spool_in(profile: &Path) -> Result<PathBuf, String> {
    let missing = |path: &Path, error: std::io::Error| {
        format!(
            "{} cannot be used ({error}): start the server once as that user, which makes it",
            path.display()
        )
    };
    let real = |path: &Path| path.canonicalize().map_err(|error| missing(path, error));
    let home = real(profile)?;
    let state = files::state_dir_in(|name| (name == "USERPROFILE").then(|| home.clone().into()));
    let spool = state
        .ok_or("the account has no profile on this computer")?
        .join("print");
    let found = real(&spool)?;
    let port = winspool::port_name(&found);
    if !winspool::same_port(&port, &winspool::port_name(&spool)) {
        return Err(format!(
            "{} is a link to another folder",
            winspool::port_name(&spool).trim_end_matches(winspool::PORT_FILE)
        ));
    }
    // A printer's ports are a list with commas between them.
    if port.contains(',') || !port.to_lowercase().ends_with(&PORT_END.to_lowercase()) {
        return Err(format!("Windows takes no port of the name {port}"));
    }
    Ok(found)
}

/// Make the print spool of the user who runs this, as the server does.
fn make_own_spool() -> std::io::Result<()> {
    let spool = files::state_dir()?.join("print");
    match std::fs::create_dir(spool) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        done => done,
    }
}

/// Who may do what with the printer: SYSTEM and the Administrators all, `sid` print and manage the
/// documents. An application in a container of its own is let in as the user it runs as, which
/// Windows asks about besides.
fn access_list(sid: &str) -> String {
    let all = |who: &str| format!("(A;;LCSWSDRCWDWO;;;{who})(A;OIIO;RPWPSDRCWDWO;;;{who})");
    let print = |who: &str| format!("(A;;SWRC;;;{who})(A;OIIO;RPWPSDRCWDWO;;;{who})");
    let contained = print("S-1-15-2-1");
    format!(
        "O:BAG:BAD:P{}{}{}{contained}",
        all("SY"),
        all("BA"),
        print(sid)
    )
}

/// Whether the command made `port`, for whichever user.
fn is_ours(port: &str) -> bool {
    port.to_lowercase().ends_with(&PORT_END.to_lowercase())
}

/// Make the printer for the server of `account`, or of the caller.
fn install(account: Option<&str>) -> Result<String, String> {
    let me = acl::current_user().map_err(|error| error.to_string())?;
    let sid = match account {
        Some(account) => {
            acl::account_sid(account).map_err(|error| format!("no account '{account}': {error}"))?
        }
        None => me.clone(),
    };
    let whose = acl::account_name(&sid);
    if !acl::is_one_user(&sid) {
        return Err(format!("{whose} is not the account of one user"));
    }
    elevated()?;
    if sid == me {
        make_own_spool().map_err(|error| format!("the print spool cannot be made: {error}"))?;
    }
    let profile = profile(&sid).ok_or_else(|| {
        format!("{whose} has no profile on this computer yet: sign in as that user first")
    })?;
    let queue = Queue {
        name: NAME.to_string(),
        port: winspool::port_name(&spool_in(&profile)?),
    };
    let what = "Windows did not make the printer";
    let there = winspool::printers().map_err(|error| explain(what, error))?;
    if let Some(same) = there
        .iter()
        .find(|other| winspool::same_port(&other.port, &queue.port))
    {
        return Ok(format!(
            "the printer \"{}\" is there already, for {whose}",
            same.name
        ));
    }
    if there
        .iter()
        .any(|other| other.name.eq_ignore_ascii_case(NAME) && !is_ours(&other.port))
    {
        return Err(format!(
            "there is another printer called \"{NAME}\": rename or remove that one first"
        ));
    }
    if !winspool::has_driver().map_err(|error| explain(what, error))? {
        return Err(format!(
            "Windows has no driver \"{}\": turn on \"Microsoft Print to PDF\" under Windows \
             features (optionalfeatures.exe), and run it again",
            winspool::DRIVER
        ));
    }
    // The printer of another user, whose name this one takes.
    remove(is_ours).map_err(|error| explain("Windows did not remove the printer", error))?;
    make(&queue, &sid)?;
    Ok(format!(
        "the printer \"{NAME}\" is there. What {whose} prints to it opens in the page while the \
         server runs."
    ))
}

/// Make `queue` with its port, or neither, for `sid`.
fn make(queue: &Queue, sid: &str) -> Result<(), String> {
    let what = "Windows did not make the printer";
    let list = acl::Descriptor::parse(&access_list(sid)).map_err(|error| error.to_string())?;
    match winspool::add_port(&queue.port) {
        // One whose printer somebody removed by hand.
        Err(error) if is(&error, ERROR_ALREADY_EXISTS) => {}
        done => done.map_err(|error| explain(&format!("{what}'s port {}", queue.port), error))?,
    }
    winspool::add_printer(queue, COMMENT, &list).map_err(|error| {
        let _ = winspool::delete_port(&queue.port);
        if is(&error, ERROR_PRINTER_ALREADY_EXISTS) {
            return format!("there is another printer called \"{}\"", queue.name);
        }
        explain(what, error)
    })
}

/// Remove each printer whose port is `ours`, and each such port; how many of the two there were.
fn remove(ours: impl Fn(&str) -> bool) -> windows::core::Result<usize> {
    let printers = winspool::printers()?;
    let printers: Vec<_> = printers.iter().filter(|queue| ours(&queue.port)).collect();
    for queue in &printers {
        winspool::delete_printer(&queue.name)?;
    }
    let ports = winspool::ports()?;
    let ports: Vec<_> = ports.iter().filter(|port| ours(port)).collect();
    for port in &ports {
        // The spooler holds a port for a moment after its printer is gone.
        let mut tries = 1;
        while let Err(error) = winspool::delete_port(port) {
            if tries == TRIES || is(&error, ERROR_ACCESS_DENIED) {
                return Err(error);
            }
            tries += 1;
            std::thread::sleep(PAUSE);
        }
    }
    Ok(printers.len() + ports.len())
}

/// Remove the printer, whichever user it is for.
fn uninstall() -> Result<String, String> {
    elevated()?;
    match remove(is_ours) {
        Ok(0) => Ok("there was no printer of Selkies'".to_string()),
        Ok(_) => Ok("removed".to_string()),
        Err(error) => Err(explain("Windows did not remove the printer", error)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, TextOutW};
    use windows::Win32::Storage::Xps::{DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
    use windows::core::PCWSTR;

    use super::*;
    use crate::files::printing::{PrintQueue, pending};

    /// The list Windows reads: two of its own, one user, and that user's applications in containers.
    #[test]
    fn one_account_may_print() {
        let me = acl::current_user().unwrap();
        let list = access_list(&me);
        assert_eq!(list.matches("(A;").count(), 8);
        assert_eq!(list.matches(&format!(";;;{me})")).count(), 2);
        assert!(!list.contains(";;;WD)") && !list.contains(";;;BU)"));
        let list = acl::Descriptor::parse(&list).expect("Windows reads it");
        assert_eq!(list.owner().as_deref(), Some("S-1-5-32-544"));
        assert!(list.is_protected());
    }

    #[test]
    fn the_command_knows_its_ports_from_others() {
        assert!(is_ours(r"C:\Users\u\AppData\Local\Selkies\print\job.part"));
        assert!(is_ours(
            r"D:\profiles\ü\APPDATA\Local\selkies\print\JOB.part"
        ));
        for other in ["PORTPROMPT:", r"C:\tmp\job.part", ""] {
            assert!(!is_ours(other), "{other}");
        }
    }

    #[test]
    fn the_port_lies_in_the_profile_and_behind_no_link() {
        let top = tempfile::tempdir().unwrap();
        let profile = top.path().join("u");
        let state = profile.join(r"AppData\Local\Selkies");
        std::fs::create_dir_all(&state).unwrap();
        let error = spool_in(&profile).unwrap_err();
        assert!(error.contains("start the server once"), "{error}");

        let spool = state.join("print");
        std::fs::create_dir(&spool).unwrap();
        let found = spool_in(&profile).unwrap();
        assert!(is_ours(&winspool::port_name(&found)));
        assert!(!winspool::port_name(&found).starts_with(r"\\?\"));

        // Every user may lay a junction, and `mklink` is what makes one.
        std::fs::remove_dir(&spool).unwrap();
        let elsewhere = top.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let laid = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&spool, &elsewhere])
            .output();
        if !laid.is_ok_and(|laid| laid.status.success()) || !spool.exists() {
            println!("no junction can be laid here");
            return;
        }
        let error = spool_in(&profile).unwrap_err();
        assert!(error.contains("is a link"), "{error}");
    }

    #[test]
    fn the_profile_is_the_one_windows_has_for_the_account() {
        let me = acl::current_user().unwrap();
        if let Some(profile) = profile(&me) {
            assert!(profile.is_absolute(), "{}", profile.display());
        } else {
            println!("this account has no profile");
        }
        assert_eq!(profile("S-1-5-21-0-0-0-1"), None);
    }

    /// Prints a page called `title` to the printer `name`, as any program does.
    fn print(name: &str, title: &str) {
        let title = HSTRING::from(title);
        let document = DOCINFOW {
            cbSize: size_of::<DOCINFOW>() as i32,
            lpszDocName: PCWSTR(title.as_ptr()),
            ..Default::default()
        };
        // SAFETY: what is passed outlives each call, and the context is this function's own.
        unsafe {
            let context = CreateDCW(PCWSTR::null(), &HSTRING::from(name), PCWSTR::null(), None);
            assert!(!context.is_invalid(), "the printer has a driver");
            assert!(StartDocW(context, &raw const document) > 0);
            assert!(StartPage(context) > 0);
            assert!(TextOutW(context, 200, 200, &title).as_bool());
            assert!(EndPage(context) > 0);
            assert!(EndDoc(context) > 0);
            let _ = DeleteDC(context);
        }
    }

    /// The whole way on a Windows that lets it: a printer on Windows' PDF driver, three documents
    /// one right after another, each of them whole in the spool under its title, and nothing left.
    #[test]
    fn documents_printed_one_after_another_all_arrive() {
        const PRINTER: &str = "Selkies test";
        if !acl::is_elevated().unwrap_or(false) {
            println!("skipped: a printer takes administrator rights");
            return;
        }
        match winspool::has_driver() {
            Ok(true) => {}
            other => {
                println!("skipped: no driver \"{}\" ({other:?})", winspool::DRIVER);
                return;
            }
        }
        struct Gone(String);
        impl Drop for Gone {
            fn drop(&mut self) {
                let left = remove(|port| winspool::same_port(port, &self.0));
                println!("removed: {left:?}");
            }
        }
        let top = tempfile::tempdir().unwrap();
        let spool = top.path().join("print");
        files::private_dir(&spool).unwrap();
        let spool = spool.canonicalize().unwrap();
        let queue = Queue {
            name: PRINTER.to_string(),
            port: winspool::port_name(&spool),
        };
        let gone = Gone(queue.port.clone());
        make(&queue, &acl::current_user().unwrap()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut server = PrintQueue::new(spool.clone());
        assert!(runtime.block_on(server.start()));

        let titles = ["one", "two", "three"];
        titles.iter().for_each(|title| print(PRINTER, title));
        let began = Instant::now();
        let arrived = || pending(&spool).len();
        while arrived() < titles.len() && began.elapsed() < Duration::from_secs(90) {
            std::thread::sleep(Duration::from_millis(100));
        }
        println!("{:?} after {:?}", pending(&spool), began.elapsed());
        runtime.block_on(server.stop());
        assert_eq!(arrived(), titles.len(), "every document arrives");
        for (name, _) in pending(&spool) {
            let document = std::fs::read(spool.join(&name)).unwrap();
            assert!(document.starts_with(b"%PDF-"), "{name}");
        }
        drop(gone);
        let left = winspool::printers().unwrap();
        assert!(left.iter().all(|other| other.name != PRINTER));
        assert!(!winspool::ports().unwrap().contains(&queue.port));
    }
}
