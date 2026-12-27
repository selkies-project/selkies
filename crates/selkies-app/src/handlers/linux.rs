/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the program puts into a user's own folder of a Linux desktop, once asked to: the entry that
//! takes its links and files, what its files are, and its place in the menu with an icon, where no
//! package put one there. All of it follows the Freedesktop specifications, which GNOME, KDE, and
//! Xfce read alike.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{
    HandlerError, HandlerOptions, HandlerReport, HandlerResult, SELKIES_SESSION_MIME,
    SELKIES_URL_SCHEME, resolve_executable_path,
};

/// The entry that takes links and files.
pub const LINUX_DESKTOP_FILE_NAME: &str = "selkies-client-handler.desktop";

/// The entry in the menu, by the name a package of the program gives it too. A desktop finds the
/// icon of the program's windows by it.
const MENU_FILE_NAME: &str = "selkies-client.desktop";

/// The key of an entry that this program wrote, whose value is the program it starts.
const WRITTEN_FOR: &str = "X-Selkies-Program";

const ICON: &[u8] = include_bytes!("../../assets/icon.png");
/// The packages carry the icon in other sizes, so this one is the program's own.
const ICON_PLACE: &str = "icons/hicolor/128x128/apps/selkies-client.png";
const FILES_PLACE: &str = "mime/packages/selkies-client.xml";

/// The entry that takes `selkies://` links and the files that lead to a session. No menu shows it.
#[must_use]
pub fn render_linux_desktop_entry(executable: &Path) -> String {
    let program = escape_exec(&executable.to_string_lossy());
    entry(
        executable,
        &format!(
            "Exec={program} --open-url %u\n\
             NoDisplay=true\n\
             MimeType=x-scheme-handler/{SELKIES_URL_SCHEME};{SELKIES_SESSION_MIME};\n"
        ),
    )
}

/// The entry in the menu.
fn render_menu_entry(executable: &Path) -> String {
    let program = escape_exec(&executable.to_string_lossy());
    entry(
        executable,
        &format!(
            "Exec={program}\n\
             Categories=Network;RemoteAccess;\n\
             StartupWMClass=selkies-client\n"
        ),
    )
}

fn entry(executable: &Path, more: &str) -> String {
    let program = escape_value(&executable.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Selkies Client\n\
         Comment=Open Selkies desktops in a window of their own\n\
         Icon=selkies-client\n\
         Terminal=false\n\
         {more}\
         {WRITTEN_FOR}={program}\n"
    )
}

/// What the files are that lead to a session.
fn render_file_types() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n\
         \x20 <mime-type type=\"{SELKIES_SESSION_MIME}\">\n\
         \x20   <comment>Selkies session</comment>\n\
         \x20   <glob pattern=\"*.selkies\"/>\n\
         \x20   <glob pattern=\"*.sealskin\"/>\n\
         \x20 </mime-type>\n\
         </mime-info>\n"
    )
}

/// Puts the entry that takes links and files into the user's own folder, or into
/// `applications_dir`, makes it the one that is asked, and gives the program a place in the menu
/// where it has none.
pub fn register_linux_handler(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    let applications = applications_dir(options.applications_dir.as_deref())?;
    let executable = resolve_executable_path(options.executable.as_deref());
    let path = applications.join(LINUX_DESKTOP_FILE_NAME);
    let content = render_linux_desktop_entry(&executable);
    let report = |summary| HandlerReport {
        platform: "linux",
        descriptor_path: Some(path.clone()),
        descriptor_content: content.clone(),
        summary,
    };
    if options.dry_run && options.applications_dir.is_none() {
        return Ok(report(format!("would write {} (dry-run)", path.display())));
    }
    write(&path, content.as_bytes())?;
    let menu = applications.join(MENU_FILE_NAME);
    let mut said = format!("wrote {}", path.display());
    // One of a package is left as it is.
    if written_for(&menu).is_some() || !in_a_menu(&applications) {
        write(&menu, render_menu_entry(&executable).as_bytes())?;
        said = format!("{said} and {}", menu.display());
    }
    if let Some(data) = applications.parent() {
        write(&data.join(ICON_PLACE), ICON)?;
        write(&data.join(FILES_PLACE), render_file_types().as_bytes())?;
    }
    if options.dry_run {
        return Ok(report(format!("{said} (dry-run)")));
    }
    tell_desktop(&applications);
    let scheme = format!("x-scheme-handler/{SELKIES_URL_SCHEME}");
    let asked = [
        "default",
        LINUX_DESKTOP_FILE_NAME,
        &scheme,
        SELKIES_SESSION_MIME,
    ];
    Ok(report(match run("xdg-mime", &asked) {
        Ok(()) => format!("{said}; {SELKIES_URL_SCHEME}:// links open with this program"),
        Err(err) => format!("{said}, but xdg-mime did not make it the default: {err}"),
    }))
}

