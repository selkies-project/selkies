// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The `selkies-qemu` session process, joining one QEMU peer to one compositor.

use std::sync::Arc;
use std::time::Duration;

use log::{error, info, warn};
use selkies_qemu::config::{Action, Config, USAGE};
use selkies_qemu::dbus::QemuClient;
use selkies_qemu::dbus::audio::{
    AudioOut, AudioOutputThread, MICROPHONE_CAPACITY, Microphone, run_microphone,
};
use selkies_qemu::event::{ClipboardEvent, InputEvent, display_channel};
use selkies_qemu::profile::{render_selkies_env, resolve_capabilities};
use selkies_qemu::wayland;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let code = match Config::parse(std::env::args().skip(1), |key| std::env::var(key).ok()) {
        Ok(Action::Help) => {
            print!("{USAGE}");
            0
        }
        Ok(Action::Version) => {
            println!("selkies-qemu {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Action::PrintSelkiesEnv(request)) => {
            selkies_qemu::log::init(&request.log_level);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let result = tokio::select! {
                res = resolve_capabilities(&request, shutdown_rx) => res,
                signal = termination_signal() => {
                    let _ = shutdown_tx.send(true);
                    match signal {
                        Ok(()) => Err("canceled".to_owned()),
                        Err(error) => Err(error),
                    }
                }
            };
            match result {
                Ok(caps) => {
                    print!("{}", render_selkies_env(&caps, request.format));
                    0
                }
                Err(error) => {
                    error!(target: "main", "probe failed: {error}");
                    eprintln!("selkies-qemu: {error}");
                    1
                }
            }
        }
        Ok(Action::Run(config)) => {
            selkies_qemu::log::init(&config.log_level);
            match run(*config).await {
                Ok(()) => 0,
                Err(error) => {
                    error!(target: "main", "session ended with an error: {error}");
                    eprintln!("selkies-qemu: {error}");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("selkies-qemu: {error}");
            2
        }
    };
    std::process::exit(code);
}

async fn run(mut config: Config) -> Result<(), String> {
    let (display_sender, mut display_receiver) = display_channel();
    let (input_sender, input_receiver) = mpsc::channel::<InputEvent>(256);
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let (clip_to_wayland_tx, clip_to_wayland_rx) = if config.clipboard {
        let (tx, rx) = mpsc::channel::<ClipboardEvent>(16);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (clip_to_qemu_tx, clip_to_qemu_rx) = if config.clipboard {
        let (tx, rx) = mpsc::channel::<ClipboardEvent>(16);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let audio_output = AudioOut::new();
    let microphone = Microphone::new(MICROPHONE_CAPACITY);
    let playback = if config.audio_mode.plays_output() {
        Some(AudioOutputThread::start(&config, audio_output.clone())?)
    } else {
        None
    };

    let client = tokio::select! {
        result = QemuClient::connect(
            &config,
            display_sender,
            audio_output,
            Arc::clone(&microphone),
            clip_to_wayland_tx,
            shutdown_receiver.clone(),
        ) => Arc::new(result?),
        signal = termination_signal() => {
            let _ = shutdown_sender.send(true);
            drop(playback);
            return signal;
        }
    };
    config.consoles = u32::try_from(client.consoles().len()).unwrap_or(1).max(1);
    let active_clip_to_qemu_tx = client.has_clipboard().then_some(clip_to_qemu_tx).flatten();
    let active_clip_to_qemu_rx = client.has_clipboard().then_some(clip_to_qemu_rx).flatten();
    let active_clip_from_qemu_rx = client
        .has_clipboard()
        .then_some(clip_to_wayland_rx)
        .flatten();
    info!(
        target: "main",
        "QEMU session bridge active: consoles={:?}, callbacks={}, clipboard={}",
        client.consoles(),
        client.callback_count(),
        client.has_clipboard()
    );

    let microphone_task = if config.microphone && config.audio_mode.captures_input() {
        let config = config.clone();
        let shutdown = shutdown_receiver.clone();
        Some(tokio::spawn(async move {
            run_microphone(&config, Arc::clone(&microphone), shutdown).await;
        }))
    } else {
        None
    };
    let wayland_task = tokio::spawn({
        let config = config.clone();
        let input = input_sender.clone();
        let shutdown = shutdown_receiver.clone();
        async move {
            wayland::run(
                &config,
                &mut display_receiver,
                input,
                active_clip_to_qemu_tx,
                active_clip_from_qemu_rx,
                shutdown,
            )
            .await
        }
    });
    let input_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .run_input(input_receiver, active_clip_to_qemu_rx, shutdown_receiver)
                .await
        }
    });

    let mut tasks = Tasks {
        wayland: Some(wayland_task),
        input: Some(input_task),
        microphone: microphone_task,
    };
    let outcome = tokio::select! {
        result = tasks.wayland.as_mut().expect("wayland task active") => {
            tasks.wayland = None;
            flatten_join(result)
        }
        result = tasks.input.as_mut().expect("input task active") => {
            tasks.input = None;
            flatten_join(result)
        }
        _ = client.closed() => Err("QEMU D-Bus control connection closed".to_owned()),
        result = termination_signal() => result,
    };
    let _ = shutdown_sender.send(true);
    tasks.stop().await;
    drop(playback);
    outcome
}

struct Tasks {
    wayland: Option<JoinHandle<Result<(), String>>>,
    input: Option<JoinHandle<Result<(), String>>>,
    microphone: Option<JoinHandle<()>>,
}

impl Tasks {
    async fn stop(&mut self) {
        if let Some(mut wayland) = self.wayland.take() {
            stop_with_timeout(&mut wayland).await;
        }
        if let Some(mut input) = self.input.take() {
            stop_with_timeout(&mut input).await;
        }
        if let Some(microphone) = self.microphone.as_mut()
            && tokio::time::timeout(Duration::from_secs(2), &mut *microphone)
                .await
                .is_err()
        {
            microphone.abort();
            let _ = microphone.await;
        }
    }
}

async fn stop_with_timeout(task: &mut JoinHandle<Result<(), String>>) {
    match tokio::time::timeout(Duration::from_secs(2), &mut *task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => debug_task_error(&error),
        Ok(Err(error)) => debug_task_error(&error.to_string()),
        Err(_) => {
            task.abort();
            let _ = task.await;
        }
    }
}

fn debug_task_error(error: &str) {
    warn!(target: "main", "session task stopped during cleanup: {error}");
}

fn flatten_join(result: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    result.map_err(|error| format!("session task failed: {error}"))?
}

#[cfg(unix)]
async fn termination_signal() -> Result<(), String> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| format!("install SIGTERM handler: {error}"))?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.map_err(|error| format!("install SIGINT handler: {error}"))?;
        }
        _ = terminate.recv() => {}
    }
    info!(target: "main", "termination signal received");
    Ok(())
}

#[cfg(not(unix))]
async fn termination_signal() -> Result<(), String> {
    tokio::signal::ctrl_c()
        .await
        .map_err(|error| format!("install SIGINT handler: {error}"))?;
    info!(target: "main", "termination signal received");
    Ok(())
}
