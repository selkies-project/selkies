/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Process entry point for the Selkies streaming server.
//!
//! Resolves the settings, configures logging, publishes the socket directories the
//! interposers read, settles the desktop's density on X11, probes the encoders this host
//! serves once, and runs the stream server on a tokio runtime until a signal unwinds it.
//! `selkies --version` prints the package version and the pixelflux and pcmflux it links, then
//! the web client it embeds on a line of its own, which the packaging builds check, and exits;
//! `selkies --help` prints the settings, and `selkies <command>` runs one of the tools
//! `commands` lists instead.

use std::process::ExitCode;

use log::{error, info, warn};
use selkies::settings::{self, Settings};

/// `selkies gpu-probe`, over the settings the probe reads.
fn gpu_probe_tool(_prog: &str, args: &[String]) -> i32 {
    settings::install(Settings::parse(&[], &|name| std::env::var(name).ok()));
    selkies::stats::gpu_probe::main(args)
}

/// `selkies resize WxH`: resizes the display and prints the size it took as `(w, h)`, or `None`;
/// `selkies session` reads that line. A Wayland server answering on the display control socket
/// resizes its own screen ([`selkies::display::control`]); otherwise the X server `DISPLAY`
/// names is resized here.
fn resize_tool(prog: &str, args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("usage: {prog} <WxH>");
        return 0;
    }
    let Some(resolution) = args.first() else {
        eprintln!("usage: {prog} <WxH>");
        return 2;
    };
    #[cfg(target_os = "linux")]
    if let Some(answer) = selkies::display::control::request_resize(resolution) {
        println!("{answer}");
        return 0;
    }
    settings::install(Settings::parse(&[], &|name| std::env::var(name).ok()));
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return 1;
    };
    match runtime.block_on(selkies::display::resize_display(resolution, None, None)) {
        Some((w, h)) => println!("({w}, {h})"),
        None => println!("None"),
    }
    0
}

/// `selkies manual-size [server arguments]`: the `WxH` a manual resolution locks the stream to,
/// resolved from the arguments and environment the server would be started with, or nothing
/// where none is set; the image's entrypoint presets the X display to it before the server starts.
fn manual_size_tool(_prog: &str, args: &[String]) -> i32 {
    let resolved = Settings::parse(args, &|name| std::env::var(name).ok());
    if resolved.manual_resolution().on {
        println!("{}x{}", resolved.manual_width(), resolved.manual_height());
    }
    0
}

/// `selkies start-framerate [server arguments]`: the frame rate the stream starts at, resolved
/// as `manual-size` resolves its size, or nothing where none is set or it is zero; an image
/// whose X server has a refresh rate of its own starts it at this one.
fn start_framerate_tool(_prog: &str, args: &[String]) -> i32 {
    let resolved = Settings::parse(args, &|name| std::env::var(name).ok());
    if let Some(rate) = start_framerate(&resolved) {
        println!("{rate}");
    }
    0
}

/// The frame rate `settings` names for the stream to start at, in whole frames a second.
fn start_framerate(settings: &Settings) -> Option<u32> {
    let rate = settings
        .range_default("framerate")
        .filter(|_| settings.was_provided("framerate"))?
        .as_f64();
    (rate >= 1.0).then(|| rate.round() as u32)
}

/// Fix glibc's mmap threshold at 1 MiB and its trim threshold at 2 MiB for the streaming server.
///
/// Left dynamic, freeing a large video buffer raises both, and later buffers stay on the heap
/// after disconnect. Per-frame buffers under 1 MiB stay on the heap, and the 2 MiB trim threshold
/// keeps its top from being returned and faulted back in every frame.
/// Leave explicit threshold assignments, even empty or malformed ones, to glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn configure_video_allocations() {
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!(
            "selkies {} ({})",
            env!("CARGO_PKG_VERSION"),
            selkies::native_libraries()
        );
        println!("{}", selkies::http::embedded::summary());
        return ExitCode::SUCCESS;
    }
    let known_command = args.first().is_some_and(|name| {
        selkies::commands::COMMANDS
            .iter()
            .any(|command| command.name == name)
    });
    if !known_command && args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", Settings::help_text(&selkies::commands::help_epilog()));
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    selkies::commands::carried::become_unpacked();
    if selkies::commands::standalone::wanted(&args, |name| std::env::var(name).ok()) {
        return ExitCode::from(selkies::commands::standalone::main().clamp(0, 255) as u8);
    }
    selkies::commands::install_tool("gpu-probe", gpu_probe_tool);
    selkies::commands::install_tool("resize", resize_tool);
    selkies::commands::install_tool("manual-size", manual_size_tool);
    selkies::commands::install_tool("start-framerate", start_framerate_tool);
    if let Some(status) = selkies::commands::run(&std::env::args().collect::<Vec<_>>()) {
        return ExitCode::from(status.clamp(0, 255) as u8);
    }
    selkies::log::configure(false);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    configure_video_allocations();
    let resolved = Settings::parse(&args, &|name| std::env::var(name).ok());
    selkies::log::configure(resolved.debug().on);
    for token in &resolved.unknown_args {
        if token.starts_with('-') {
            warn!(target: "settings", "Ignoring unrecognized argument {}", token.split('=').next().unwrap_or(token));
        }
    }
    let quarantine = selkies::quarantine::Mode::parse(resolved.quarantine_xdg());
    settings::install(resolved);
    if let Some(root) = selkies::quarantine::apply_to_process(quarantine) {
        info!(target: "main", "The session's writes are quarantined ({}) under {}", quarantine.name(), root.display());
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!(target: "main", "Error in main: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(selkies::server::run()) {
        Ok(()) => {
            info!(target: "main", "Server stopped by signal");
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!(target: "main", "Error in main: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_framerate_is_the_one_that_was_set() {
        let of = |value: Option<&str>| {
            let settings = Settings::parse(&[], &|name| {
                value
                    .filter(|_| name == "SELKIES_FRAMERATE")
                    .map(str::to_owned)
            });
            start_framerate(&settings)
        };
        assert_eq!(of(None), None);
        assert_eq!(of(Some("120")), Some(120));
        assert_eq!(of(Some("30,8-240")), Some(30));
        assert_eq!(of(Some("144-144")), Some(144));
        let args = ["--framerate=90".to_string()];
        let settings = Settings::parse(&args, &|_| None);
        assert_eq!(start_framerate(&settings), Some(90));
    }
}
