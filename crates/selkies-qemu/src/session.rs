// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Bridge lifecycle joining one QEMU D-Bus peer to one Wayland compositor.

use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::dbus::QemuClient;
use crate::dbus::audio::{
    AudioOut, AudioOutputThread, MICROPHONE_CAPACITY, Microphone, run_microphone,
};
use crate::event::{ClipboardEvent, InputEvent, display_channel};
use crate::usbredir;
use crate::wayland;

/// Runs a QEMU D-Bus ↔ Wayland bridge session until `shutdown` becomes `true`, QEMU closes its
/// control connection, or the Wayland session ends.
///
/// # Errors
///
/// Returns an error if QEMU or Wayland fails to connect or terminates abnormally.
pub async fn run(config: &Config, mut shutdown: watch::Receiver<bool>) -> Result<(), String> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let mut config = config.clone();
    let (display_sender, mut display_receiver) = display_channel();
    let (input_sender, input_receiver) = mpsc::channel::<InputEvent>(256);
    let (task_shutdown_sender, task_shutdown_receiver) = watch::channel(false);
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
            shutdown.clone(),
        ) => Arc::new(result?),
        () = wait_for_shutdown(&mut shutdown) => {
            let _ = task_shutdown_sender.send(true);
            drop(playback);
            return Ok(());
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
        target: "qemu",
        "QEMU session bridge active: consoles={:?}, callbacks={}, clipboard={}, usbredir_hid={}, usbredir_webcam={}",
        client.consoles(),
        client.callback_count(),
        client.has_clipboard(),
        client.has_usbredir_hid(),
        client.has_usbredir_webcam()
    );

    let mut auxiliary_tasks = client.spawn_usbredir(task_shutdown_receiver.clone());
    if let Some(webcam) = client.usbredir_webcam() {
        if let Some(source) = config.resolved_webcam_socket_path() {
            let task_shutdown = task_shutdown_receiver.clone();
            auxiliary_tasks.push(tokio::spawn(async move {
                usbredir::run_webcam_mjpeg_feeder(source, webcam, task_shutdown).await;
            }));
        } else {
            warn!(
                target: "usbredir",
                "QEMU exported a usbredir webcam chardev, but no webcam socket path is configured (set XDG_RUNTIME_DIR or --webcam-socket)"
            );
        }
    }

    let microphone_task = if config.microphone && config.audio_mode.captures_input() {
        let config = config.clone();
        let task_shutdown = task_shutdown_receiver.clone();
        Some(tokio::spawn(async move {
            run_microphone(&config, Arc::clone(&microphone), task_shutdown).await;
        }))
    } else {
        None
    };
    let wayland_task = tokio::spawn({
        let config = config.clone();
        let input = input_sender.clone();
        let task_shutdown = task_shutdown_receiver.clone();
        async move {
            wayland::run(
                &config,
                &mut display_receiver,
                input,
                active_clip_to_qemu_tx,
                active_clip_from_qemu_rx,
                task_shutdown,
            )
            .await
        }
    });
    let input_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .run_input(
                    input_receiver,
                    active_clip_to_qemu_rx,
                    task_shutdown_receiver,
                )
                .await
        }
    });

    let mut tasks = Tasks {
        wayland: Some(wayland_task),
        input: Some(input_task),
        microphone: microphone_task,
        auxiliary: auxiliary_tasks,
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
        () = wait_for_shutdown(&mut shutdown) => Ok(()),
    };
    let _ = task_shutdown_sender.send(true);
    tasks.stop().await;
    drop(playback);
    outcome
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

struct Tasks {
    wayland: Option<JoinHandle<Result<(), String>>>,
    input: Option<JoinHandle<Result<(), String>>>,
    microphone: Option<JoinHandle<()>>,
    auxiliary: Vec<JoinHandle<()>>,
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
        for mut task in self.auxiliary.drain(..) {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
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
    warn!(target: "qemu", "session task stopped during cleanup: {error}");
}

fn flatten_join(result: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    result.map_err(|error| format!("session task failed: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Action;

    #[tokio::test]
    async fn run_returns_immediately_when_shutdown_is_already_set() {
        let Action::Run(config) = Config::parse(
            [
                "--dbus-addr",
                "unix:path=/nonexistent-selkies-qemu-test.sock",
                "--audio-mode",
                "off",
            ],
            |_| None,
        )
        .unwrap() else {
            panic!("expected Action::Run");
        };
        let (_tx, rx) = watch::channel(true);
        assert_eq!(run(&config, rx).await, Ok(()));
    }
}
