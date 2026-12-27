/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Strictly opt-in OS URL scheme / MIME handler registration and handoff intent parsing.
//!
//! Registration never runs automatically on launch: callers invoke [`register_handlers`] or
//! [`unregister_handlers`] only when the user passes `--register-handlers` /
//! `--unregister-handlers` or activates an explicit opt-in UI control.
//!
//! - **Linux**: writes or removes `selkies-client-handler.desktop` under
//!   `~/.local/share/applications` (or an injected directory for tests) with
//!   `MimeType=x-scheme-handler/selkies;application/x-selkies-session;` and invokes `xdg-mime`
//!   unless `dry_run` is enabled.
//! - **Windows**: generates an `HKCU\Software\Classes\selkies` registration plan and applies or
//!   removes it via `reg.exe` when running on Windows with `!dry_run`.
//! - **macOS**: generates a LaunchServices `Info.plist` URL scheme (`selkies://`) and exported
//!   UTI descriptor for `.selkies` / `.sealskin` launch files.
//!
//! [`parse_handoff_url`] and [`parse_handoff_file`] decode `selkies://` URLs and `.selkies` /
//! `.sealskin` handoff files into a typed [`HandoffIntent`].

use std::fs;
use std::path::{Path, PathBuf};

use selkies_client_core::{AuthConfig, ClientConfig};
use selkies_ui::contract::UiShellId;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

/// Registered custom URI scheme for Selkies native client handoff.
pub const SELKIES_URL_SCHEME: &str = "selkies";

/// Custom MIME type registered for `.selkies` and `.sealskin` launch descriptor files.
pub const SELKIES_SESSION_MIME: &str = "application/x-selkies-session";

/// Freedesktop `.desktop` filename written on Linux.
pub const LINUX_DESKTOP_FILE_NAME: &str = "selkies-client-handler.desktop";

/// Errors returned by handler registration or handoff parsing.
#[derive(Debug, Error)]
pub enum HandlerError {
    /// Filesystem read/write error.
    #[error("handler I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Invalid URL or handoff payload.
    #[error("invalid handoff intent: {0}")]
    InvalidIntent(String),
    /// External OS helper command failed (`xdg-mime` or `reg.exe`).
    #[error("OS handler command failed: {0}")]
    CommandFailed(String),
}

/// Convenience result alias for handler operations.
pub type HandlerResult<T> = std::result::Result<T, HandlerError>;

/// Options controlling opt-in OS URL/MIME handler registration and deregistration.
#[derive(Clone, Debug, Default)]
pub struct HandlerOptions {
    /// Override for the Linux desktop entry directory (`~/.local/share/applications` by default).
    pub applications_dir: Option<PathBuf>,
    /// Override for the executable path embedded into generated desktop/registry descriptors.
    pub executable: Option<PathBuf>,
    /// When `true`, skips invoking external OS tools (`xdg-mime`, `reg.exe`) while still
    /// generating descriptors (and writing files only if a target dir was explicitly requested).
    pub dry_run: bool,
}

/// Summary of an opt-in [`register_handlers`] or [`unregister_handlers`] invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandlerReport {
    /// Platform family handled (`"linux"`, `"windows"`, `"macos"`, or `"other"`).
    pub platform: &'static str,
    /// Path created, updated, or removed on disk, when applicable.
    pub descriptor_path: Option<PathBuf>,
    /// Generated OS descriptor text (`.desktop`, Windows `.reg`, or macOS `Info.plist` fragment).
    pub descriptor_content: String,
    /// Human-readable summary of actions taken or planned.
    pub summary: String,
}

/// Single Windows registry entry under `HKCU\Software\Classes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsRegEntry {
    /// Full registry key path (for example `HKCU\Software\Classes\selkies`).
    pub key: String,
    /// Value name (`None` means the default `(Default)` value).
    pub value_name: Option<String>,
    /// Registry string data (`REG_SZ`).
    pub value_data: String,
}

