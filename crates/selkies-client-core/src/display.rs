/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A display beside the primary, over a connection of its own as a page's is: its picture, and what is
//! typed and pointed at in its window. The sound, the clipboard, the gamepads and the settings are
//! the primary's.

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::carrier::Carrier;
use crate::decode::DecodedFrame;
use crate::input::Backlog;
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
    /// What found no room there.
    backlog: Mutex<Backlog<String>>,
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
        RemoteDisplay {
            says,
            backlog: Mutex::default(),
            events,
        }
    }

    /// Say `verb` on the display's connection, once that takes it.
    pub fn say(&self, verb: String) {
        self.backlog.lock().say(&self.says, verb);
    }

    /// Whether something waits for the connection to take it.
    #[must_use]
    pub fn waits(&self) -> bool {
        self.backlog.lock().waits()
    }

    /// The next event that has come already. Asked for now and then, which also sends on what
    /// waited for the connection.
    pub fn try_next(&mut self) -> Option<DisplayEvent> {
        self.backlog.lock().go(&self.says);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_that_stands_is_told_that_the_button_came_up() {
        let (says, mut verbs) = mpsc::channel(2);
        let (_tells, events) = mpsc::channel(1);
        let mut display = RemoteDisplay {
            says,
            backlog: Mutex::default(),
            events,
        };
        for x in 0..500 {
            display.say(format!("m,{x},0,1,0"));
        }
        display.say("m,500,0,0,0".to_owned());
        let mut heard = Vec::new();
        while let Ok(verb) = verbs.try_recv() {
            heard.push(verb);
            assert!(display.try_next().is_none());
        }
        let due = [
            "m,0,0,1,0",
            "m,1,0,1,0",
            "m,2,0,1,0",
            "m,499,0,1,0",
            "m,500,0,0,0",
        ];
        assert_eq!(heard, due);
    }
}
