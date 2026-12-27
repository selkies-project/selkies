/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Uploads on their way from the root to whom they are for ([`Recipient`]).
//!
//! That takes as long as the recipient does, a slow guest's disk minutes, and a proxy lets no
//! request go unanswered that long. So a delivery goes on by itself, and a page that waited
//! [`SOON`] is told that it does: on its WebSocket, or by the answer to its `POST`, whose
//! `delivery` it then asks for again, each time answered after [`ASK`] at the latest. How a
//! delivery ended is kept for [`KEPT`], for a page whose answer was lost.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{oneshot, watch};

use super::upload::{record_failure, uploaded};
use super::{FilesState, Recipient};

/// How long a page waits before it hears that the delivery goes on, and how long each time after.
pub(super) const SOON: Duration = Duration::from_secs(2);
pub(super) const ASK: Duration = Duration::from_secs(20);
/// How long a page can ask how a delivery ended.
const KEPT: Duration = Duration::from_secs(600);

/// How it ended: the recipient has the upload, or why not.
type Ended = Result<(), String>;

/// Where an upload is on its way.
#[derive(Clone)]
enum State {
    /// Behind others that are for the same recipient.
    Waiting,
    /// The recipient takes it.
    Begun,
    Ended(Ended),
}

/// One upload on its way.
#[derive(Clone)]
pub(super) struct Delivery {
    /// What a page asks for it by, which nobody guesses.
    pub id: String,
    pub bytes: u64,
    state: watch::Receiver<State>,
    /// Whether the page, told that it waits, has yet to hear that it does no longer.
    untold: Arc<AtomicBool>,
}

impl Delivery {
    /// How it ended, where it does within `wait`. A page to be told that it no longer waits is not
    /// kept for that long.
    pub async fn within(&mut self, wait: Duration) -> Option<Ended> {
        let untold = &self.untold;
        let news = self.state.wait_for(|state| match state {
            State::Waiting => false,
            State::Begun => untold.load(Ordering::Relaxed),
            State::Ended(_) => true,
        });
        match tokio::time::timeout(wait, news).await {
            Ok(Ok(state)) => match &*state {
                State::Ended(ended) => Some(ended.clone()),
                _ => None,
            },
            Ok(Err(_)) => Some(Err("the delivery was given up".to_string())),
            Err(_) => None,
        }
    }

    /// Whether it waits for others, as the page is told now.
    pub fn waits(&self) -> bool {
        let waits = matches!(*self.state.borrow(), State::Waiting);
        self.untold.store(waits, Ordering::Relaxed);
        waits
    }
}

/// The deliveries a page was told to ask for.
#[derive(Default)]
pub(crate) struct Deliveries(Mutex<HashMap<String, Delivery>>);

impl Deliveries {
    pub(super) fn get(&self, id: &str) -> Option<Delivery> {
        self.0.lock().get(id).cloned()
    }
}

/// Let the page ask for `delivery` until [`KEPT`] after its end.
pub(super) fn keep(state: &Arc<FilesState>, mut delivery: Delivery) {
    let state = state.clone();
    let id = delivery.id.clone();
    state
        .deliveries
        .0
        .lock()
        .insert(id.clone(), delivery.clone());
    tokio::spawn(async move {
        let ended = |state: &State| matches!(state, State::Ended(_));
        let _ = delivery.state.wait_for(ended).await;
        tokio::time::sleep(KEPT).await;
        state.deliveries.0.lock().remove(&id);
    });
}

/// Hand the upload `name` of `bytes` to `recipient` and record how that ends, whether or not a
/// page still waits.
pub(super) fn start(
    state: &Arc<FilesState>,
    recipient: Arc<dyn Recipient>,
    name: &str,
    bytes: u64,
) -> Delivery {
    let (told, on) = watch::channel(State::Waiting);
    let delivery = Delivery {
        id: format!("{:032x}", rand::random::<u128>()),
        bytes,
        state: on,
        untold: Arc::default(),
    };
    let (state, name) = (state.clone(), name.to_string());
    tokio::spawn(async move {
        let (begun, turn) = oneshot::channel();
        let mut delivered = recipient.deliver(&name, begun);
        let ended = tokio::select! {
            biased;
            ended = &mut delivered => ended,
            Ok(()) = turn => {
                told.send_replace(State::Begun);
                delivered.await
            }
        };
        match &ended {
            Ok(()) => uploaded(&state, &name, bytes),
            Err(refusal) => record_failure(&state, &name, refusal),
        }
        told.send_replace(State::Ended(ended));
    });
    delivery
}

/// What a page is told of a delivery that goes on.
pub(super) fn goes_on(delivery: &Delivery) -> serde_json::Value {
    json!({
        "status": "delivering",
        "delivery": delivery.id,
        "bytes": delivery.bytes,
        "waits": delivery.waits(),
    })
}
