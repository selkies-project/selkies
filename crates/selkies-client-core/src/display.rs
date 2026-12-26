/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A display beside the primary, over a connection of its own as a page's is: its picture, and what is
//! typed and pointed at in its window. The sound, the clipboard, the gamepads and the settings are
//! the primary's.

use std::time::Instant;

use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::carrier::Carrier;
use crate::decode::{AutoVideoDecoder, DecodedFrame, VideoDecoder as _};
use crate::transport::NativeTransport as _;
use crate::types::{ClientConfig, StillTileUpdate, TransportEvent};
use selkies_ui::contract::ConnectionStatus;

/// The verbs and the events that may wait.
const VERBS: usize = 256;
const EVENTS: usize = 32;

/// What comes of a display.
#[derive(Debug)]
pub enum DisplayEvent {
    Picture(DecodedFrame),
    Still(StillTileUpdate),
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
    /// Open the display `config` names, on the side of the primary it names.
    #[must_use]
    pub fn open(runtime: &Handle, config: ClientConfig) -> RemoteDisplay {
        let (says, verbs) = mpsc::channel(VERBS);
        let (tells, events) = mpsc::channel(EVENTS);
        runtime.spawn(async move {
            let ended = serve(config, verbs, &tells).await;
            let _ = tells.send(DisplayEvent::Ended(ended)).await;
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
) -> String {
    let connection = match Carrier::connect(config).await {
        Ok(connection) => connection,
        Err(e) => return e.to_string(),
    };
    let mut decoder = AutoVideoDecoder::new();
    let mut why = String::new();
    loop {
        let event = tokio::select! {
            event = connection.recv_event() => event,
            verb = verbs.recv() => {
                let Some(verb) = verb else { break };
                let _ = connection.send_control(verb).await;
                continue;
            }
        };
        let (frame_id, begun, decoded) = match event {
            Some(TransportEvent::VideoFrame(frame)) => {
                let begun = Instant::now();
                let decoded = decoder.decode_video(&frame).ok().flatten();
                (frame.frame_id, begun, decoded)
            }
            Some(TransportEvent::JpegStripe(stripe)) => {
                let begun = Instant::now();
                let decoded = decoder.decode_jpeg_stripe(&stripe).ok();
                (stripe.frame_id, begun, decoded)
            }
            Some(TransportEvent::StillUpdate(still)) => {
                let _ = tells.send(DisplayEvent::Still(still)).await;
                continue;
            }
            Some(TransportEvent::Notice(notice)) => {
                why = notice;
                continue;
            }
            Some(TransportEvent::UntrustedCertificate(certificate)) => {
                why = certificate.to_string();
                continue;
            }
            Some(TransportEvent::ConnectionChanged(
                ConnectionStatus::Failed | ConnectionStatus::Disconnected,
            ))
            | None => break,
            Some(_) => continue,
        };
        if let Some(decoded) = decoded {
            let took = begun.elapsed().as_secs_f32() * 1000.0;
            let _ = connection.send_frame_ack(frame_id, took).await;
            // A window that is behind shows the next one.
            let _ = tells.try_send(DisplayEvent::Picture(decoded));
        }
    }
    let _ = connection.close().await;
    why
}