/// Typed launch intent parsed from a `selkies://` URL, `--open-url`, or `--open-file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffIntent {
    /// Direct Selkies streaming target ready to connect via `WsTransport`.
    DirectConnect {
        /// Fully populated direct client configuration.
        config: ClientConfig,
        /// Optional requested UI shell override.
        shell: Option<UiShellId>,
        /// Whether to open directly in fullscreen mode.
        fullscreen: bool,
    },
    /// SealSkin server / application launch handoff.
    SealSkinLaunch {
        /// Base URL of the SealSkin server.
        server_url: String,
        /// Optional application identifier to launch immediately.
        app_id: Option<String>,
        /// Optional external URL or file argument forwarded to the remote app.
        open_url: Option<String>,
        /// Optional Application Key token supplied in the handoff file.
        app_key: Option<String>,
    },
}

/// JSON schema accepted by `.selkies` / `.sealskin` handoff files.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct HandoffFilePayload {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    sealskin_url: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    app_key: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    open_url: Option<String>,
    #[serde(default)]
    display_id: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    tls_fingerprint: Option<String>,
    #[serde(default)]
    fullscreen: bool,
}

/// Resolves the target executable path for OS handler entries. A program in an AppImage runs from
/// a mount that goes with it, so there it is the image's own file, which its runtime names in
/// `APPIMAGE`.
#[must_use]
pub fn resolve_executable_path(override_exe: Option<&Path>) -> PathBuf {
    if let Some(exe) = override_exe {
        return exe.to_path_buf();
    }
    let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("selkies-client"));
    // One started from another program's image inherits the variables of that image
    match (std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR")) {
        (Some(image), Some(mount)) if program.starts_with(&mount) => PathBuf::from(image),
        _ => program,
    }
}

/// Generates a Freedesktop `.desktop` file registering `x-scheme-handler/selkies` and
/// `application/x-selkies-session`.
#[must_use]
pub fn render_linux_desktop_entry(executable: &Path) -> String {
    let exe_escaped = escape_desktop_exec(&executable.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Selkies Client\n\
         Comment=Native Selkies remote desktop and SealSkin client\n\
         Exec={exe_escaped} --open-url %u\n\
         Terminal=false\n\
         NoDisplay=true\n\
         Categories=Network;RemoteAccess;\n\
         MimeType=x-scheme-handler/{SELKIES_URL_SCHEME};{SELKIES_SESSION_MIME};\n"
    )
}

/// Generates the Windows `HKCU\Software\Classes\selkies` registry entries and `.reg` text.
#[must_use]
pub fn build_windows_registry_entries(executable: &Path) -> (Vec<WindowsRegEntry>, String) {
    let exe = executable.to_string_lossy();
    let command = format!("\"{exe}\" --open-url \"%1\"");
    let entries = vec![
        WindowsRegEntry {
            key: format!(r"HKCU\Software\Classes\{SELKIES_URL_SCHEME}"),
            value_name: None,
            value_data: "URL:Selkies Protocol".to_owned(),
        },
        WindowsRegEntry {
            key: format!(r"HKCU\Software\Classes\{SELKIES_URL_SCHEME}"),
            value_name: Some("URL Protocol".to_owned()),
            value_data: String::new(),
        },
        WindowsRegEntry {
            key: format!(r"HKCU\Software\Classes\{SELKIES_URL_SCHEME}\shell\open\command"),
            value_name: None,
            value_data: command,
        },
    ];

    let escaped_exe = exe.replace('\\', r"\\").replace('"', r#"\""#);
    let reg_text = format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\{SELKIES_URL_SCHEME}]\r\n\
         @=\"URL:Selkies Protocol\"\r\n\
         \"URL Protocol\"=\"\"\r\n\r\n\
         [HKEY_CURRENT_USER\\Software\\Classes\\{SELKIES_URL_SCHEME}\\shell\\open\\command]\r\n\
         @=\"\\\"{escaped_exe}\\\" --open-url \\\"%1\\\"\"\r\n"
    );
    (entries, reg_text)
}

