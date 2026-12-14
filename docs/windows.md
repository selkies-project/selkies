---
title: Windows streaming
description: Streaming a Windows desktop from the Rust server, including capture, audio, input, clipboard, gamepads, VNC sources, and driver prerequisites.
---

# Windows streaming

On Windows the Rust server streams the desktop through Win32 APIs directly. A browser opens
the normal Selkies URL; nothing is installed on the client. The server uses
Windows.Graphics.Capture for frames, NVENC on the same D3D11 device where the driver carries
the codec, WASAPI for audio, and SendInput for input.

## Requirements

- Windows 10 or 11. Install the [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) first. Without it the server will not start and Windows reports a missing `VCRUNTIME140.dll` (or `VCRUNTIME140_1.dll` / `MSVCP140.dll`). A repair install of the same package fixes a damaged runtime.
- The runtime DLLs beside `selkies.exe`: `libx264-164.dll`, `libx265.dll`, `SvtAv1Enc.dll`,
  `dav1d.dll`, and `libde265.dll`. libvpx is linked into the executable.
- An active WASAPI render endpoint for desktop audio. Physical sound hardware provides one;
  a headless VM normally needs a virtual sound card. See [Windows drivers](windows-drivers.md).
- Optional drivers for the features that need a virtual device. See
  [Windows drivers](windows-drivers.md) before using gamepads, a virtual camera, a virtual
  monitor, printing, or USB forwarding.

Normal desktop capture, keyboard/mouse input, ordinary pen-as-mouse input, clipboard, and file
transfer need no special driver, physical test device, VM, or driver-development environment.
Only the specific optional hardware features below have driver requirements. A production-trusted
signature does not require test signing; it is a development-only alternative.

## Run

```
selkies.exe --port 8080 --basic-auth-password-file C:\path\to\password.txt
```

The flag and environment variable for every setting are in [Settings](settings.md). Without a
password the server refuses to start unless authentication is explicitly disabled, as on Linux.

## Dynamic display resize

