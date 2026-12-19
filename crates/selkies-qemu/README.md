# selkies-qemu

`selkies-qemu` is a standalone session client that connects a running QEMU
`org.qemu.Display1` VM to the running Selkies Wayland compositor. It is an
ordinary Wayland application: it does not start or supervise QEMU, the Selkies
server, or a compositor, and it leaves the container desktop stack untouched.

The crate is licensed under MPL-2.0. Every Rust source file carries the
`SPDX-License-Identifier: MPL-2.0` marker as well as the workspace license
header.

## Display, scaling, input, and clipboard

- **Graphic console discovery:** `org.qemu.Display1.VM` discovers the VM
  identity and console list, filtering for `Type == "Graphic"` consoles
  (skipping serial and monitor text consoles). Each attached graphic console
  (up to 2) gets a fullscreen opaque xdg-toplevel on its corresponding Wayland
  output, with an explicit `wl_region` opaque region so Selkies' compositor can
  direct-scanout `ARGB8888`/`ABGR8888` DMA-BUFs and `wl_shm` buffers without
  compositing.
- **Zero-copy scanouts:**
  - `Listener.Unix.Map.ScanoutMap` passes a validated descriptor directly to
    `wl_shm`. A two-slot, most-recently-used buffer cache reuses one pool and
    two buffers across QEMU's alternating backing slots, without per-frame
    `mmap` or pool creation.
  - `Listener.Unix.ScanoutDMABUF2` imports one to four planes through
    `zwp_linux_dmabuf_v1`, using `wp_viewporter` for cropped scanouts without a
    CPU copy. Legacy `ScanoutDMABUF` and `UpdateDMABUF` are also accepted.
  - Inline `Scanout` and `Update` use a double-buffered `wl_shm` swapchain keyed
    by `wl_buffer.release`, preventing tearing against asynchronous encoders.
- **Aspect-preserving framing & mode switches:** Whenever the guest framebuffer
  matches the Wayland output size, `selkies-qemu` attaches directly to the
  toplevel surface for zero-copy direct scanout. Whenever the guest resolution
  differs (BIOS/UEFI `640x480`, bootloaders, or guests that ignore EDID hotplug
  resize), `selkies-qemu` automatically centers and aspect-fits the guest on a
  black fullscreen backdrop via `wl_subcompositor` + `wp_viewporter`, keeping
  pointer and touch coordinates aligned instead of pinning the guest to the top
  left. On `Listener.Disable` (such as a Linux VGA-to-KMS handover), the
  toplevel cleanly re-acknowledges a fresh configure before remapping.
- **Cursor and input:**
  - `CursorDefine` supplies a premultiplied hardware cursor surface, and
    `MouseSet` controls its visibility.
  - `wl_seat` supplies raw evdev keyboard codes (translated to QEMU `qnum`
    scancodes with bit 7 set for extended keys), absolute pointer positions,
    buttons, high-resolution wheel detents (press and release), and multi-touch
    (`org.qemu.Display1.MultiTouch`). `zwp_relative_pointer_v1` supplies
    unaccelerated relative motion. Live `Mouse.IsAbsolute` transitions are
    tracked via `PropertiesChanged`, and absolute pointer motion synthesizes
    relative deltas while the guest is in relative mode (such as BIOS or GRUB).
  - `xdg_toplevel` configure sizes (scaled by `wl_output` scale) become
    `Console.SetUIInfo`, with the second console placed immediately to the right
    of the primary console.
- **Clipboard:** `org.qemu.Display1.Clipboard` bridges UTF-8 plain text
  bidirectionally with Wayland's `ext_data_control_v1`. Guest clipboard sync
  requires both QEMU's `-chardev qemu-vdagent,id=vdagent0,name=vdagent,clipboard=on`
  device and `spice-vdagent` running inside the guest OS.

## Audio and microphone

QEMU's standard D-Bus audio interface (`-audiodev dbus`) streams PCM directly
over the same `org.qemu.Display1` connection without extra network sockets:

```sh
-audiodev dbus,id=guest-audio \
-display dbus,p2p=yes,gl=on,audiodev=guest-audio \
-device intel-hda -device hda-duplex,audiodev=guest-audio
```

`selkies-qemu` registers `AudioOutListener` (guest playback) and, when
`--microphone` is passed in `pulse` mode, `AudioInListener` (guest capture).
If QEMU was started without `-audiodev dbus`, `selkies-qemu` logs a warning and
continues with display and input.

`--audio-mode` selects:

- `pulse` (default): lazy-starting, self-healing playback through `pacat` and
  optional capture through `parec`, both found on `PATH`. Guest mute and volume
  controls are applied in-stream, and format changes or PulseAudio restarts
  respawn the helper cleanly. The sound server itself is never started by this
  crate.
- `stdout`: raw negotiated PCM bytes on standard output (not WAV).
- `null`: consume playback without producing sound.
- `off`: do not register audio listeners.

### Wiring audio into Selkies

Selkies captures audio from a PulseAudio or PipeWire-Pulse null sink named
`output` (default `--audio-device-name output.monitor`) and optionally creates
`output.SelkiesVirtualMic` for browser microphone uplink.

1. Run a session PulseAudio daemon (`pulseaudio --start --exit-idle-time=-1`)
   or headless PipeWire stack (`pipewire`, `wireplumber`, and `pipewire-pulse`
   sharing an isolated `XDG_RUNTIME_DIR`).
2. Create the `output` null sink if Selkies has not created it yet:
   ```sh
   pactl load-module module-null-sink sink_name=output rate=48000 channels=2
   ```