/// Takes away what [`register_linux_handler`] wrote.
pub fn unregister_linux_handler(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    let applications = applications_dir(options.applications_dir.as_deref())?;
    let path = applications.join(LINUX_DESKTOP_FILE_NAME);
    let menu = applications.join(MENU_FILE_NAME);
    let mut ours = vec![path.clone()];
    ours.extend(written_for(&menu).map(|_| menu));
    if let Some(data) = applications.parent() {
        ours.extend([ICON_PLACE, FILES_PLACE].map(|at| data.join(at)));
    }
    ours.retain(|file| file.exists());
    let names: Vec<_> = ours.iter().map(|file| file.display().to_string()).collect();
    let summary = if names.is_empty() {
        format!("{} was not registered", path.display())
    } else if options.dry_run && options.applications_dir.is_none() {
        format!("would remove {} (dry-run)", names.join(", "))
    } else {
        for file in &ours {
            fs::remove_file(file)?;
        }
        if !options.dry_run {
            tell_desktop(&applications);
        }
        format!("removed {}", names.join(", "))
    };
    Ok(HandlerReport {
        platform: "linux",
        descriptor_path: Some(path),
        descriptor_content: String::new(),
        summary,
    })
}

/// Whether links and files are taken by an entry of this program's.
#[must_use]
pub fn is_registered(options: &HandlerOptions) -> bool {
    applications_dir(options.applications_dir.as_deref())
        .is_ok_and(|dir| written_for(&dir.join(LINUX_DESKTOP_FILE_NAME)).is_some())
}

/// Has the entries start this program where the one they were written for is gone, as after a newer
/// AppImage took the place of the old one. Without entries nothing is written.
pub fn follow_moved_program(options: &HandlerOptions) -> HandlerResult<bool> {
    let applications = applications_dir(options.applications_dir.as_deref())?;
    let entry = applications.join(LINUX_DESKTOP_FILE_NAME);
    if !written_for(&entry).is_some_and(|program| !program.exists()) {
        return Ok(false);
    }
    let executable = resolve_executable_path(options.executable.as_deref());
    write(&entry, render_linux_desktop_entry(&executable).as_bytes())?;
    let menu = applications.join(MENU_FILE_NAME);
    if written_for(&menu).is_some() {
        write(&menu, render_menu_entry(&executable).as_bytes())?;
    }
    Ok(true)
}

/// The program an entry was written for, where this one wrote it.
fn written_for(entry: &Path) -> Option<PathBuf> {
    let entry = fs::read_to_string(entry).ok()?;
    let value = entry
        .lines()
        .find_map(|line| line.strip_prefix(WRITTEN_FOR)?.strip_prefix('='))?;
    let mut program = String::new();
    let mut rest = value.chars();
    while let Some(c) = rest.next() {
        program.push(match c {
            '\\' => match rest.next()? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                's' => ' ',
                other => other,
            },
            c => c,
        });
    }
    Some(PathBuf::from(program))
}

/// Whether the menu has the program already, from the user's own folder or the system's.
fn in_a_menu(applications: &Path) -> bool {
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    let system = match system.as_str() {
        "" => "/usr/local/share:/usr/share",
        dirs => dirs,
    };
    applications.join(MENU_FILE_NAME).exists()
        || system.split(':').any(|data| {
            Path::new(data)
                .join("applications")
                .join(MENU_FILE_NAME)
                .exists()
        })
}

fn applications_dir(given: Option<&Path>) -> HandlerResult<PathBuf> {
    given
        .map(Path::to_path_buf)
        .or_else(|| Some(dirs::data_local_dir()?.join("applications")))
        .ok_or_else(|| {
            HandlerError::InvalidIntent("could not locate user applications directory".to_owned())
        })
}

fn write(path: &Path, content: &[u8]) -> HandlerResult<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    Ok(fs::write(path, content)?)
}

/// Has the caches renewed that some desktops read. One that has no such tool keeps none.
fn tell_desktop(applications: &Path) {
    let _ = run("update-desktop-database", &[applications]);
    if let Some(data) = applications.parent() {
        let _ = run("update-mime-database", &[data.join("mime")]);
    }
}