Dynamic resize is on by default (`--enable-resize`, default `true`, `SELKIES_ENABLE_RESIZE`).
Opening a page never changes a physical output's mode through `ChangeDisplaySettingsExW`.
With the user-installed [Virtual Display Driver](windows-drivers.md#virtual-monitors) made
primary, a browser resize transiently applies the nearest advertised mode the viewport
fits — its mode list is fixed in advance, so sizes snap rather than matching exactly. On
any other output the current primary mode is reported, and the client preserves the whole
picture with `object-fit: contain`, so black bars at the sides or above and below are
expected and no content is cropped. There is no hardcoded client resolution. The Alluno
VDD broker is not used: its reviewed package's signatures chain to a self-signed, untrusted
root. Stream frame rate and monitor refresh remain independent settings.

## What works

| Capability | Windows backend |
|---|---|
| Screen capture | Windows.Graphics.Capture with D3D11; NVENC encodes in place where supported, otherwise the shared software pipeline reads back through a staging texture |
| Encoders | H.264, H.265 and AV1 on NVENC in place at 8-bit 4:2:0, or in software; VP8, VP9 and JPEG in software through the encoders the build links. CBR and CRF both apply on the software path |
| Desktop audio | WASAPI loopback of the render endpoint — what the speakers play, including on a headless host with a virtual sound card |
| Microphone | Opus packets played into the chosen render endpoint with a short jitter queue |
| Keyboard and pointer | SendInput with the foreground window's layout, scan codes, Unicode fallback for characters the layout lacks, and high-resolution scrolling |
| Clipboard | Two-way text and images through `CF_UNICODETEXT`, a registered PNG format, and `CF_DIB`, with own-write suppression |
| Gamepads | One virtual Xbox 360 controller per client slot through ViGEmBus |
| Display | Enumeration, mode setting, refresh and position for physical and driver-created monitors |
| Printing | A `ReadDirectoryChangesW` watcher announces whole PDF documents written into the session spool directory |
| VNC source | An RFB client for a remote framebuffer, selected with `--vnc-url` instead of local capture. Browser keysym and pointer events go to the VNC source, not through `SendInput` |
| Agent APIs | `/api/wait` (idle, change, region), screenshots, and Computer Use input through a GDI screen reader |
| Access control | Secure mode: a master token and per-session tokens with controller/viewer roles, origin checks and a frame-ancestor policy; see [Secure Mode](secure-mode.md) |
| Recording | Native per-monitor WGC H.264 recording with direct WASAPI Opus in the shared fragmented-MP4 writer, started and stopped through `POST|DELETE /api/recording`; verified on the development laptop with a full H.264/Opus decode of the result |

The access control above is token-based least privilege; it has no identity provider layer
(MFA, SSO/SAML, SCIM or LDAP).

Still absent or dependent on a deployment choice, stated honestly in the
[driver prerequisites](windows-drivers.md):

| Feature | Status | What it needs |
|---|---|---|
| Virtual camera | Stub publish step | A DirectShow virtual-camera filter chosen at deployment |
| USB forwarding | Incomplete: controller verbs and an experimental one-way VHF pipe are not raw USB forwarding | Selkies Device Link, a signed USB/IP host-backend integration, real transfer responses, clean release, and physical-device validation; no device class is claimed as working |
| Pen pressure / tablet | User-mode client and VHF digitizer source implemented | Build and sign the [virtual pen driver](../addons/virtual-pen/README.md); without it the mouse path takes over |

## VNC source

To stream a remote machine's framebuffer instead of the local desktop — useful for a VM's
BIOS, boot, and installer screens that no desktop capture API can see:

```
selkies.exe --port 8080 --vnc-url tcp://192.168.1.50:5900
```

`ws://host:port/path` connects through a WebSocket bridge. The source speaks RFB 3.8 or newer
with the None security type, asks for Raw rect updates and DesktopSize, sends keys and pointer
back as RFB events, and restarts the encoder when the guest resizes. It always encodes software
H.264 (8000 kbps by default), whatever codec was requested. `wss://` needs a TLS stack the
source does not carry. The log names each step:

```
[VNC] Connecting to tcp://192.168.1.50:5900
[VNC] Capture started: 1920x1080 framebuffer from tcp://..., software H264, CBR 8000
```

A console bridged over a cluster API can take around 20 s to deliver its framebuffer on a fresh
connection, so the server allows up to 60 s for the handshake before reporting a failure.

An empty `--vnc-url`, the default, captures the local desktop as usual.

Input in this mode does not use the host's `SendInput`: RFB `KeyEvent` and `PointerEvent`
messages go directly to the source. On a KubeVirt console they become synthetic keyboard and
mouse hardware in the guest, which can reach a UAC Secure Desktop prompt where the source's
own input path permits it. Selkies never approves elevation automatically or changes UAC
policy. This is a property of the VNC source, not a grant that lets ordinary local WGC input
cross the same boundary.

Only the RFB `None` security type is supported. Keep a source reachable only through loopback
or an authenticated tunnel; do not expose an unauthenticated VNC listener on an external
interface. VNC does not carry guest audio or microphone audio.

### With a KubeVirt VM

KubeVirt exposes the VM console as a VNC subresource, bridged to a local RFB port with `virtctl`:

```bash
virtctl -n <namespace> vnc --proxy-only --port=5900 <vm-name>
```
```
selkies.exe --port 8080 --vnc-url tcp://127.0.0.1:5900
```

Selkies runs on the machine that can reach the VNC port — for a `127.0.0.1` bridge, the same
machine as `virtctl` — not inside the VM being streamed. This is unlike the usual in-guest
Windows stream: VNC mode runs beside the VM to watch it boot, then the in-guest stream takes
over once Windows is up. The subresource allows only one viewer at a time, and the console must
offer the None security type (a VNC password is not supported).

## Verification

The Windows targets are checked with the host toolchain and the vcpkg/libclang environment:

```
cargo check -p selkies --target x86_64-pc-windows-msvc --all-targets
cargo test -p selkies --target x86_64-pc-windows-msvc --lib
```

The driver-backed tests are ignored by default and run explicitly where the driver is present:

```
cargo test -p selkies --target x86_64-pc-windows-msvc --lib -- --ignored
```
