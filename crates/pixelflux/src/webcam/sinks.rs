//! The camera's consumers behind one interface, which the decoder thread in [`super`] drives
//! without naming any of them.
//!
//! A camera serves three: the shared-memory ring over the control socket the Selkies V4L2
//! interposer reads, a v4l2loopback kernel device, and a PipeWire `Video/Source` node. The
//! control socket is the piece the camera reports on and holds past the decoder thread's
//! lifetime ([`Shared`]); the kernel and PipeWire sinks belong to that thread, which retires
//! them on failure ([`Sinks`]).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use super::camera::Stats;
use super::pipewire::PipeWireSink;
use super::ring::Ring;
use super::server::Server;
use super::v4l2out::V4l2Output;

/// The control socket, held by both the decoder thread and the camera object: the
/// clients it serves and the path it binds are what the camera reports.
pub(super) struct Shared {
    server: Arc<Server>,
}

impl Shared {
    /// Interposer clients that completed the handshake.
    pub(super) fn clients(&self) -> usize {
        self.server.client_count()
    }

    /// The control socket's path.
    pub(super) fn socket_path(&self) -> &str {
        self.server.path()
    }
}

/// The sinks the decoder thread publishes through.
pub(super) struct Sinks {
    server: Arc<Server>,
    v4l2out: Option<V4l2Output>,
    pipewire: Option<PipeWireSink>,
    device_path: Arc<Mutex<String>>,
}

impl Sinks {
    /// Bind the control socket for the ring's consumers, open the kernel device the
    /// setting names ("" or a false value none, "auto" the first loopback device, else
    /// that path), and connect the PipeWire node when asked. Each sink degrades to
    /// absent with a line on its own failure; the socket failing the camera fails.
    pub(super) fn start(
        socket_path: &str,
        ring: &Ring,
        device_setting: &str,
        want_pipewire: bool,
        pipewire_node_name: &str,
    ) -> Result<(Shared, Self), String> {
        let server = Arc::new(
            Server::bind(socket_path, ring.config_bytes(), ring.fd())
                .map_err(|e| format!("bind({}) failed: {}", socket_path, e))?,
        );
        let v4l2out = match device_setting {
            "" | "false" | "no" | "off" | "none" => None,
            "auto" | "true" | "yes" | "on" => V4l2Output::find_loopback_device().and_then(|p| {
                match V4l2Output::open(&p, ring.format()) {
                    Ok(o) => Some(o),
                    Err(e) => {
                        eprintln!("[webcam] {}; kernel device sink disabled", e);
                        None
                    }
                }
            }),
            path => match V4l2Output::open(path, ring.format()) {
                Ok(o) => Some(o),
                Err(e) => {
                    eprintln!("[webcam] {}; kernel device sink disabled", e);
                    None
                }
            },
        };
        let pipewire = if want_pipewire {
            match PipeWireSink::connect(pipewire_node_name, "Selkies Virtual Camera", ring.format())
            {
                Ok(sink) => Some(sink),
                Err(e) => {
                    eprintln!("[webcam] PipeWire sink unavailable: {}", e);
                    None
                }
            }
        } else {
            None
        };
        let device_path = Arc::new(Mutex::new(
            v4l2out
                .as_ref()
                .map(|o| o.path().to_string())
                .unwrap_or_default(),
        ));
        let shared = Shared {
            server: server.clone(),
        };
        Ok((
            shared,
            Sinks {
                server,
                v4l2out,
                pipewire,
                device_path,
            },
        ))
    }

    /// Seed a loopback device that announces capture only when a producer has written.
    pub(super) fn write_initial_frame(&mut self, frame: &[u8]) {
        if let Some(out) = self.v4l2out.as_mut() {
            out.write_frame(frame);
        }
    }

    /// After a publish: wake the socket clients and mirror the frame into the kernel
    /// device and the PipeWire node where those sinks are up, retiring a sink that
    /// failed.
    pub(super) fn fan_out(&mut self, ring: &Ring, ts: u64, stats: &Stats) {
        self.server.ring_doorbell();
        if let Some(frame) = ring.latest_frame() {
            if let Some(out) = self.v4l2out.as_mut() {
                out.write_frame(frame);
                if out.is_failed() {
                    self.device_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    self.v4l2out = None;
                }
            }
            if let Some(pw) = self.pipewire.as_mut() {
                pw.publish(frame, ts);
                stats
                    .pipewire_streaming
                    .store(pw.is_streaming(), Ordering::Relaxed);
                if pw.is_failed() {
                    eprintln!("[webcam] PipeWire node stopped; PipeWire sink disabled");
                    self.pipewire = None;
                    stats.pipewire_streaming.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    /// Whether anything may be reading the camera: an interposer client, a linked
    /// PipeWire consumer, or a kernel device, whose openers only a walk of `/proc`
    /// finds, so its write is kept.
    pub(super) fn has_reader(&self) -> bool {
        self.server.client_count() > 0
            || self.v4l2out.is_some()
            || self
                .pipewire
                .as_ref()
                .is_some_and(PipeWireSink::is_streaming)
    }

    /// The kernel device path, shared with the caller that reports it.
    pub(super) fn device_path(&self) -> Arc<Mutex<String>> {
        self.device_path.clone()
    }

    /// Whether a PipeWire node is connected.
    pub(super) fn pipewire_active(&self) -> bool {
        self.pipewire.is_some()
    }
}
