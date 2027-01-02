---
title: pixelflux
description: The screen capture and video encoding library behind every Selkies session, and where its own documentation lives.
---

Screen capture and video encoding are performed by [`pixelflux`](https://github.com/selkies-project/selkies/tree/main/crates/pixelflux), a Rust library in the workspace's `crates/pixelflux` that the `selkies` server links directly. Its [Rust reference](/rustdoc/pixelflux/index.html) is generated into Selkies' unified Developer Reference; this page is what a Selkies deployment needs to know of it.

## Codecs and Engines

`pixelflux` encodes H.264, H.265, VP8, VP9, and AV1 as whole frames, and Motion JPEG as stripes. A codec is encoded on the host's engine where it carries it — NVENC on NVIDIA (H.264, H.265, and AV1 from Ada on), VA-API on Intel and AMD (all five), the vendor encoder of a Jetson (H.264, H.265, and AV1 on Orin), a V4L2 memory-to-memory encoder on other boards, and Media Foundation on Windows for the GPUs of other makers than NVIDIA (H.264, H.265, and AV1) — and otherwise on the software encoder the build carries for it: `x264` (or, in a GPL-free build, the BSD-licensed OpenH264) for H.264, `x265` (or kvazaar in a GPL-free build) for H.265, libvpx for VP8 and VP9, SVT-AV1 for AV1.

At startup Selkies asks `pixelflux::hardware_encoders` which codecs the encode node's engine serves and `pixelflux::encoders::software_encoder` which software encoders the build carries, once, and offers clients only the encoders whose codec one of the two sides serves; the dashboards show the software encoding switch only where a codec has both, since it moves the session between them and is a no-op otherwise. The same probe reports which of them take 4:4:4 (`pixelflux::encoders::software_fullcolor`, and the formats `hardware_encoders` returns), which is what lets a full-color session be declined before a frame is sent. A software encoder that cannot run on the host's CPU is probed in a child process and left out rather than allowed to take the session down. `hardware_encoders` names, per codec, the formats that engine encodes (`420-8`, `444-8`, `420-10`, `444-10`) and `pixelflux::encoders::software_formats` those the build's software encoders do, which is how the server knows where `--video-10bit` reaches the stream.

A request the host cannot serve falls through the codecs it does, in the order [Encoders](index.md#encoders) gives, and the session says which encoder came up in its log line.

## Zero-Copy Paths

Frames reach the encoder without a host copy wherever the hardware allows it. On Wayland the compositor's dmabuf goes to the encoder as it is. X11 has three hardware- and server-dependent paths: NvFBC hands NVENC an NVIDIA-owned video-memory buffer in place; DRI3 blits a GPU-backed X server's screen into dmabufs the hardware encoder imports in place; and a shared-framebuffer Xvfb reads its system-memory screen in place, converting directly from that surface where the encoder accepts host planes. Other X11 sessions use XShm, with host conversion where the encoder requires it. On Windows a captured texture is encoded on the GPU that captured it. Nothing needs configuring for any of this; the session says which path it took in its log.

## Capture Backends

The X11 backend captures the display `DISPLAY` names and injects input through XTEST. The Wayland backend is a headless compositor `pixelflux` owns, which the session's applications connect to directly or through a nested compositor, and which hands the encoder its buffers as they are; an external compositor can be captured instead through `ext-image-copy-capture`, `wlr-screencopy` or the desktop portal, with input through the virtual keyboard and pointer protocols or the portal's remote desktop session. [Desktop Container](desktop-image.md) describes how the images choose between them. On Windows it captures the host's monitors through Windows.Graphics.Capture, or Desktop Duplication where `PIXELFLUX_WINDOWS_CAPTURE=dda` is set, and injects input through `SendInput`; see [Windows streaming](../windows.md). With `--vnc-url` it streams the screen of a VNC server instead, and the keyboard and pointer go over that connection; see [Another machine's screen](../usage.md#another-machines-screen).

`pixelflux` also serves the [virtual webcam](v4l2-interposer.md) the browser's camera is published as, the out-of-band recording tap (`--recording-socket`), the uinput devices of the [kernel gamepads](input-interposer.md#kernel-gamepads), the inputs the client's [MIDI devices](../usage.md#midi-devices) are published as, and the [Computer Use](../usage.md#computer-use) actions an agent drives a session through, which the server answers on its own HTTP routes (`--computer-use-token`).

## Frames an Application Pushes

An application that streams its own picture rather than a desktop hands frames to `pixelflux::AppPipeline`: host-memory rows at the size it draws at, or a dmabuf it rendered on the GPU, each with the size to encode it at. A hardware session draws a host frame at that size on the GPU (`app_surface`), whole multiples with nearest sampling and the rest with linear sampling, and encodes the result as a zero-copy frame; it scales a dmabuf on VA-API in the conversion it runs anyway, and draws it at that size first for NVENC. A software session scales on the CPU the same way. [Embedding](../embedding.md) describes the Selkies side.

## Licensing

The software encoders of `pixelflux` are chosen when it is built, never by a Selkies setting: the default build uses GPL-2.0+ `libx264` and x265 (with an install-time notice), and a build whose `pixelflux` dependency in the workspace's `Cargo.toml` names the `openh264` feature in place of `gpl` excludes every GPL-licensed component and uses the BSD-licensed OpenH264 and kvazaar instead, behind the same `h264enc` / `h265enc` encoders; VP8, VP9 (libvpx), and AV1 (SVT-AV1) are BSD-licensed in every build. Selkies reads `pixelflux::encoders::software_encoder` to name the encoders in its logs; OpenH264 and kvazaar encode 4:2:0 only, so `--video-fullcolor` has no effect on their software paths, where a WebRTC offer keeps the 4:2:0 H.264 profile. [Licensing](../licensing.md) lists every third-party component of an installation with its license and where the GPL pieces come from.

## Building in the Workspace

Every Selkies build uses `crates/pixelflux` through the workspace's path dependency. Change the crate and its callers together, then run its native test configurations and the server suites as [Development](../development.md#agentic-development) describes. A standalone Python wheel builds from this directory with `python3 -m pip wheel --no-deps .`; it enables the optional PyO3 bridge that the server does not use.
