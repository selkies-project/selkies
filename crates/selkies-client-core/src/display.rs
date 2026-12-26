/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A display beside the primary, over a connection of its own as a page's is: its picture, and what is
//! typed and pointed at in its window. The sound, the clipboard, the gamepads and the settings are
//! the primary's.

use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::carrier::Carrier;
use crate::decode::DecodedFrame;
use crate::picture::{Pictures, Told};
use crate::stills::{StillChange, Stills};
use crate::transport::NativeTransport as _;
use crate::types::{ClientConfig, TransportEvent};
use selkies_ui::contract::ConnectionStatus;

/// The verbs and the events that may wait.
const VERBS: usize = 256;
const EVENTS: usize = 32;

/// What comes of a display.
#[derive(Debug)]
pub enum DisplayEvent {
    Picture(DecodedFrame),
    Still(Vec<StillChange>),
    /// The display is no more, and why; nothing comes after it.
    Ended(String),
}

/// An open display. It is closed as it is dropped.
#[derive(Debug)]
pub struct RemoteDisplay {
    says: mpsc::Sender<String>,
    events: mpsc::Receiver<DisplayEvent>,
}

impl RemoteDisplay {
    /// Open the display `config` names, on the side of the primary it names. `in_memory` is whether
    /// the processor draws its pictures, and `wake` is called as one comes.
    #[must_use]
    pub fn open(
        runtime: &Handle,
        config: ClientConfig,
        in_memory: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> RemoteDisplay {
        let (says, verbs) = mpsc::channel(VERBS);
        let (tells, events) = mpsc::channel(EVENTS);
        runtime.spawn(async move {
            let wake = Arc::new(wake);
            let ended = serve(config, verbs, &tells, in_memory, &wake).await;
            let _ = tells.send(DisplayEvent::Ended(ended)).await;
            wake();
        });
        RemoteDisplay { says, events }
    }

    /// Say `verb` on the display's connection.
    pub fn say(&self, verb: String) {
        if self.says.try_send(verb).is_err() {
            log::debug!("the display takes no more input");
        }
    }

    /// The next event that has come already.
    pub fn try_next(&mut self) -> Option<DisplayEvent> {
        self.events.try_recv().ok()
    }

    /// The next event, `None` past the last.
    pub async fn next(&mut self) -> Option<DisplayEvent> {
        self.events.recv().await
    }
}

/// Stream the display until its handle is dropped or the server ends it; why it ended.
async fn serve(
    config: ClientConfig,
    mut verbs: mpsc::Receiver<String>,
    tells: &mpsc::Sender<DisplayEvent>,
    in_memory: bool,
    wake: &Arc<impl Fn() + Send + Sync + 'static>,
) -> String {
    let connection = match Carrier::connect(config).await {
        Ok(connection) => connection,
        Err(e) => return e.to_string(),
    };
    let shown = tells.clone();
    let woken = Arc::clone(wake);
    let (pictures, mut told) = Pictures::begin(move |picture| {
        if in_memory {
            picture.pixels();
        }
        // A window that is behind shows the next one.
        let _ = shown.try_send(DisplayEvent::Picture(picture));
        woken();
    });
    let shown = tells.clone();
    let woken = Arc::clone(wake);
    let stills = Stills::begin(move |changes| {
        let _ = shown.blocking_send(DisplayEvent::Still(changes));
        woken();
    });
    let mut why = String::new();
    loop {
        let event = tokio::select! {
            event = connection.recv_event() => event,
            verb = verbs.recv() => {
                let Some(verb) = verb else { break };
                let _ = connection.send_control(verb).await;
                continue;
            }
            Some(told) = told.recv() => {
                if let Told::Decoded { frame_id, decode_ms } = told {
                    let _ = connection.send_frame_ack(frame_id, decode_ms).await;
                }
                // The settings are the primary's, whose decoder is the same and says what it does
                // not decode.
                if let Some(verb) = told.verb() {
                    let _ = connection.send_control(verb).await;
                }
                continue;
            }
        };
        match event {
            Some(TransportEvent::VideoFrame(frame)) => pictures.frame(frame),
            Some(TransportEvent::JpegStripe(stripe)) => pictures.stripe(stripe),
            Some(TransportEvent::StillUpdate(still)) => {
                if let Some(change) = stills.take(still) {
                    let _ = tells.send(DisplayEvent::Still(vec![change])).await;
                    wake();
                }
            }
            Some(TransportEvent::Notice(notice)) => why = notice,
            Some(TransportEvent::Refused(err)) => why = err.to_string(),
            Some(TransportEvent::UntrustedCertificate(certificate)) => {
                why = certificate.to_string();
            }
            Some(TransportEvent::ConnectionChanged(
                ConnectionStatus::Failed | ConnectionStatus::Disconnected,
            ))
            | None => break,
            Some(_) => {}
        }
    }
    let _ = connection.close().await;
    why
}