3. Point both `selkies` and `selkies-qemu` at the same `PULSE_SERVER` and pass
   `--audio-sink output` to `selkies-qemu` (plus `--microphone --audio-source output.SelkiesVirtualMic`
   if microphone forwarding is enabled).

## Pruning container-only Selkies UI (`--print-selkies-env`)

Selkies' dashboard is designed for container desktops and includes features
that cannot reach inside a VM (host `/dev/uinput` gamepads, host V4L2 webcam,
host filesystem transfer, `proot-apps`, container CUPS printing, host DPI/CSS
scaling, and window-manager color schemes).

`selkies-qemu --print-selkies-env` generates a ready-to-use `SELKIES_*`
environment profile that disables and hides every non-functional menu section
without modifying the core Selkies server or web dashboard:

- **Live capability probe** (when `--qmp`, `--dbus-addr`, or `--p2p` is given):
  probes QEMU's `org.qemu.Display1` tree (and `query-chardev` over QMP) plus
  `pactl info`:
  - Enables `SELKIES_SECOND_SCREEN` only when at least 2 graphic consoles are
    attached.
  - Enables `SELKIES_AUDIO_ENABLED` and audio sidebar controls only when QEMU
    exposes `/org/qemu/Display1/Audio`, `--audio-mode pulse` is selected, and a
    PulseAudio/PipeWire-Pulse server answers `pactl info`.
  - Enables `SELKIES_MICROPHONE_ENABLED` only when audio is active and
    `--microphone` is requested.
  - Hides clipboard automatically when `--no-clipboard` is passed, when QEMU
    lacks `/org/qemu/Display1/Clipboard`, or when QMP `query-chardev` shows no
    `qemu-vdagent` device. Always locks `SELKIES_ENABLE_BINARY_CLIPBOARD=false|locked`
    because `selkies-qemu` currently bridges UTF-8 text only.
- **Static profile mode** (no transport flags): emits the same pruned profile
  from CLI flags alone (`--consoles`, `--audio-mode`, `--microphone`,
  `--no-clipboard`, `--fixed-resolution`).
- **Fixed-resolution guests** (`--fixed-resolution WxH`): emits
  `SELKIES_MANUAL_RESOLUTION=true|locked`, `SELKIES_MANUAL_WIDTH=W`, and
  `SELKIES_MANUAL_HEIGHT=H`. This hides non-functional resolution pickers,
  keeps zero-copy direct scanout active at the guest's native resolution, and
  makes the dashboard's **Scale Locally** toggle center or fit cleanly in the
  browser viewport.

Use `--env-format shell` (default, `export KEY='VALUE'` for `eval`) or
`--env-format dotenv` (`KEY=VALUE` for systemd `EnvironmentFile` / Docker
`--env-file`).

## Running

### Mode 1: Standalone QEMU without a `dbus-daemon` (`--qmp`)

Start QEMU with `-display dbus,p2p=yes`, QMP, audio, and optional `qemu-vdagent`
clipboard:

```sh
qemu-system-x86_64 \
  -enable-kvm -machine q35 -m 4G -smp 4 \
  -device virtio-vga-gl \
  -audiodev dbus,id=guest-audio \
  -display dbus,p2p=yes,gl=on,audiodev=guest-audio \
  -qmp unix:/run/user/$UID/qemu-qmp.sock,server=on,wait=off \
  -device intel-hda -device hda-duplex,audiodev=guest-audio \
  -device qemu-xhci -device usb-tablet -device usb-kbd \
  -device virtio-serial-pci \
  -chardev qemu-vdagent,id=vdagent0,name=vdagent,clipboard=on \
  -device virtserialport,chardev=vdagent0,name=com.redhat.spice.0
```

Probe QEMU for the tailored Selkies environment, launch `selkies --wayland`, and
attach `selkies-qemu`:

```sh
eval "$(selkies-qemu --print-selkies-env --qmp /run/user/$UID/qemu-qmp.sock --wait)"
selkies --wayland &
selkies-qemu --qmp /run/user/$UID/qemu-qmp.sock --wait --audio-sink output
```

For a guest that does not auto-resize on EDID hotplug (for example, a live ISO
or installer running at `1920x1080`), add `--fixed-resolution 1920x1080` to the
`--print-selkies-env` call (and `--no-clipboard` if the guest does not run
`spice-vdagent`).

### Mode 2: libvirt or a `dbus-daemon` message bus (`--dbus-addr`)

With libvirt `<graphics type='dbus'/>` (which runs a private per-VM
`dbus-daemon`) or standalone QEMU `-display dbus,addr=unix:path=...`:

```sh
eval "$(selkies-qemu --print-selkies-env --dbus-addr unix:path=/run/libvirt/qemu/dbus/my-vm-dbus.sock)"
selkies --wayland &
selkies-qemu --dbus-addr "unix:path=/run/libvirt/qemu/dbus/my-vm-dbus.sock" --audio-sink output
```

Use `--dbus-dest NAME` if QEMU owns a bus name other than `org.qemu`, `--p2p`
for a direct P2P listener address, or `--dbus-fd N` when a launcher (such as
`virDomainOpenGraphicsFD`) passes an already-connected socket descriptor.

Run `selkies-qemu --help` for every option and environment variable.

## Tests

VM-free unit and mock-peer tests require no QEMU binary, VM, compositor,
PulseAudio server, or `dbus-daemon`:

```sh
cargo fmt --check
cargo clippy -p selkies-qemu --all-targets -- -D warnings
cargo test -p selkies-qemu
```

On a Linux host with `qemu-system-x86_64` and `dbus-daemon` installed, run the
live QEMU integration tests as well:

```sh
cargo test -p selkies-qemu --test live_qemu -- --ignored
```
