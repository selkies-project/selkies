/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What other threads tell the window's: a channel whose every message wakes it, as it sleeps while
//! nothing happens.

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::{SendError, TrySendError};

use crate::painter::Painter;

/// The sending end.
#[derive(Debug)]
pub struct Tells<T> {
    to: mpsc::Sender<T>,
    painter: Arc<Painter>,
}

impl<T> Clone for Tells<T> {
    fn clone(&self) -> Self {
        Self {
            to: self.to.clone(),
            painter: Arc::clone(&self.painter),
        }
    }
}

/// A channel with room for `room` messages to the thread `painter` wakes.
pub fn channel<T>(room: usize, painter: &Arc<Painter>) -> (Tells<T>, mpsc::Receiver<T>) {
    let (to, from) = mpsc::channel(room);
    let painter = Arc::clone(painter);
    (Tells { to, painter }, from)
}

impl<T> Tells<T> {
    /// Tells it once there is room.
    ///
    /// # Errors
    ///
    /// Returns the message where nobody hears it any more.
    pub async fn send(&self, message: T) -> Result<(), SendError<T>> {
        // A full channel is one the window has not looked into.
        if self.to.capacity() == 0 {
            self.painter.wake();
        }
        self.to.send(message).await?;
        self.painter.wake();
        Ok(())
    }

    /// Waits until nobody hears it any more.
    pub async fn closed(&self) {
        self.to.closed().await;
    }

    /// Whether nobody hears it any more.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.to.is_closed()
    }

    /// Tells it from a thread that may wait.
    ///
    /// # Errors
    ///
    /// Returns the message where nobody hears it any more.
    pub fn blocking_send(&self, message: T) -> Result<(), SendError<T>> {
        if self.to.capacity() == 0 {
            self.painter.wake();
        }
        self.to.blocking_send(message)?;
        self.painter.wake();
        Ok(())
    }

    /// Tells it now or not at all.
    ///
    /// # Errors
    ///
    /// Returns the message where there is no room or nobody hears it.
    pub fn try_send(&self, message: T) -> Result<(), TrySendError<T>> {
        let sent = self.to.try_send(message);
        self.painter.wake();
        sent
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn every_message_wakes_the_window_and_a_heap_of_them_does_so_once() {
        let (painter, woken) = (Arc::new(Painter::default()), Arc::new(AtomicUsize::new(0)));
        let count = Arc::clone(&woken);
        painter.wake_by(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let (tells, mut hears) = channel(2, &painter);
        assert!(tells.try_send(1).is_ok());
        assert!(tells.blocking_send(2).is_ok());
        assert!(tells.try_send(3).is_err(), "there is no room");
        assert_eq!(woken.load(Ordering::Relaxed), 1);
        painter.looks();
        assert_eq!((hears.try_recv(), hears.try_recv()), (Ok(1), Ok(2)));
        assert!(tells.try_send(4).is_ok());
        assert_eq!(woken.load(Ordering::Relaxed), 2, "it looked since");
    }
}
