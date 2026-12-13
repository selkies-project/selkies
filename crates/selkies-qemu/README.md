# selkies-qemu

`selkies-qemu` is a standalone session client that connects a running QEMU
`org.qemu.Display1` peer to the running Selkies Wayland compositor. It is an
ordinary Wayland application: it does not start or supervise QEMU, the Selkies
server, or a compositor.

The crate is licensed under MPL-2.0. Every Rust source file carries the
`SPDX-License-Identifier: MPL-2.0` marker as well as the workspace license
header.

## Display and input

- `org.qemu.Display1.VM` discovers the VM name, UUID, and console IDs.
- `Console_0` is required; `Console_1` is attached when requested and present.
  Each console gets a fullscreen xdg-toplevel on the corresponding Wayland
  output.
- `Listener.Unix.Map.ScanoutMap` passes a validated descriptor directly to
  `wl_shm`. A two-slot, most-recently-used buffer cache reuses one pool and two
  buffers across QEMU's alternating backing slots, without per-frame `mmap` or
  pool creation.
- `Listener.Unix.ScanoutDMABUF2` imports one to four planes through
  `zwp_linux_dmabuf_v1`. `wp_viewporter` handles a cropped scanout without a
  CPU copy. Legacy `ScanoutDMABUF` and `UpdateDMABUF` are also accepted.
- Inline `Scanout` and `Update` are the fallback. Native XRGB/ARGB data is
  copied row-wise; BGR and RGB variants are converted into native Wayland
  layouts. Inline and cursor allocations are reused when their geometry stays
  unchanged.
- `CursorDefine` supplies a premultiplied hardware cursor surface, and
  `MouseSet` controls its visibility. `Disable` detaches the affected output.
- `wl_seat` supplies raw evdev keyboard codes, absolute pointer positions,
  buttons, and wheel input. `zwp_relative_pointer_v1` supplies unaccelerated
  relative motion. The bridge maps these to QEMU keyboard and mouse methods.
- `xdg_toplevel` configure sizes become `Console.SetUIInfo`. The second console
  is placed immediately to the right of the primary console.

The display queue is bounded and coalesces stale scanouts without reordering
cursor or disable transitions. The steady-state Wayland loop uses an unbiased
`tokio::select!`, so input and frames cannot monopolize one another.

## Audio

With QEMU configured for `-audiodev dbus`, the client registers both
`AudioOutListener` and, when `--microphone` is selected, `AudioInListener`.

Playback accepts the PCM layouts QEMU advertises through `Init`, aligns writes
to complete frames, and uses an eight-chunk drop-oldest queue so a slow sink
cannot back up QEMU's audio timer. `AudioInListener.Read` is synchronous and
non-blocking: an underrun returns an empty byte array immediately.

`--audio-mode` selects:

- `pulse` (default): playback through `pacat` and optional capture through
  `parec`, both found on `PATH`. Format changes restart the utility with the
  negotiated layout. The sound server itself is never started by this crate.
- `stdout`: raw negotiated PCM bytes on standard output. This is not a WAV
  stream; redirect it only where raw PCM is expected.
- `null`: consume playback without producing sound. Capture remains available
  to the D-Bus peer when a microphone ring is supplied.
- `off`: do not register audio listeners.

`--audio-sink`, `--audio-source`, and `--pulse-server` customize PulseAudio
without embedding any deployment address. `SIGINT` and `SIGTERM` stop all tasks
and audio helpers.

## Running

Start QEMU with a peer-to-peer D-Bus display and the D-Bus audio backend. For
example, adjust the device model and socket for the local VM:

```sh
export QEMU_DBUS_ADDR="unix:path=/run/user/$UID/qemu-display.sock"
qemu-system-x86_64 \
  -display "dbus,addr=$QEMU_DBUS_ADDR,p2p=on" \
  -audiodev dbus,id=guest-audio \
  -device intel-hda \
  -device hda-duplex,audiodev=guest-audio
```

In the Selkies session, as the same user that owns the compositor socket:

```sh
export XDG_RUNTIME_DIR="/run/user/$UID"
export WAYLAND_DISPLAY=wayland-0
cargo run -p selkies-qemu -- --consoles 2
```

Run `selkies-qemu --help` for every option. `QEMU_DBUS_ADDR` or `--dbus-addr`
is required. `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `QEMU_CONSOLES`,
`QEMU_AUDIO_MODE`, `QEMU_AUDIO_SINK`, `QEMU_AUDIO_SOURCE`, `QEMU_MICROPHONE`,
`PULSE_SERVER`, and `LOG_LEVEL` provide environment equivalents.

## D-Bus authentication and user IDs

The control connection is `zbus` 6 with `default-features = false`, the
workspace's `default-rt`, and the `tokio`, `p2p`, `proxy`, and `service`
features. It explicitly uses `EXTERNAL` authentication and D-Bus Unix file
descriptor passing. Listener sockets are connected, authenticated socket pairs;
there is no `dbus-daemon` and no custom D-Bus wire codec.

Running the bridge as QEMU's user makes `EXTERNAL` work out of the box: the
kernel reports the same UID at both ends. `zbus` also supports `ANONYMOUS`, but
QEMU's Linux server does not enable anonymous authentication, so it is not a
portable fallback.

A Docker Compose sidecar running the bridge under a different UID can fail
`EXTERNAL` even when the socket and its mount namespace are shared. Such a
deployment may optionally need `DBUS_COOKIE_SHA1` and a shared GLib keyring.
That would be a deliberate second authentication implementation, not something
silently enabled here. The initial PR documents this boundary for maintainer
feedback rather than adding a second wire codec.

## Tests

No QEMU binary, VM, compositor, PulseAudio server, or `dbus-daemon` is needed:

```sh
cargo fmt --check
cargo clippy -p selkies-qemu --all-targets -- -D warnings
cargo test -p selkies-qemu
```

Unit tests cover configuration, key maps, geometry, pixel conversion, PCM
alignment and queueing, and stale-frame coalescing. The integration test serves
a real `zbus` P2P `org.qemu.Display1` stand-in over a temporary Unix socket. It
round-trips listener registration, shared descriptors, inline and DMA-BUF
scanouts, damage, cursor events, keyboard, absolute and relative pointer input,
buttons, resize, playback PCM, and non-blocking microphone reads.
