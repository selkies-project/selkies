# selkies-qemu

`selkies-qemu` is the QEMU `org.qemu.Display1` D-Bus display, input, clipboard,
audio, and webcam client library integrated directly into the `selkies` binary as
`selkies qemu`.

- **Integrated single-command mode (default):** `selkies qemu` probes the
  target QEMU VM, applies a pruned QEMU-tailored `SELKIES_*` server profile
  (without overriding explicit user flags or environment variables), starts
  Selkies' embedded Wayland streaming server, and runs the QEMU D-Bus ↔ Wayland
  bridge in the same process with unified signal shutdown.
- **External compositor attach mode (`--attach` / `--wayland-display`):**
  attaches only the QEMU bridge to an already-running Wayland compositor
  without starting a streaming server.
- **Profile generator (`--print-selkies-env`):** probes QEMU (or uses static
  flags) and prints the tailored `SELKIES_*` environment variables for scripts
  and container orchestration.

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
    of the primary console. The size in millimetres goes along, from the DPI of
    the page, so that a guest on a HiDPI client scales its own desktop; an
    attached bridge takes it from the compositor's output. QEMU 11.2 also takes
    the page's frame rate as the monitor's refresh rate.
  - With two consoles the guest needs [its agent](#guest-agent): a position
    then names its screen. A plain `usb-tablet` knows none, and the guest
    stretches it over both, so the pointer is off on either.
  - The guest gets keys, not characters, so it needs the keyboard layout of the
    browser's machine, as with a monitor and keyboard of its own. The profile
    sets `SELKIES_PHYSICAL_KEYS`: a character without a key on that layout is
    typed with a dead key (ê). It also takes the keyboard as keys only
    (`SELKIES_KEYBOARD_KEYS_ONLY`), so the browser's input method stays out of
    the way: the keys reach the guest's own, which composes. Hangul that
    arrives composed all the same, from a phone's keyboard for one, is typed
    with the keys it is made of, and other composed text is left out.
  - The Hangul, Hanja, and media keys need `-device virtio-keyboard-pci`:
    QEMU's `usb-kbd` has none of them, and its PS/2 keyboard has no Hangul.
- **Clipboard:** goes through [the guest's agent](#guest-agent), both ways, to
  and from Wayland's `ext_data_control_v1`.

## Guest agent

A guest with the SPICE agent (`spice-vdagent` on Linux, the SPICE guest tools
on Windows) shares its clipboard, takes files, and knows which of two screens
the pointer is on. The agent's port, `com.redhat.spice.0`, needs a character
device in QEMU, of one of two types:

| | `dbus`: the bridge speaks to the agent | `qemu-vdagent`: QEMU does |
| --- | --- | --- |
| Text | yes, line ends as the guest wants them | yes |
| Pictures (PNG, BMP, TIFF, JPEG) | yes | no |
| Files uploaded in the page | yes | no |
| Pointer on two screens | yes | yes |
| Size of a Linux desktop that does not follow the page's | yes | no |

```sh
-device virtio-serial-pci \
-chardev dbus,id=vdagent,name=com.redhat.spice.0 \
-device virtserialport,chardev=vdagent,name=com.redhat.spice.0
```

The bridge finds the device by its name and takes the agent's stream over the
D-Bus connection it already has, so there is no socket to protect: whoever may
connect to QEMU's display may speak to the agent, and nobody else. With libvirt
it is the `<channel type='dbus'>` of [Mode 2](#mode-2-libvirt-or-a-dbus-daemon-message-bus---dbus-addr).

Where no agent comes within two minutes of the first key or click in the guest,
the page and the native client say so at the next copy, and an upload is refused
with the same words. An agent also comes only once somebody has signed in.

- **Clipboard:** a copy goes as text, else as one picture, of up to 64 MiB.
  `SELKIES_ENABLE_CLIPBOARD` and `SELKIES_ENABLE_BINARY_CLIPBOARD` decide what
  crosses between the page and the guest, and `--no-clipboard` turns it off.
  The guest can read what the page sends it at any time, without a paste, so
  for one that is not trusted set `SELKIES_ENABLE_CLIPBOARD=out`: it is sent
  nothing then, and what is copied in it still reaches the page.
  In KDE's Wayland session what is copied in a Wayland program reaches the page
  only once the window of an X11 program is active, as the agent is one and KWin
  tells it no sooner. In Plasma's X11 session (the package `kwin-x11` on Debian)
  and in GNOME it does at once, and a paste into the guest works in all of them.
- **Files:** what is uploaded in the page, or dropped on it, goes to the guest's
  download folder; on Linux a dropped folder arrives as one. The page reports
  an upload as done once the guest has it, however long that takes, and says
  why where the guest does not take it. It gives up on a guest that takes
  nothing in for five minutes. On its way it is in a private folder under
  `~/.local/state/selkies/vm-uploads`, which needs room for the largest file.
  With `SELKIES_FILE_MANAGER_PATH` it is in that folder, and is kept there.
  `SELKIES_FILE_TRANSFERS=none` turns uploads off. The agent cannot send a file
  to the page: files copied in the guest do not cross, and as neither agent
  tells of them, the page cannot say so. A server in a process of its own
  (`--attach`) has no uploads to the guest.
- **Pointer:** with `--consoles 2` it goes through the agent. Before anyone logs
  in, and with one screen, it stays with `usb-tablet`.
- **Size:** most desktops take the page's size as they take a new monitor's. For
  one that does not, such as XFCE on X11, the agent of a Linux guest sets it,
  with the width cut down to a multiple of 8: ten seconds after the first change,
  as the guest may still take it by itself, and a second after each one from then
  on. The agent cannot do so in a Wayland session, and it deletes the
  `~/.config/monitors.xml` of a guest it does this for.

On Windows, install `virtio-win-guest-tools.exe` from the virtio-win project: it
has the SPICE agent and the drivers for the agent's port and the display.

- Uploads land on the desktop of whoever is signed in, or in their download
  folder, as the agent's version has it, a folder's files side by side. A name
  too long for the agent, which takes 259 characters with the folder it is in,
  is cut before its extension.
- Windows takes the page's size when the display driver starts. To follow a
  later resize it needs `vgpusrv.exe` and `viogpuap.exe` from `viogpudo` on the
  driver ISO, in one folder, and `vgpusrv.exe -i` run there as an administrator.

On macOS nothing has to be installed, and there is no agent, so no clipboard and
no uploads. From a browser on a Mac, `SELKIES_MAC_CMD_AS_CTRL=false` leaves the
Command key what it is.

With `qemu-vdagent` (`-chardev qemu-vdagent,id=vdagent0,name=vdagent,clipboard=on`),
the profile's `SELKIES_CLIPBOARD_CRLF` keeps the CRLF line ends of text copied
on Windows, which a Windows guest needs; for a Linux guest set it to `false`.
QEMU does not report a copy without text, an image, though it counts it: after
several in a row, the next few host copies do not reach the guest.

## Audio and microphone

QEMU's standard D-Bus audio interface (`-audiodev dbus`) streams PCM directly
over the same `org.qemu.Display1` connection without extra network sockets:

```sh
-audiodev dbus,id=guest-audio \
-display dbus,p2p=yes,audiodev=guest-audio \
-device intel-hda -device hda-duplex,audiodev=guest-audio
```

`selkies-qemu` registers `AudioOutListener` (guest playback) and, when
`--microphone` is passed in `pulse` mode, `AudioInListener` (guest capture).
If QEMU was started without `-audiodev dbus`, `selkies-qemu` logs a warning and
continues with display and input.

`--audio-mode` selects:

- `pulse` (default): lazy-starting, self-healing playback and optional capture
  through `pacat`, found on `PATH`, the latter only while the guest records.
  Guest mute and volume controls are applied in-stream, and format changes or
  PulseAudio restarts respawn the helper cleanly.
- `stdout`: raw negotiated PCM bytes on standard output (not WAV).
- `null`: consume playback without producing sound.
- `off`: do not register audio listeners.

### Wiring audio into Selkies

Where no sound server answers on the host, `selkies qemu` runs one of its own,
as `selkies session` does, and ends it with itself: the guest's sound reaches
the browser with nothing to set up. The release's packages and bundle bring all
it takes. A build of your own takes PulseAudio and its tools from the host: on
Debian and Ubuntu, `sudo apt-get install pulseaudio pulseaudio-utils`.

It starts none where one answers, as on a desktop, or where `--audio-sink`,
`--audio-source`, `--pulse-server`, or `PULSE_SERVER` names what to use, nor
with `--attach`. Selkies captures the sink `output` there (`--audio-device-name
output.monitor`), which it creates and makes the default as the first browser
connects. `--audio-sink output` keeps the guest's sound off the host's speakers
until then.

With `--microphone` the guest records the browser's microphone, once it is
turned on in the side menu. With `--microphone-on-start=demand` the browser is
asked for it when a program in the guest starts to record. Until then, and
without one, the guest records silence. The host's own microphone never reaches
the guest unless `--audio-source` names it; with `--attach` the default is the
sound server's default source, so name `SelkiesVirtualMic` there.

## Webcam

The browser's camera becomes a USB camera of the guest, which needs nothing but
the USB Video Class driver of its operating system (checked with Linux). It
takes a `usb-redir` device whose D-Bus character device has this name:

```sh
-device qemu-xhci \
-chardev dbus,id=webcam,name=org.qemu.usbredir.webcam \
-device usb-redir,chardev=webcam
```

QEMU needs its usbredir support, a package of its own on some distributions
(`qemu-hw-usb-redirect`). Nothing else is attached to a character device of
another name, so other USB redirection is left alone.

The camera is plugged in once Selkies has its virtual webcam: when the camera is
first turned on in the side menu, or as the first page opens with
`SELKIES_WEBCAM_ON_START=demand`, where the browser is asked for its camera only
while an application in the guest reads it. It has one size and rate, those of
`SELKIES_WEBCAM_WIDTH` and `SELKIES_WEBCAM_HEIGHT` (1280x720), and whatever the
browser sends is fitted to them. With `--attach`, the server on the other end
needs `SELKIES_WEBCAM_PIXEL_FORMAT=MJPEG`, and `--webcam-socket` where its
socket is not in `XDG_RUNTIME_DIR`.

## Pruning container-only Selkies UI (automatic & `--print-selkies-env`)

Selkies' dashboard is designed for container desktops and includes features
that cannot reach inside a VM (host `/dev/uinput` gamepads, MIDI devices, host
filesystem transfer, `proot-apps`, container CUPS printing, CSS scaling, and
window-manager color schemes), or that show the desktop of the user running the
server rather than the guest (its media players).

In default integrated mode, `selkies qemu` automatically probes QEMU and applies
this pruned profile as server defaults (any explicit CLI flag or `SELKIES_*`
environment variable still wins). You can also print the exact profile without
starting the server via `selkies qemu --print-selkies-env`:

- **Live capability probe** (when `--qmp` or `--dbus-addr` is given):
  probes QEMU's `org.qemu.Display1` tree (and `query-chardev` over QMP) plus
  `pactl info`:
  - Enables `SELKIES_SECOND_SCREEN` only when at least 2 graphic consoles are
    attached.
  - Enables `SELKIES_AUDIO_ENABLED` and audio sidebar controls only when QEMU
    exposes `/org/qemu/Display1/Audio`, `--audio-mode pulse` is selected, and a
    PulseAudio/PipeWire-Pulse server answers `pactl info`, in integrated mode
    its own where the host has none.
  - Enables `SELKIES_MICROPHONE_ENABLED` only when audio is active and
    `--microphone` is requested.
  - Sets `SELKIES_RENDER_DRI` and `SELKIES_ENCODE_DRI` to the GPU of QEMU's
    display, with `--qmp`, where that uses one.
  - Enables `SELKIES_WEBCAM_ENABLED`, as MJPEG, only when QEMU has the character
    device of the guest's [camera](#webcam).
  - Hides clipboard automatically when `--no-clipboard` is passed, or, with
    `--qmp`, when QEMU has neither device of the [guest's agent](#guest-agent). Pictures
    (`SELKIES_ENABLE_BINARY_CLIPBOARD`) are locked off without the `dbus` one.
  - Turns uploads on (`SELKIES_FILE_TRANSFERS=upload`) in integrated mode with
    the `dbus` device of the guest's agent.
  - Offers the primary display's page Ctrl+Alt+Del and the machine's reset and
    power button (`SELKIES_VM_CONTROLS`) only with `--qmp` in integrated mode.
    `--vm-controls=false` takes them away.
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

QEMU has to have the D-Bus display (`qemu-system-x86_64 -display help` lists
`dbus`), and you the use of `/dev/kvm`, which on Debian and Ubuntu the group
`kvm` has: `sudo usermod -aG kvm $USER`, and log in again.

Start QEMU with `-display dbus,p2p=yes`, QMP, audio, and the port of the
[guest's agent](#guest-agent). `guest.qcow2` is the guest's disk. To install a
system, make one (`qemu-img create -f qcow2 guest.qcow2 32G`) and add `-cdrom`
with the installer's image:

```sh
qemu-system-x86_64 \
  -enable-kvm -machine q35 -m 4G -smp 4 \
  -drive file=guest.qcow2,if=virtio \
  -device virtio-vga \
  -audiodev dbus,id=guest-audio \
  -display dbus,p2p=yes,audiodev=guest-audio \
  -qmp unix:/run/user/$UID/qemu-qmp.sock,server=on,wait=off \
  -device intel-hda -device hda-duplex,audiodev=guest-audio \
  -device qemu-xhci -device usb-tablet -device usb-kbd \
  -device virtio-serial-pci \
  -chardev dbus,id=vdagent,name=com.redhat.spice.0 \
  -device virtserialport,chardev=vdagent,name=com.redhat.spice.0
```

For a Linux guest, `-device virtio-tablet-pci` in place of `usb-tablet` is a
little quicker: Linux lets the USB one sleep after two seconds without a move,
and it takes up to 100 ms to wake. With libvirt it is
`<input type='tablet' bus='virtio'/>`.

On a host with a GPU, `-device virtio-vga-gl` with
`-display dbus,p2p=yes,gl=on,audiodev=guest-audio` gives the guest 3D graphics
and hands its pictures on without a copy. Without one, QEMU ends over `gl=on`
with `egl: no drm render node available`.

Selkies has to draw on the same GPU to show those pictures. With `--qmp` it takes
the one of QEMU's display by itself, for its encoder too, unless one of its own
settings names a GPU. A QEMU of another user has to be told its GPU for that,
with `rendernode=/dev/dri/renderD129` behind `gl=on`. With `--dbus-addr` or
`--attach` on a host with several GPUs, name it on both sides: there, and as
`SELKIES_RENDER_DRI` and `SELKIES_ENCODE_DRI` for Selkies.

Stream the VM in one command (embedded Wayland Selkies server + QEMU bridge +
automatic capability-pruned dashboard profile):

```sh
selkies qemu --qmp /run/user/$UID/qemu-qmp.sock --wait \
  --basic-auth-password=mypasswd
```

Open `http://localhost:8080` and sign in with your user name on the host and
that password. The address answers on the host alone; for browsers on other
machines add `--public --enable-https=true`. On a host whose own sound server
answers, such as a desktop, see
[Wiring audio into Selkies](#wiring-audio-into-selkies). Where the sound cannot
be played the rest works, and the log says why.

The server asks for a login by default and does not start without a password.
Pass any Selkies server flags right alongside (or after `--`), for example:

```sh
selkies qemu --qmp /run/user/$UID/qemu-qmp.sock --wait \
  --port 8080 --enable-basic-auth=false
```

For a guest that does not auto-resize on EDID hotplug (for example, a live ISO
or installer running at `1920x1080`), add `--fixed-resolution 1920x1080` (and
`--no-clipboard` if the guest does not run `spice-vdagent`).

#### Windows with Venus (experimental)

[vgpu3d](https://github.com/fastchain/vgpu3d) gives a Windows guest Vulkan
through Venus, and Direct3D 12 on top of it, while the GPU stays with the host.
It was tried with one display on Windows Server 2022; the driver itself is made
for Windows 11.

**Use it only for a guest you trust and can do without.** Its driver is
test-signed, which costs protection on both sides:

- **The guest** has to run without Secure Boot being enforced and with Windows'
  test signing on, and trusts a certificate made in it. Windows then loads
  kernel drivers that nobody has vouched for, this one and any other that an
  administrator of the guest is talked into. Removing the driver leaves test
  signing on: `bcdedit /set testsigning off` and a restart end it.
- **The host** runs what the guest sends to its GPU in its own Vulkan driver, in
  a process beside QEMU. A guest that attacks that driver attacks the host. With
  libvirt the driver's guide also turns QEMU's `seccomp_sandbox` off, for every
  machine of that host.

The [driver's guide](https://github.com/fastchain/vgpu3d#readme) prepares the
host and installs the driver. The host needs a virglrenderer with Venus and its
render server, which Debian has in a package of its own (`virgl-server`). In the
QEMU command above, replace the video device and the display with these, with the
render node of the GPU:

```sh
-device virtio-vga-gl,hostmem=4G,blob=true,venus=true \
-display dbus,p2p=yes,gl=on,rendernode=/dev/dri/renderD128,audiodev=guest-audio
```

Selkies takes the same GPU by itself (see above). With `--debug`, its log says
`DMA-BUF scanout imported` once it shows the guest's pictures from there; that
the encoder runs on a GPU does not say so. On a host with several NVIDIA cards,
`nvidia-smi --query-gpu=pci.bus_id,name --format=csv` and
`ls -l /dev/dri/by-path` tell which node is which.

To follow the page's size later on, this driver needs a `vgpusrv.exe` and
`viogpuap.exe` of its own build, installed as [above](#guest-agent): it
[refuses](https://github.com/fastchain/vgpu3d/blob/24abf2cee71fa129d88e71e4e6283c3de156db88/src/kmd3d/viogpu/viogpu3d/viogpu_adapter.cpp#L1416-L1446)
the shorter requests of those from the virtio-win ISO.

1. Check that `viogpuap.exe` runs in the session of the user who is signed in.
   The service `vgpusrv` can run without having started it there, and Windows
   then keeps the size it started with.
2. If it does not run, start it by its full path, without arguments, in a
   console of that user, and leave the console open. `q` and Enter end it.
3. Resize the browser's window, and look at the size in Windows' display
   settings. A picture that fills the page can still be the old size, scaled.

### Mode 2: libvirt or a `dbus-daemon` message bus (`--dbus-addr`)

libvirt runs a `dbus-daemon` for each VM with a `dbus` display. In the domain's
XML, under `<devices>`, with sound and the port of the
[guest's agent](#guest-agent):

```xml
<graphics type='dbus'><audio id='1'/></graphics>
<audio id='1' type='dbus'/>
<sound model='ich9'/>
<video><model type='virtio'/></video>
<input type='tablet' bus='usb'/>
<controller type='virtio-serial'/>
<channel type='dbus'>
  <source channel='com.redhat.spice.0'/>
  <target type='virtio' name='com.redhat.spice.0'/>
</channel>
```

The bus lets in root and the user QEMU runs as, whatever the socket's
permissions say. For a VM of your own (`virsh -c qemu:///session`) that is you:

```sh
selkies qemu --basic-auth-password=mypasswd --dbus-addr \
  "unix:path=$(ls $XDG_RUNTIME_DIR/libvirt/qemu/run/dbus/*-my-vm-dbus.sock)"
```

For one of the system (`qemu:///system`) it is root:

```sh
sudo sh -c 'selkies qemu --basic-auth-password=mypasswd \
  --runtime-dir /run/selkies-vm --dbus-addr \
  "unix:path=$(ls /run/libvirt/qemu/dbus/*-my-vm-dbus.sock)"'
```

On Debian, AppArmor keeps a VM of the system from starting its bus (`cannot
execute binary /usr/bin/dbus-daemon`). These lines in
`/etc/apparmor.d/local/abstractions/libvirt-qemu`, in effect after
`sudo systemctl restart apparmor libvirtd`, allow it:

```
/usr/bin/dbus-daemon rmix,
/run/libvirt/qemu/dbus/** rwk,
```

QEMU without libvirt connects to a bus with `-display dbus,addr=unix:path=...`
in place of `p2p=yes`, and `--dbus-addr` names the same address.

Use `--dbus-dest NAME` if QEMU owns a bus name other than `org.qemu`, `--p2p`
beside `--dbus-addr` where that address is a direct listener's and not a bus's, or `--dbus-fd N` when a launcher (such as
`virDomainOpenGraphicsFD`) passes an already-connected socket descriptor. Such a
descriptor serves one connection, so QEMU is not probed over it, and uploads,
pictures in the clipboard, and the webcam stay off.

### Mode 3: Attach to an external Wayland compositor (`--attach`)

To run the Selkies server and QEMU bridge as separate processes (or attach to
another Wayland compositor for debugging), use `--print-selkies-env` and
`--attach` (or an explicit `--wayland-display NAME`):

```sh
eval "$(selkies qemu --print-selkies-env --qmp /run/user/$UID/qemu-qmp.sock --wait)"
rm -f "$XDG_RUNTIME_DIR/wayland-7"
selkies --wayland --wayland-socket-index 7 --basic-auth-password=mypasswd &
until [ -S "$XDG_RUNTIME_DIR/wayland-7" ]; do sleep 0.2; done
selkies qemu --wayland-display wayland-7 --qmp /run/user/$UID/qemu-qmp.sock --wait \
  --audio-sink output
```

The socket is named on both sides, since the server takes the first free one
from `wayland-1` on and `--attach` alone looks for `wayland-0`, which on a
desktop is the desktop's own. A server that ended leaves its socket's file
behind, which would end the wait for the next one too early.

Run `selkies qemu --help` for every option and environment variable.

### Two screens

Give the guest's display device a second output, `-device virtio-vga,max_outputs=2`
(with libvirt `<model type='virtio' heads='2'/>`), and pass `--consoles 2` to
`selkies qemu`. The second screen is in a browser window of its own, at
`http://localhost:8080/#display2`, and the guest's desktop has it while that
window is open. The guest needs [its agent](#guest-agent) for the pointer.

### Which user may connect

QEMU's peer-to-peer D-Bus server knows the bridge by the credentials of its
socket, so access is a matter of who can open the QMP socket:

| The bridge, seen from QEMU | Signs in |
| --- | --- |
| same user | yes |
| another user, same PID namespace | yes, once it may open the QMP socket |
| same user, another PID namespace (two containers) | only through `DBUS_COOKIE_SHA1`: share QEMU's `~/.dbus-keyrings` and name it in `G_DBUS_COOKIE_SHA1_KEYRING_DIR` |
| another user, another PID namespace | no |

Two containers that share a PID namespace (`docker run --pid=container:NAME`,
`pid: "service:NAME"` in Compose) need no keyring.

### When QEMU or the guest goes away

A guest's reboot keeps the session. When QEMU itself ends, `selkies qemu` ends
with exit status 1; whatever restarts both can use `--wait`, with which the
bridge waits for QEMU's socket. With `--reconnect` the server and its browsers
stay instead, and the picture returns when QEMU is started again. What the
dashboard offers (sound, clipboard, second display) stays as the first QEMU had
it.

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
