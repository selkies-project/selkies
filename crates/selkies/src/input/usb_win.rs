/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The experimental Windows VHF pipe in `addons/virtual-usb`, exposed through the same
//! [`super::usb::UsbHost`] boundary until a real USB/IP backend replaces it.
//!
//! The pipe forwards virtual HID reports in one direction. `claim` only reserves an id with this
//! process; there is no physical-device enumeration, USB request response, or cancellation, so
//! `list` reports those reservations rather than host hardware. Even a complete pipe write is
//! answered as an error because no response establishes a completed USB transfer. A failed write
//! is also an error, and reconnection never converts the unsent frame into a success.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use log::debug;

use super::usb::{UsbDevice, UsbHost};

/// The driver's pipe.
const PIPE: &str = r"\\.\pipe\selkies-usb";
/// The driver's maximum payload and id lengths, from `addons/virtual-usb/protocol.h`.
const MAX_PAYLOAD: usize = 1024;
const MAX_ID: usize = 128;

static NO_DRIVER_NOTICE: AtomicBool = AtomicBool::new(false);

/// A connection to the driver, with a factory for real native stream/error tests.
type PipeConnector = dyn Fn() -> std::io::Result<File> + Send + Sync;

/// The host over the VHF driver's named pipe.
struct PipeHost {
    connect_stream: Arc<PipeConnector>,
    pipe: Mutex<Option<File>>,
    claimed: Mutex<HashSet<String>>,
}

impl PipeHost {
    /// Build the native host over the driver's constant named pipe, not a user-selected path.
    #[expect(
        clippy::disallowed_methods,
        reason = "the experimental driver's fixed named pipe is never a request-selected filesystem path"
    )]
    fn new() -> Self {
        Self::with_connector(|| OpenOptions::new().write(true).open(PIPE))
    }

    /// Build the host over caller-supplied native streams; the default factory opens the driver's pipe.
    fn with_connector<F>(connector: F) -> Self
    where
        F: Fn() -> std::io::Result<File> + Send + Sync + 'static,
    {
        PipeHost {
            connect_stream: Arc::new(connector),
            pipe: Mutex::new(None),
            claimed: Mutex::new(HashSet::new()),
        }
    }

    fn connect(&self) -> bool {
        let Ok(file) = (self.connect_stream)() else {
            if !NO_DRIVER_NOTICE.swap(true, Ordering::Relaxed) {
                debug!(target: "input", "No virtual USB driver on {PIPE}; USB redirection is unavailable");
            }
            return false;
        };
        *self.pipe.lock().unwrap() = Some(file);
        true
    }
}

impl UsbHost for PipeHost {
    fn list(&self) -> Vec<UsbDevice> {
        self.claimed
            .lock()
            .unwrap()
            .iter()
            .map(|id| UsbDevice {
                id: id.clone(),
                vendor: 0,
                product: 0,
                description: format!("virtual device {id}"),
            })
            .collect()
    }

    fn claim(&self, id: &str) -> bool {
        self.claimed.lock().unwrap().insert(id.to_string())
    }

    fn release(&self, id: &str) -> bool {
        self.claimed.lock().unwrap().remove(id)
    }

    fn submit(&self, id: &str, endpoint: u8, data: &[u8]) -> Result<Vec<u8>, String> {
        if !self.claimed.lock().unwrap().contains(id) {
            return Err("device is not claimed".to_string());
        }
        if id.len() > MAX_ID || data.len() > MAX_PAYLOAD {
            return Err("frame exceeds the driver's bound".to_string());
        }
        let mut frame = Vec::with_capacity(1 + 1 + 2 + id.len() + data.len());
        frame.push(id.len() as u8);
        frame.push(endpoint);
        frame.extend_from_slice(&(data.len() as u16).to_le_bytes());
        frame.extend_from_slice(id.as_bytes());
        frame.extend_from_slice(data);

        let write = {
            let mut guard = self.pipe.lock().unwrap();
            match guard.as_mut() {
                Some(file) => file.write_all(&frame),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "no virtual USB driver",
                )),
            }
        };
        if write.is_err() {
            *self.pipe.lock().unwrap() = None;
            let _ = self.connect();
            return Err("USB driver write failed; the transfer was not acknowledged".to_string());
        }
        Err("the experimental VHF pipe returned no USB transfer response".to_string())
    }

    fn cancel(&self, _id: &str, _endpoint: u8) -> bool {
        false
    }
}

/// Install the USB host where the driver is running; otherwise the verbs report no host.
pub(crate) fn install_usb_host() {
    if !crate::settings::settings().vnc_url().is_empty() {
        return;
    }
    let host = PipeHost::new();
    if host.connect() {
        super::usb::install(Arc::new(host));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_submit_refuses_an_unclaimed_device() {
        let host = PipeHost::new();
        let err = host.submit("bus-1", 1, &[1, 2, 3]).unwrap_err();
        assert_eq!(err, "device is not claimed");
        assert!(host.claim("bus-1"));
        assert_eq!(host.list().len(), 1);
        assert!(host.release("bus-1"));
        assert!(host.list().is_empty());
    }

    #[test]
    fn a_pipe_write_without_a_response_is_not_a_completed_transfer() {
        let work = crate::http::testing::tempfile_dir("usb-no-response");
        std::fs::create_dir_all(&work).unwrap();
        let output = work.join("reports.dat");
        let host = PipeHost::with_connector({
            let output = output.clone();
            move || File::create(&output)
        });
        assert!(host.connect());
        assert!(host.claim("bus-1"));
        assert_eq!(
            host.submit("bus-1", 1, &[1, 2, 3]).unwrap_err(),
            "the experimental VHF pipe returned no USB transfer response"
        );
        assert_eq!(std::fs::metadata(&output).unwrap().len(), 12);
        drop(host);
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn an_unsent_frame_is_not_acknowledged_after_reconnecting() {
        let work = crate::http::testing::tempfile_dir("usb-write-failure");
        std::fs::create_dir_all(&work).unwrap();
        let input = work.join("readonly.dat");
        let reconnect = work.join("reconnect.dat");
        std::fs::write(&input, b"unwritable through this handle").unwrap();
        let backends = Arc::new(Mutex::new(vec![
            File::open(input).unwrap(),
            File::create(&reconnect).unwrap(),
        ]));
        let host = PipeHost::with_connector({
            let backends = backends.clone();
            move || Ok(backends.lock().unwrap().remove(0))
        });
        assert!(host.connect());
        assert!(host.claim("bus-1"));
        assert_eq!(
            host.submit("bus-1", 1, &[1, 2, 3]).unwrap_err(),
            "USB driver write failed; the transfer was not acknowledged"
        );
        assert!(backends.lock().unwrap().is_empty());
        assert_eq!(std::fs::metadata(&reconnect).unwrap().len(), 0);
        drop(host);
        let _ = std::fs::remove_dir_all(&work);
    }
}