/// Generates the macOS LaunchServices `Info.plist` URL scheme (`selkies://`) and document-type
/// XML descriptor.
#[must_use]
pub fn render_macos_info_plist_fragment(bundle_id: &str) -> String {
    let safe_bundle = escape_xml(bundle_id);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>CFBundleURLTypes</key>\n\
           <array>\n\
             <dict>\n\
               <key>CFBundleURLName</key>\n\
               <string>{safe_bundle}.url</string>\n\
               <key>CFBundleURLSchemes</key>\n\
               <array>\n\
                 <string>{SELKIES_URL_SCHEME}</string>\n\
               </array>\n\
             </dict>\n\
           </array>\n\
           <key>CFBundleDocumentTypes</key>\n\
           <array>\n\
             <dict>\n\
               <key>CFBundleTypeName</key>\n\
               <string>Selkies Session Descriptor</string>\n\
               <key>CFBundleTypeExtensions</key>\n\
               <array>\n\
                 <string>selkies</string>\n\
                 <string>sealskin</string>\n\
               </array>\n\
               <key>CFBundleTypeMIMETypes</key>\n\
               <array>\n\
                 <string>{SELKIES_SESSION_MIME}</string>\n\
               </array>\n\
               <key>CFBundleTypeRole</key>\n\
               <string>Viewer</string>\n\
             </dict>\n\
           </array>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// Registers the Linux desktop entry in `applications_dir` (defaulting to
/// `~/.local/share/applications`) and optionally runs `xdg-mime`.
pub fn register_linux_handler(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    let apps_dir = resolve_linux_apps_dir(options.applications_dir.as_deref())?;
    let exe = resolve_executable_path(options.executable.as_deref());
    let desktop_content = render_linux_desktop_entry(&exe);
    let desktop_path = apps_dir.join(LINUX_DESKTOP_FILE_NAME);

    fs::create_dir_all(&apps_dir)?;
    fs::write(&desktop_path, &desktop_content)?;

    let summary = if options.dry_run {
        format!(
            "wrote {} (dry-run; skipped xdg-mime)",
            desktop_path.display()
        )
    } else {
        match run_xdg_mime_default(LINUX_DESKTOP_FILE_NAME) {
            Ok(()) => format!(
                "registered {} via xdg-mime for {SELKIES_URL_SCHEME}://",
                desktop_path.display()
            ),
            Err(err) => format!(
                "wrote {} (xdg-mime unavailable or failed: {err})",
                desktop_path.display()
            ),
        }
    };

    Ok(HandlerReport {
        platform: "linux",
        descriptor_path: Some(desktop_path),
        descriptor_content: desktop_content,
        summary,
    })
}

/// Removes the Linux desktop entry from `applications_dir`.
pub fn unregister_linux_handler(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    let apps_dir = resolve_linux_apps_dir(options.applications_dir.as_deref())?;
    let desktop_path = apps_dir.join(LINUX_DESKTOP_FILE_NAME);
    let existed = desktop_path.exists();
    if existed {
        fs::remove_file(&desktop_path)?;
    }
    let summary = if existed {
        format!("removed {}", desktop_path.display())
    } else {
        format!("{} was not registered", desktop_path.display())
    };
    Ok(HandlerReport {
        platform: "linux",
        descriptor_path: Some(desktop_path),
        descriptor_content: String::new(),
        summary,
    })
}

/// Registers the OS URL/MIME handler on the current platform (strictly opt-in).
pub fn register_handlers(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    #[cfg(target_os = "linux")]
    {
        register_linux_handler(options)
    }
    #[cfg(target_os = "windows")]
    {
        let exe = resolve_executable_path(options.executable.as_deref());
        let (entries, reg_text) = build_windows_registry_entries(&exe);
        if !options.dry_run {
            apply_windows_registry_entries(&entries)?;
        }
        let summary = if options.dry_run {
            format!(
                "prepared {} HKCU registry entries for {SELKIES_URL_SCHEME}:// (dry-run)",
                entries.len()
            )
        } else {
            format!(
                "registered HKCU\\Software\\Classes\\{SELKIES_URL_SCHEME} ({} entries)",
                entries.len()
            )
        };
        Ok(HandlerReport {
            platform: "windows",
            descriptor_path: None,
            descriptor_content: reg_text,
            summary,
        })
    }
    #[cfg(target_os = "macos")]
    {
        let plist = render_macos_info_plist_fragment("org.selkies.client");
        let path = options
            .applications_dir
            .as_ref()
            .map(|dir| dir.join("selkies-url-schemes.plist"));
        if let Some(target) = &path {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(target, &plist)?;
        }
        Ok(HandlerReport {
            platform: "macos",
            descriptor_path: path,
            descriptor_content: plist,
            summary: format!(
                "generated macOS Info.plist LaunchServices descriptor for {SELKIES_URL_SCHEME}://"
            ),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = options;
        Ok(HandlerReport {
            platform: "other",
            descriptor_path: None,
            descriptor_content: String::new(),
            summary: "OS URL/MIME handler registration is not applicable on this platform"
                .to_owned(),
        })
    }
}

/// Unregisters the OS URL/MIME handler on the current platform (strictly opt-in).
pub fn unregister_handlers(options: &HandlerOptions) -> HandlerResult<HandlerReport> {
    #[cfg(target_os = "linux")]
    {
        unregister_linux_handler(options)
    }
    #[cfg(target_os = "windows")]
    {
        if !options.dry_run {
            delete_windows_registry_key()?;
        }
        let summary = if options.dry_run {
            format!("planned removal of HKCU\\Software\\Classes\\{SELKIES_URL_SCHEME} (dry-run)")
        } else {
            format!("removed HKCU\\Software\\Classes\\{SELKIES_URL_SCHEME}")
        };
        Ok(HandlerReport {
            platform: "windows",
            descriptor_path: None,
            descriptor_content: String::new(),
            summary,
        })
    }
    #[cfg(target_os = "macos")]
    {
        let path = options
            .applications_dir
            .as_ref()
            .map(|dir| dir.join("selkies-url-schemes.plist"));
        if let Some(target) = &path
            && target.exists()
        {
            fs::remove_file(target)?;
        }
        Ok(HandlerReport {
            platform: "macos",
            descriptor_path: path,
            descriptor_content: String::new(),
            summary: "macOS URL scheme registration is managed by the app bundle Info.plist"
                .to_owned(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = options;
        Ok(HandlerReport {
            platform: "other",
            descriptor_path: None,
            descriptor_content: String::new(),
            summary: "OS URL/MIME handler deregistration is not applicable on this platform"
                .to_owned(),
        })
    }
}

/// Parses a `selkies://` URL or direct `http(s)://` / `ws(s)://` URL into a [`HandoffIntent`].
///
/// Supported forms:
/// - `selkies://connect?url=https://host:3001&token=...&shell=aura&fullscreen=1`
/// - `selkies://sealskin?url=https://ss.example.com&app=firefox&open_url=https://example.org`
/// - `selkies://10.0.0.5:3001/path?token=...` (defaults to `https://` unless `insecure=1`)
/// - Direct `http://`, `https://`, `ws://`, or `wss://` endpoint URLs.
pub fn parse_handoff_url(raw: &str) -> HandlerResult<HandoffIntent> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HandlerError::InvalidIntent(
            "handoff URL must not be empty".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| HandlerError::InvalidIntent(format!("malformed URL: {e}")))?;

    match parsed.scheme() {
        "http" | "https" | "ws" | "wss" => {
            let mut config = ClientConfig::new(trimmed);
            config.read_address();
            Ok(HandoffIntent::DirectConnect {
                config,
                shell: None,
                fullscreen: false,
            })
        }
        SELKIES_URL_SCHEME => parse_selkies_scheme(&parsed),
        // A file manager hands a file over by its address where the program takes links too.
        "file" => match parsed.to_file_path() {
            Ok(path) => parse_handoff_file(&path),
            Err(()) => Err(HandlerError::InvalidIntent(
                "no file of this computer".to_owned(),
            )),
        },
        other => Err(HandlerError::InvalidIntent(format!(
            "unsupported handoff URL scheme {other:?}"
        ))),
    }
}

fn parse_selkies_scheme(parsed: &Url) -> HandlerResult<HandoffIntent> {
    let host = parsed.host_str().unwrap_or_default();
    let query = |name: &str| -> Option<String> {
        parsed
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.trim().is_empty())
    };
    let flag = |name: &str| -> bool {
        query(name).is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
    };

    if host.eq_ignore_ascii_case("sealskin") {
        let server_url = query("url").ok_or_else(|| {
            HandlerError::InvalidIntent("selkies://sealskin requires a 'url' parameter".to_owned())
        })?;
        return Ok(HandoffIntent::SealSkinLaunch {
            server_url,
            app_id: query("app").or_else(|| query("app_id")),
            open_url: query("open_url"),
            app_key: query("app_key"),
        });
    }

    let endpoint = if host.eq_ignore_ascii_case("connect") {
        query("url").ok_or_else(|| {
            HandlerError::InvalidIntent("selkies://connect requires a 'url' parameter".to_owned())
        })?
    } else {
        if host.is_empty() {
            return Err(HandlerError::InvalidIntent(
                "selkies:// URL is missing host or action".to_owned(),
            ));
        }
        let target_scheme = if flag("insecure") { "http" } else { "https" };
        let port_part = parsed.port().map_or(String::new(), |p| format!(":{p}"));
        let path_part = if parsed.path() == "/" {
            ""
        } else {
            parsed.path()
        };
        // The session's own part of a page's address, which this one is but for its scheme.
        let fragment = parsed.fragment().map_or(String::new(), |f| format!("#{f}"));
        let view = if flag("view") { "?view=1" } else { "" };
        format!("{target_scheme}://{host}{port_part}{path_part}{view}{fragment}")
    };

    let mut config = ClientConfig::new(endpoint);
    if let Some(token) = query("token") {
        config.auth = AuthConfig::Token { token };
    } else if let Some(username) = query("username") {
        config.auth = AuthConfig::Basic {
            username,
            password: query("password").unwrap_or_default(),
        };
    }
    let display = query("display").or_else(|| query("display_id"));
    if let Some(display) = display.map(|name| match name.trim().parse::<u32>() {
        Ok(1) => "primary".to_owned(),
        Ok(number) => format!("display{number}"),
        Err(_) => name,
    }) && selkies_client_core::valid_display_id(&display)
    {
        config.display_id = display;
    }
    if query("pin").or_else(|| query("tls_fingerprint")).is_some() {
        pin_dropped();
    }
    config.read_address();

    let shell = query("shell").and_then(|s| UiShellId::parse(&s));
    let fullscreen = flag("fullscreen");
    Ok(HandoffIntent::DirectConnect {
        config,
        shell,
        fullscreen,
    })
}

/// Parses a `.selkies` / `.sealskin` JSON handoff descriptor file into a [`HandoffIntent`].
pub fn parse_handoff_file(path: &Path) -> HandlerResult<HandoffIntent> {
    parse_handoff_text(&fs::read_to_string(path)?).map_err(|err| match err {
        HandlerError::InvalidIntent(why) => {
            HandlerError::InvalidIntent(format!("{}: {why}", path.display()))
        }
        err => err,
    })
}

/// Parses what such a file says.
pub fn parse_handoff_text(raw: &str) -> HandlerResult<HandoffIntent> {
    let trimmed = raw.trim();
    if trimmed.starts_with("selkies://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("wss://")
        || trimmed.starts_with("ws://")
    {
        return parse_handoff_url(trimmed);
    }

    let payload: HandoffFilePayload = serde_json::from_str(trimmed).map_err(|e| {
        HandlerError::InvalidIntent(format!("failed to parse the handoff file: {e}"))
    })?;

    let is_sealskin = payload
        .kind
        .as_deref()
        .is_some_and(|k| k.eq_ignore_ascii_case("sealskin"))
        || payload.sealskin_url.is_some();
    if is_sealskin {
        let server_url = payload
            .sealskin_url
            .or(payload.url)
            .ok_or_else(|| HandlerError::InvalidIntent("missing SealSkin server URL".to_owned()))?;
        return Ok(HandoffIntent::SealSkinLaunch {
            server_url,
            app_id: payload.app_id,
            open_url: payload.open_url,
            app_key: payload.app_key,
        });
    }

    let url = payload
        .url
        .ok_or_else(|| HandlerError::InvalidIntent("handoff file missing 'url'".to_owned()))?;
    let mut config = ClientConfig::new(url);
    if let Some(token) = payload.token {
        config.auth = AuthConfig::Token { token };
    } else if let Some(username) = payload.username {
        config.auth = AuthConfig::Basic {
            username,
            password: payload.password.unwrap_or_default(),
        };
    }
    if let Some(display_id) = payload.display_id
        && selkies_client_core::valid_display_id(&display_id)
    {
        config.display_id = display_id;
    }
    if payload.tls_fingerprint.is_some() {
        pin_dropped();
    }
    config.read_address();

    let shell = payload.shell.as_deref().and_then(UiShellId::parse);
    Ok(HandoffIntent::DirectConnect {
        config,
        shell,
        fullscreen: payload.fullscreen,
    })
}

/// Says that a link's or a file's certificate pin counts for nothing. Who made it may be who sits
/// between here and the server, and the pin would take the place of the question about the
/// certificate.
fn pin_dropped() {
    log::warn!(target: "front", "the certificate pin of a link or file is not used");
}

fn resolve_linux_apps_dir(override_dir: Option<&Path>) -> HandlerResult<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Some(data_dir) = dirs::data_local_dir() {
        return Ok(data_dir.join("applications"));
    }
    Err(HandlerError::InvalidIntent(
        "could not locate user applications directory".to_owned(),
    ))
}

fn run_xdg_mime_default(desktop_file: &str) -> HandlerResult<()> {
    let status = std::process::Command::new("xdg-mime")
        .args([
            "default",
            desktop_file,
            &format!("x-scheme-handler/{SELKIES_URL_SCHEME}"),
            SELKIES_SESSION_MIME,
        ])
        .status()
        .map_err(|e| HandlerError::CommandFailed(format!("failed to invoke xdg-mime: {e}")))?;
    if !status.success() {
        return Err(HandlerError::CommandFailed(format!(
            "xdg-mime exited with status {status}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn apply_windows_registry_entries(entries: &[WindowsRegEntry]) -> HandlerResult<()> {
    for entry in entries {
        let mut cmd = std::process::Command::new("reg.exe");
        cmd.arg("add").arg(&entry.key);
        match &entry.value_name {
            Some(name) => {
                cmd.arg("/v").arg(name);
            }
            None => {
                cmd.arg("/ve");
            }
        }
        cmd.args(["/t", "REG_SZ", "/d", &entry.value_data, "/f"]);
        let status = cmd
            .status()
            .map_err(|e| HandlerError::CommandFailed(format!("failed to invoke reg.exe: {e}")))?;
        if !status.success() {
            return Err(HandlerError::CommandFailed(format!(
                "reg.exe add {} exited with status {status}",
                entry.key
            )));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn delete_windows_registry_key() -> HandlerResult<()> {
    let key = format!(r"HKCU\Software\Classes\{SELKIES_URL_SCHEME}");
    let status = std::process::Command::new("reg.exe")
        .args(["delete", &key, "/f"])
        .status()
        .map_err(|e| HandlerError::CommandFailed(format!("failed to invoke reg.exe: {e}")))?;
    if !status.success() {
        return Err(HandlerError::CommandFailed(format!(
            "reg.exe delete {key} exited with status {status}"
        )));
    }
    Ok(())
}

/// Quotes an executable path for a Freedesktop `Exec=` line when it contains whitespace or quotes.
fn escape_desktop_exec(path: &str) -> String {
    // One alone would begin what stands for the link.
    let path = path.replace('%', "%%");
    if path.contains([' ', '\t', '"', '\\']) {
        let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        path
    }
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let n = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "selkies-app-handler-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn linux_desktop_registration_and_deregistration_work_in_isolated_dir() {
        let dir = TempDirGuard::new("linux");
        let opts = HandlerOptions {
            applications_dir: Some(dir.0.clone()),
            executable: Some(PathBuf::from("/usr/local/bin/selkies-client")),
            dry_run: true,
        };

        let report = register_linux_handler(&opts).expect("register linux handler");
        let path = report.descriptor_path.expect("desktop path");
        assert!(path.exists());
        let body = fs::read_to_string(&path).expect("read desktop file");
        assert!(body.contains("Exec=/usr/local/bin/selkies-client --open-url %u"));
        assert!(body.contains("MimeType=x-scheme-handler/selkies;application/x-selkies-session;"));

        assert_eq!(escape_desktop_exec("/opt/100%u/a b"), "\"/opt/100%%u/a b\"");

        let removed = unregister_linux_handler(&opts).expect("unregister linux handler");
        assert!(!path.exists());
        assert!(removed.summary.contains("removed"));
    }

    #[test]
    fn windows_and_macos_descriptors_contain_selkies_scheme_without_os_mutation() {
        let (entries, reg_text) = build_windows_registry_entries(Path::new(
            r"C:\Program Files\Selkies\selkies-client.exe",
        ));
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].key, r"HKCU\Software\Classes\selkies");
        assert!(reg_text.contains(r"[HKEY_CURRENT_USER\Software\Classes\selkies]"));
        assert!(reg_text.contains("--open-url"));

        let plist = render_macos_info_plist_fragment("org.selkies.client");
        assert!(plist.contains("<string>selkies</string>"));
        assert!(plist.contains("<string>application/x-selkies-session</string>"));
    }

    #[test]
    fn a_link_is_read_as_the_page_reads_its_own_address() {
        let read = |link: &str| match parse_handoff_url(link).expect("a link") {
            HandoffIntent::DirectConnect { config, .. } => config,
            other => panic!("unexpected intent: {other:?}"),
        };
        for link in [
            "https://desk:3001/s/#display2-left&token=t",
            "selkies://desk:3001/s/#display2-left&token=t",
            "selkies://connect?url=https%3A%2F%2Fdesk%3A3001%2Fs%2F%23display2-left%26token%3Dt",
            "selkies://desk:3001/s/?token=t&display=2#display2-left",
        ] {
            let config = read(link);
            assert_eq!(config.endpoint, "https://desk:3001/s/", "{link}");
            assert_eq!(config.display_id, "display2", "{link}");
            assert_eq!(config.display_position.map(|p| p.as_str()), Some("left"));
            let token = "t".to_owned();
            assert_eq!(config.auth, AuthConfig::Token { token }, "{link}");
        }
        for link in ["selkies://desk/#shared", "selkies://desk/?view=1"] {
            assert_eq!(read(link).endpoint, "https://desk/?role=viewer", "{link}");
        }
        // A word on a link that is none does not repeat what it may hold.
        let wrong = parse_handoff_url("https://u:hidden@[x/#token=hidden").expect_err("no link");
        assert!(!wrong.to_string().contains("hidden"), "{wrong}");
    }

    #[test]
    fn handoff_url_and_file_parsers_decode_direct_and_sealskin_intents() {
        let direct = parse_handoff_url(
            "selkies://connect?url=https%3A%2F%2F10.0.0.5%3A3001&token=tok123&shell=pulse&fullscreen=1",
        )
        .expect("parse direct url");
        match direct {
            HandoffIntent::DirectConnect {
                config,
                shell,
                fullscreen,
            } => {
                assert_eq!(config.endpoint, "https://10.0.0.5:3001");
                assert_eq!(
                    config.auth,
                    AuthConfig::Token {
                        token: "tok123".to_owned()
                    }
                );
                assert_eq!(shell, Some(UiShellId::Pulse));
                assert!(fullscreen);
            }
            other => panic!("unexpected intent: {other:?}"),
        }

        let pinned = "a".repeat(64);
        let url = format!("selkies://connect?url=https%3A%2F%2F10.0.0.5&pin={pinned}");
        let link = parse_handoff_url(&url).expect("parse pinned url");
        assert!(matches!(
            link,
            HandoffIntent::DirectConnect { config, .. } if config.tls_fingerprint.is_none()
        ));

        let ss = parse_handoff_url(
            "selkies://sealskin?url=https%3A%2F%2Fss.example.com&app=firefox&open_url=https%3A%2F%2Fexample.org",
        )
        .expect("parse sealskin url");
        assert_eq!(
            ss,
            HandoffIntent::SealSkinLaunch {
                server_url: "https://ss.example.com".to_owned(),
                app_id: Some("firefox".to_owned()),
                open_url: Some("https://example.org".to_owned()),
                app_key: None,
            }
        );

        let dir = TempDirGuard::new("handoff");
        let file_path = dir.0.join("launch.selkies");
        fs::write(
            &file_path,
            r#"{"url":"https://10.0.0.9:3001","username":"bob","password":"pw","shell":"aura"}"#,
        )
        .expect("write handoff file");
        let from_file = parse_handoff_file(&file_path).expect("parse handoff file");
        let address = Url::from_file_path(&file_path).expect("an address");
        let from_address = parse_handoff_url(address.as_str()).expect("the same file");
        assert_eq!(from_address, from_file);
        assert!(
            parse_handoff_text(address.as_str()).is_err(),
            "not from a file"
        );
        assert!(matches!(
            from_file,
            HandoffIntent::DirectConnect {
                shell: Some(UiShellId::Aura),
                ..
            }
        ));
    }
}
