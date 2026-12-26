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
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::agent::FileReceiver;
use crate::config::Config;
use crate::dbus::QemuClient;
use crate::dbus::audio::{AudioOut, MICROPHONE_CAPACITY, Microphone, run_microphone};
use crate::event::{ClipboardEvent, InputEvent, display_channel};
use crate::wayland::{self, GuestClipboard};

/// How long after QEMU ended it is looked for again.
const RECONNECT_PAUSE: Duration = Duration::from_millis(500);

/// Why a session ended with an error.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// QEMU is gone, or did not take the connection.
    Qemu(String),
    /// The compositor or this process.
    Here(String),
}

/// Runs a QEMU D-Bus ↔ Wayland bridge session until `shutdown` becomes `true`, QEMU ends, or the
/// Wayland session does. With `config.reconnect` a QEMU that was there and ended is waited for,
/// and a new session begins. `densities` are the pixels per inch of the screens the consoles are
/// shown on, 0 where only the compositor can say; `files` brings the files the guest's agent gets.
///
/// # Errors
///
/// Returns an error if QEMU or Wayland fails to connect or terminates abnormally.
pub async fn run(
    config: &Config,
    densities: watch::Receiver<[u32; 2]>,
    files: FileReceiver,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut config = config.clone();
    let files = Arc::new(Mutex::new(files));
    keep(config.reconnect, shutdown.clone(), |again| {
        config.wait_for_qemu |= again;
        let (config, densities) = (config.clone(), densities.clone());
        let files = Arc::clone(&files);
        let shutdown = shutdown.clone();
        async move { run_once(config, densities, files, shutdown).await }
    })
    .await
}

/// Runs `session`, told whether it is a repetition, and again after each end of QEMU's while
/// `reconnect` holds. A session says whether QEMU took it; until one did, its end is final.
async fn keep<F, S>(
    reconnect: bool,
    mut shutdown: watch::Receiver<bool>,
    mut session: F,
) -> Result<(), String>
where
    F: FnMut(bool) -> S,
    S: Future<Output = (bool, Result<(), Ended>)>,
{
    let mut again = false;
    loop {
        let (active, outcome) = session(again).await;
        again |= active;
        match outcome {
            Ok(()) => return Ok(()),
            Err(Ended::Qemu(error)) if reconnect && again => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                warn!(target: "qemu", "QEMU ended ({error}); waiting for it to come back");
            }
            Err(Ended::Qemu(error) | Ended::Here(error)) => return Err(error),
        }
        tokio::select! {
            () = tokio::time::sleep(RECONNECT_PAUSE) => {}
            () = wait_for_shutdown(&mut shutdown) => return Ok(()),
        }
    }
}

