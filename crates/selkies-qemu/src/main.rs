// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The `selkies-qemu` session process, joining one QEMU peer to one compositor.

use std::sync::Arc;
use std::time::Duration;

use selkies_qemu::config::{Action, Config, USAGE};
use selkies_qemu::dbus::QemuClient;
use selkies_qemu::dbus::audio::{
    AudioOut, AudioOutputThread, MICROPHONE_CAPACITY, Microphone, run_microphone,
};
use selkies_qemu::event::{InputEvent, display_channel};
use selkies_qemu::wayland;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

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
        Ok(Action::Run(config)) => {
            init_logging(&config.log_level);
            match run(config).await {
                Ok(()) => 0,
                Err(error) => {
                    error!(target: "main", %error, "session ended with an error");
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

fn init_logging(level: &str) {
    let filter = EnvFilter::new(format!("selkies_qemu={level},warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

async fn run(mut config: Config) -> Result<(), String> {
    let (display_sender, mut display_receiver) = display_channel();
    let (input_sender, input_receiver) = mpsc::channel::<InputEvent>(256);
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let audio_output = AudioOut::new();
    let microphone = Microphone::new(MICROPHONE_CAPACITY);
    let playback = if config.audio_mode.plays_output() {
        Some(AudioOutputThread::start(&config, audio_output.clone())?)
    } else {
        None
    };

    let client = Arc::new(
        QemuClient::connect(
            &config,
            display_sender,
            audio_output,
            Arc::clone(&microphone),
        )
        .await?,
    );
    config.consoles = client
        .consoles()
        .iter()
        .max()
        .copied()
        .unwrap_or(0)
        .saturating_add(1);
    info!(target: "main", consoles = ?client.consoles(), callbacks = client.callback_count(), "QEMU session bridge active");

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
        async move { wayland::run(&config, &mut display_receiver, input, shutdown).await }
    });
    let input_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.run_input(input_receiver, shutdown_receiver).await }
    });

    let mut tasks = Tasks {
        wayland: wayland_task,
        input: input_task,
        microphone: microphone_task,
    };
    let outcome = tokio::select! {
        result = &mut tasks.wayland => flatten_join(result),
        result = &mut tasks.input => flatten_join(result),
        _ = client.closed() => Err("QEMU D-Bus control connection closed".to_owned()),
        result = termination_signal() => result,
    };
    let _ = shutdown_sender.send(true);
    tasks.stop().await;
    drop(playback);
    outcome
}

struct Tasks {
    wayland: JoinHandle<Result<(), String>>,
    input: JoinHandle<Result<(), String>>,
    microphone: Option<JoinHandle<()>>,
}

impl Tasks {
    async fn stop(&mut self) {
        stop_with_timeout(&mut self.wayland).await;
        stop_with_timeout(&mut self.input).await;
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
    warn!(target: "main", %error, "session task stopped during cleanup");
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
