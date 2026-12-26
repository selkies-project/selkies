/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The `launch` tool on Windows: the applications of the Start menu, started as it starts them.
//!
//! The shell lists them in a folder of its own, those of the Store beside the shortcuts of the
//! others, each with the name the user reads and one that starts it.

use serde_json::Value as Json;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHGetKnownFolderItem, SIGDN,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{Error, HSTRING, PCWSTR};

use super::tools::{Output, desktop, started};

/// The most applications listed.
const MOST: usize = 2000;

/// One application: its name, and what starts it.
#[derive(Clone, Debug, PartialEq)]
struct App {
    name: String,
    id: String,
}

/// COM as the shell's objects want it, until the value drops.
struct Apartment;

impl Apartment {
    fn enter() -> Result<Self, Error> {
        // SAFETY: ended by `Drop` on the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: entered on this thread, and every interface is given back before.
        unsafe { CoUninitialize() };
    }
}

/// Run `ask` on a thread with an apartment of its own: a pooled one may be in another.
fn in_the_shell<T: Send>(ask: impl FnOnce() -> Result<T, Error> + Send) -> Result<T, String> {
    let asked = std::thread::scope(|scope| {
        let asking = scope.spawn(|| {
            let _com = Apartment::enter()?;
            ask()
        });
        asking.join()
    });
    match asked {
        Ok(answer) => answer.map_err(|error| error.message()),
        Err(_) => Err("the shell could not be asked".to_string()),
    }
}

/// What the shell calls an item in the form `form`.
fn called(item: &IShellItem, form: SIGDN) -> Option<String> {
    // SAFETY: the string is the caller's, copied and then given back.
    unsafe {
        let name = item.GetDisplayName(form).ok()?;
        let copied = name.to_string().ok();
        CoTaskMemFree(Some(name.0.cast()));
        copied.filter(|name| !name.is_empty())
    }
}

/// The applications of the Start menu, by name.
fn installed() -> Result<Vec<App>, Error> {
    let mut found = Vec::new();
    // SAFETY: the interfaces are used on this thread alone, and the array is told by its length.
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        while found.len() < MOST {
            let mut next = [None];
            let mut count = 0;
            items.Next(&mut next, Some(&mut count))?;
            let [Some(item)] = next else { break };
            if let Some(name) = called(&item, SIGDN_NORMALDISPLAY)
                && let Some(id) = called(&item, SIGDN_PARENTRELATIVEPARSING)
            {
                found.push(App { name, id });
            }
        }
    }
    found.sort_by_key(|app| app.name.to_lowercase());
    Ok(found)
}

/// Start what `id` names in the shell's folder of applications.
fn start(id: &str) -> Result<(), Error> {
    let file = HSTRING::from(format!(r"shell:AppsFolder\{id}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // The thread ends right after, and nobody is there to read a message.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the structure and the name it points at outlive the call.
    unsafe { ShellExecuteExW(&mut info) }
}

/// The applications a name picks: those of that very name, else those whose name begins with it,
/// else those that hold it.
fn pick<'a>(apps: &'a [App], wanted: &str) -> Vec<&'a App> {
    let wanted = wanted.trim().to_lowercase();
    let ranks: [fn(&str, &str) -> bool; 3] = [
        |name, wanted| name == wanted,
        |name, wanted| name.starts_with(wanted),
        |name, wanted| name.contains(wanted),
    ];
    ranks
        .iter()
        .map(|fits| {
            apps.iter()
                .filter(|app| fits(&app.name.to_lowercase(), &wanted))
                .collect::<Vec<_>>()
        })
        .find(|picked| !picked.is_empty())
        .unwrap_or_default()
}

/// The names of `apps`, one a line.
fn names<'a>(apps: impl Iterator<Item = &'a App>) -> String {
    let mut names: Vec<&str> = apps.map(|app| app.name.as_str()).collect();
    names.dedup();
    names.join("\n")
}

/// Start the application `app` names and answer with the window it opened, or list what is installed.
pub async fn launch(args: &Json) -> Output {
    let wanted = args.get("app").and_then(Json::as_str).unwrap_or("").trim();
    let apps = match tokio::task::spawn_blocking(|| in_the_shell(installed)).await {
        Ok(Ok(apps)) => apps,
        Ok(Err(why)) => {
            return Output::fail(format!("The applications could not be read: {why}"));
        }
        Err(_) => return Output::fail("The applications could not be read."),
    };
    if wanted.is_empty() {
        return Output::ok(format!("Installed applications:\n{}", names(apps.iter())));
    }
    let app = match pick(&apps, wanted).as_slice() {
        [] => {
            return Output::ok(format!(
                "No installed application matches \"{wanted}\". Installed applications:\n{}",
                names(apps.iter())
            ));
        }
        // Two of one name are one application installed twice.
        [first, rest @ ..] if rest.iter().all(|app| app.name == first.name) => (*first).clone(),
        several => {
            return Output::ok(format!(
                "\"{wanted}\" matches several applications; name one exactly:\n{}",
                names(several.iter().copied())
            ));
        }
    };
    let before = desktop()
        .await
        .map(|(windows, _)| windows)
        .unwrap_or_default();
    let App { name, id } = app;
    match tokio::task::spawn_blocking(move || in_the_shell(|| start(&id))).await {
        Ok(Ok(())) => started(&name, &before).await,
        Ok(Err(why)) => Output::fail(format!("{name} could not be started: {why}")),
        Err(_) => Output::fail(format!("{name} could not be started.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_application_is_picked_by_its_exact_name_before_a_partial_one() {
        let apps = ["Calculator", "Calculator Pro", "Notepad", "Old Notepad"].map(|name| App {
            name: name.to_string(),
            id: String::new(),
        });
        let picked = |wanted| names(pick(&apps, wanted).into_iter());
        assert_eq!(picked("calculator"), "Calculator");
        assert_eq!(picked("calc"), "Calculator\nCalculator Pro");
        assert_eq!(picked(" note"), "Notepad");
        assert_eq!(picked("pro"), "Calculator Pro");
        assert_eq!(picked("editor"), "");
    }

    /// Whatever is installed, the shell answers, and a name it does not know is an error rather
    /// than a message on the desktop.
    #[test]
    fn the_shell_lists_applications_and_refuses_an_unknown_one() {
        match in_the_shell(installed) {
            Ok(apps) => assert!(apps.iter().all(|app| !app.id.is_empty())),
            Err(why) => println!("no folder of applications here: {why}"),
        }
        assert!(in_the_shell(|| start("Selkies.No.Such.Application!App")).is_err());
    }
}