/// One session, and whether QEMU took it.
async fn run_once(
    mut config: Config,
    densities: watch::Receiver<[u32; 2]>,
    files: Arc<Mutex<FileReceiver>>,
    mut shutdown: watch::Receiver<bool>,
) -> (bool, Result<(), Ended>) {
    if *shutdown.borrow() {
        return (false, Ok(()));
    }
    let (display_sender, mut display_receiver) = display_channel();
    let (input_sender, input_receiver) = mpsc::channel::<InputEvent>(256);
    let (task_shutdown_sender, task_shutdown_receiver) = watch::channel(false);
    let (clip_to_wayland_tx, clip_to_wayland_rx) = if config.clipboard {
        let (tx, rx) = mpsc::channel::<ClipboardEvent>(16);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let audio_output = if config.audio_mode.plays_output() {
        AudioOut::playing(&config)
    } else {
        AudioOut::new()
    };
    let microphone = Microphone::new(MICROPHONE_CAPACITY);

    let client = tokio::select! {
        result = QemuClient::connect(
            &config,
            display_sender,
            audio_output.clone(),
            Arc::clone(&microphone),
            clip_to_wayland_tx,
            shutdown.clone(),
        ) => match result {
            Ok(client) => Arc::new(client),
            Err(error) => return (false, Err(Ended::Qemu(error))),
        },
        () = wait_for_shutdown(&mut shutdown) => {
            let _ = task_shutdown_sender.send(true);
            audio_output.close();
            return (false, Ok(()));
        }
    };
    config.consoles = u32::try_from(client.consoles().len()).unwrap_or(1).max(1);
    let guest_clipboard = client
        .has_clipboard()
        .then_some(clip_to_wayland_rx)
        .flatten()
        .map(|events| GuestClipboard {
            events,
            pictures: client.carries_pictures(),
        });
    info!(
        target: "qemu",
        "QEMU session bridge active: consoles={:?}, callbacks={}, clipboard={}",
        client.consoles(),
        client.callback_count(),
        client.has_clipboard()
    );

    let webcam_task = config.webcam_socket_path().map(|socket| {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.run_webcam(socket).await })
    });
    let agent_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.run_agent(&mut *files.lock().await).await }
    });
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
                guest_clipboard,
                densities,
                task_shutdown,
            )
            .await
        }
    });
    let input_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .run_input(input_receiver, task_shutdown_receiver)
                .await
        }
    });

    let mut tasks = Tasks {
        wayland: Some(wayland_task),
        input: Some(input_task),
        microphone: microphone_task,
        webcam: webcam_task,
        agent: Some(agent_task),
    };
    let outcome = tokio::select! {
        result = tasks.wayland.as_mut().expect("wayland task active") => {
            tasks.wayland = None;
            flatten_join(result).map_err(Ended::Here)
        }
        result = tasks.input.as_mut().expect("input task active") => {
            tasks.input = None;
            flatten_join(result).map_err(Ended::Qemu)
        }
        () = client.closed() => Err(Ended::Qemu("QEMU closed its D-Bus connection".to_owned())),
        () = wait_for_shutdown(&mut shutdown) => Ok(()),
    };
    let _ = task_shutdown_sender.send(true);
    tasks.stop().await;
    audio_output.close();
    (true, outcome)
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
    /// Has no end of its own: dropped, the guest's camera is unplugged.
    webcam: Option<JoinHandle<()>>,
    /// Nor has this one, and the next session's waits for the files it holds.
    agent: Option<JoinHandle<()>>,
}

impl Tasks {
    async fn stop(&mut self) {
        if let Some(webcam) = self.webcam.take() {
            webcam.abort();
        }
        if let Some(agent) = self.agent.take() {
            agent.abort();
            let _ = agent.await;
        }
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
        let (_, densities) = watch::channel([0; 2]);
        assert_eq!(
            run(&config, densities, crate::agent::files().1, rx).await,
            Ok(())
        );
    }

    fn gone() -> Result<(), Ended> {
        Err(Ended::Qemu("gone".to_owned()))
    }

    /// Runs `keep` over sessions that end as told, and returns how each was started.
    async fn kept(
        reconnect: bool,
        ends: Vec<(bool, Result<(), Ended>)>,
    ) -> (Vec<bool>, Result<(), String>) {
        let (_stop, stopped) = watch::channel(false);
        let mut ends = ends.into_iter();
        let mut started = Vec::new();
        let outcome = keep(reconnect, stopped, |again| {
            started.push(again);
            std::future::ready(ends.next().expect("no more sessions"))
        })
        .await;
        (started, outcome)
    }

    #[tokio::test(start_paused = true)]
    async fn a_qemu_that_was_there_is_waited_for_when_asked() {
        // It ends, is not up when looked for, and is there once more.
        let ends = vec![(true, gone()), (false, gone()), (true, Ok(()))];
        assert_eq!(kept(true, ends).await, (vec![false, true, true], Ok(())));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_is_final_unless_qemu_ended_and_was_to_be_waited_for() {
        let error = Err("gone".to_owned());
        assert_eq!(
            kept(false, vec![(true, gone())]).await,
            (vec![false], error.clone())
        );
        assert_eq!(
            kept(true, vec![(false, gone())]).await,
            (vec![false], error.clone())
        );
        let here = Err(Ended::Here("gone".to_owned()));
        assert_eq!(kept(true, vec![(true, here)]).await, (vec![false], error));
    }

    #[tokio::test]
    async fn a_shutdown_ends_the_wait_for_qemu() {
        let (stop, stopped) = watch::channel(false);
        let waiting = tokio::spawn(keep(true, stopped, |_| std::future::ready((true, gone()))));
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.send(true).unwrap();
        assert_eq!(waiting.await.unwrap(), Ok(()));
    }
}