fn run(program: &str, args: &[impl AsRef<std::ffi::OsStr>]) -> HandlerResult<()> {
    let status = Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .status()
        .map_err(|err| HandlerError::CommandFailed(format!("{program}: {err}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(HandlerError::CommandFailed(format!("{program}: {status}")))
    }
}

/// A path as the first word of `Exec`: quoted where it holds what the specification reserves, and
/// escaped once more as any value is.
fn escape_exec(path: &str) -> String {
    // One alone would begin what stands for the link.
    let path = path.replace('%', "%%");
    if !path.contains(|c| " \t\n\"'\\><~|&;$*?#()`".contains(c)) {
        return path;
    }
    let mut quoted = String::from('"');
    for c in path.chars() {
        if "\"`$\\".contains(c) {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    escape_value(&quoted)
}

/// A value of an entry, which is one line.
fn escape_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempDirGuard;
    use super::*;

    fn options(dir: &Path, executable: &str) -> HandlerOptions {
        HandlerOptions {
            applications_dir: Some(dir.join("applications")),
            executable: Some(PathBuf::from(executable)),
            dry_run: true,
        }
    }

    #[test]
    fn a_path_is_one_word_of_the_command() {
        for (path, word) in [
            ("/opt/selkies-client", "/opt/selkies-client"),
            ("/opt/100%u/a b", "\"/opt/100%%u/a b\""),
            ("/opt/client (1).AppImage", "\"/opt/client (1).AppImage\""),
            ("/opt/a$b", "\"/opt/a\\\\$b\""),
            ("/opt/a\\b", "\"/opt/a\\\\\\\\b\""),
        ] {
            assert_eq!(escape_exec(path), word);
        }
    }

    #[test]
    fn the_program_gets_a_place_in_the_menu_and_leaves_it_whole() {
        let dir = TempDirGuard::new("menu");
        let options = options(&dir.0, "/opt/Selkies (1).AppImage");
        register_linux_handler(&options).unwrap();
        let files = [
            "applications/selkies-client-handler.desktop",
            "applications/selkies-client.desktop",
            ICON_PLACE,
            FILES_PLACE,
        ];
        for file in files {
            assert!(dir.0.join(file).exists(), "{file}");
        }
        let menu = fs::read_to_string(dir.0.join(files[1])).unwrap();
        assert!(
            menu.contains("\nExec=\"/opt/Selkies (1).AppImage\"\n"),
            "{menu}"
        );
        assert!(!menu.contains("NoDisplay"), "{menu}");
        let links = fs::read_to_string(dir.0.join(files[0])).unwrap();
        assert!(links.contains(".AppImage\" --open-url %u\n"), "{links}");
        assert!(
            links.contains("\nMimeType=x-scheme-handler/selkies;application/x-selkies-session;\n")
        );
        unregister_linux_handler(&options).unwrap();
        for file in files {
            assert!(!dir.0.join(file).exists(), "{file}");
        }
    }

    #[test]
    fn a_packages_own_entry_is_left_alone() {
        let dir = TempDirGuard::new("menu");
        let options = options(&dir.0, "/opt/selkies-client");
        let menu = dir.0.join("applications").join(MENU_FILE_NAME);
        write(&menu, b"[Desktop Entry]\nExec=selkies-client\n").unwrap();
        register_linux_handler(&options).unwrap();
        unregister_linux_handler(&options).unwrap();
        assert_eq!(
            fs::read_to_string(&menu).unwrap(),
            "[Desktop Entry]\nExec=selkies-client\n"
        );
    }

    #[test]
    fn the_entries_follow_a_program_that_moved_and_no_other() {
        let dir = TempDirGuard::new("menu");
        let old = dir.0.join("client 1.AppImage");
        let new = dir.0.join("client 2.AppImage");
        fs::write(&old, "").unwrap();
        fs::write(&new, "").unwrap();
        let options = |program: &Path| options(&dir.0, &program.to_string_lossy());
        assert!(
            !follow_moved_program(&options(&new)).unwrap(),
            "there is no entry"
        );
        register_linux_handler(&options(&old)).unwrap();
        assert!(
            !follow_moved_program(&options(&new)).unwrap(),
            "the old one is there"
        );
        fs::remove_file(&old).unwrap();
        assert!(follow_moved_program(&options(&new)).unwrap());
        for name in [LINUX_DESKTOP_FILE_NAME, MENU_FILE_NAME] {
            let entry = dir.0.join("applications").join(name);
            assert_eq!(written_for(&entry).as_deref(), Some(new.as_path()));
        }
    }
}
