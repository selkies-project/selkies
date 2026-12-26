//! Virtual camera: the browser's webcam, delivered to applications as a V4L2 capture device.
//!
//! The client encodes its camera (H.264/VP8/… over the WebRTC media track or WebCodecs over the
//! WebSocket, MJPEG as the last-resort canvas path) and Selkies hands each encoded frame to
//! [`VirtualCamera::push`], which returns at once. A worker thread decodes, fits the picture into the
//! device's fixed raw format, and publishes it to every sink at once:
//!
//! - the shared-memory ring served over a Unix socket to the Selkies V4L2 interposer
//!   (`LD_PRELOAD`, no privileges, no kernel module), see [`ring`] and [`server`];
//! - a v4l2loopback output device where one is configured or found, see [`v4l2out`] — the kernel
//!   path for hosts and privileged containers, as `/dev/uinput` is for gamepads;
//! - a PipeWire `Video/Source` node where a daemon is reachable, see [`pipewire`] — for
//!   PipeWire-native consumers and the `pipewire-v4l2` wrapper.
//!
//! Elsewhere than on Linux the camera itself is the caller's, who hands in a `CameraSink`.
//!
//! Nothing on the hot path copies more than the encoded bytes into a pooled buffer, and no
//! worker thread ever calls back into the consumer.

mod camera;
pub mod convert;
pub mod decode;
#[cfg(target_os = "linux")]
pub mod pipewire;
pub mod ring;
#[cfg(target_os = "linux")]
pub mod server;
#[cfg(target_os = "linux")]
mod sinks;
#[cfg(not(target_os = "linux"))]
#[path = "outside_sink.rs"]
mod sinks;
#[cfg(target_os = "linux")]
pub mod v4l2out;

pub use camera::{CameraRunning, CameraStats, VirtualCamera, VirtualCameraSettings};
#[cfg(not(target_os = "linux"))]
pub use sinks::CameraSink;
