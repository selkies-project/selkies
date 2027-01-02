---
title: What is Selkies?
description: The problem Selkies solves, where it came from, and the decisions behind its design.
---

**If you simply want to get this project running and do not like reading long text, head to [Getting Started](start.md).**

Have you ever wondered why Windows has Parsec, and Linux does not? Have you ever wanted to obtain full frame on interactive 3D OpenGL/Vulkan/Wine-Direct3D applications or Linux/Wine video games, without relying on proprietary installers or seated server licenses, from the convenience of your web browser that you enjoyed from noVNC or Apache Guacamole? Do you have a web server, reverse proxy, or load balancer in your infrastructure that a web application deployment must pass through?

Have you ever wondered if Parsec, Moonlight + Sunshine, or Steam Remote Play could be exposed over an HTML5 web browser interface without the need to open as many ports? Or ever wondered how GeForce Now or Xbox Cloud Gaming delivered fluid streams in Google Chrome with WebRTC?

None of these capabilities have to be behind proprietary walls, the community can build one!

**Moonlight, Google Stadia, or GeForce NOW in noVNC form factor for Linux X11 and Wayland, in any HTML5 web interface you wish to embed inside, with at least 60 frames per second on Full HD resolution.**

Selkies is an open-source low-latency high-performance Linux-native GPU/CPU-accelerated HTML5 remote desktop streaming platform, for self-hosting, containers, Kubernetes, or Cloud/HPC platforms, [started out first by Google engineers](https://web.archive.org/web/20210310083658/https://cloud.google.com/solutions/gpu-accelerated-streaming-using-webrtc), then open-sourced and developed by academic researchers, [LinuxServer.io](https://www.linuxserver.io), and community contributors. It streams over plain WebSockets by default, with WebTransport (experimental) and WebRTC as opt-in transports.

**AI agents can work at the same desktop as you.** An agent with a model of its own connects over the [Model Context Protocol (MCP)](usage.md#agents-over-mcp): it reads the windows as text, clicks, types, and takes screenshots. It gives way as soon as you use the pointer or the keyboard, it can ask you before a step that is hard to undo, and you can pause or stop it at any time. [Pelorus](usage.md#pelorus), the assistant that comes with Selkies, does the same from a chat in the page, with a hosted or a local model of your choice. Models that work from pictures have a [Computer Use API](usage.md#computer-use). Each of them is off until you turn it on.

While designed for clustered or unprivileged containerized environments, Selkies can also be deployed in desktop computers, and any performance or quality issue that would be problematic with cloud gaming platforms is also considered a bug.

## Motivation

The Linux operating system (OS) has now become more than a server or enthusiast operating system. It has become the operating system of choice for artificial intelligence (AI), machine learning (ML), and deep learning, together with the cloud computing paradigm. In this era, artificial intelligence, especially including large deep learning models, has rewarded massive scale from clustered computing and supercomputers.

The first step of a user working in a clustered computing environment always tends to be some type of gateway. Many use SSH into a login node, and others can use a web frontend interface such as Jupyter to start and manage their workload. But the Linux landscape lacked a proper successor to VNC, which let GUI applications be used directly from such clusters.

However, because RFB, the protocol for VNC, is based on a 30-year-old protocol, several pitfalls exist, like the Tight encoding format, combining "rectangle, palette and gradient filling with zlib and JPEG" being adequate for partial screen refresh, but not fullscreen refresh and 3D graphics. Several alternative solutions exist for Linux that support video codecs including H.264, and even software encoding on video delivers better performance and efficiency with recent hardware.

Although, such solutions are currently primarily proprietary, requiring license servers and license seats integrated into the infrastructure, and having major issues integrating into reproducible environments such as virtual machine snapshots or containers. Due to using closed-source installer packages for these proprietary solutions, the flexibility to deploy on various niche environments, such as for embedded devices or exotic CPU architectures, also suffers. Other open-source solutions available such as RustDesk are meant for TeamViewer-like remote user support, not for large-scale client-server deployments in the cloud or in clusters.

## Design

Selkies streams a Linux desktop or Docker®/Kubernetes container to a recent web browser with GPU hardware or CPU software acceleration from the server and the client. By default it delivers the stream over plain WebSockets to a WebCodecs-based web client; WebTransport (`--mode=webtransport`, experimental) carries the same session over QUIC, and WebRTC is available as an opt-in transport (`--mode=webrtc`). The default capture backend attaches to an X.Org X11 display; a native Wayland backend (running a headless Wayland compositor, or capturing the desktop of one that already runs, GNOME's and KDE's among them) is available through the `pixelflux` capture library (toggled with `--wayland` / `SELKIES_WAYLAND`), while X11 remains the default. A Windows desktop is streamed through Win32, as [Windows streaming](windows.md) describes. There is no server for macOS; contributions are welcome.

This project is adequate as a high-performance replacement to most Linux remote desktop solutions, especially VNC, delivering 60 frames per second at 1080p resolution with software encoding on less than 100% CPU consumption or better on an NVIDIA or Intel/AMD GPU. Selkies, overall, achieves comparable performance to proprietary remote desktop platforms and surpasses those of similar open-source applications by incorporating GPU-accelerated screen encoding and latency-eliminating techniques utilized in web-based WebRTC game streaming platforms.

You may create a self-hosted version of your favorite cloud gaming platform, running on a Linux host with a web-based client from any operating system. Wine and Proton allow your `.exe` Windows application, as well as Windows games, to run with Linux, without the complicated Windows licensing.

There are several strengths of Selkies compared to other game streaming or remote desktop platforms.

**First, Selkies is much more flexible to be used across various types of environments compared to other services or projects.**

Its client is a web page, so any operating system with a recent web browser works as one, with nothing to install. An experimental [native client](client.md) opens the same server in a window of its own.

Either the built-in HTTP basic authentication feature of Selkies or any HTTP web server/reverse proxy may provide protection to the web interface.

Compared to many remote desktop or game streaming applications requiring multiple ports open to stream your desktop across the internet, Selkies only requires one HTTP web server or reverse proxy which supports WebSocket, or a single TCP port from the server. This allows many existing infrastructure previously utilizing noVNC to switch to Selkies without changing other components of the infrastructure.

The Moonlight/GameStream protocol that Sunshine and Wolf implement is far more involved than it needs to be: six TCP and UDP ports, a bespoke PIN and certificate pairing handshake, RTSP setup, and separately encrypted control, video and audio channels, inherited from NVIDIA's proprietary GameStream ([Wolf's protocol notes](https://games-on-whales.github.io/wolf/stable/protocols/index.html)). By default, Selkies carries the same media, input and control through a single HTTPS port. The experimental WebTransport (QUIC) mode also has what makes Moonlight fast, video over UDP with forward error correction, and still needs one port number alone, such as 443 for both TCP and UDP. It sends again what the correction does not cover, and keeps the bitrate to what the connection carries. Chrome, Edge, Firefox, and the experimental [native client](client.md) can use it; where UDP does not get through, and in Safari, the session runs over the WebSocket.

The default WebSocket transport needs only a single TCP port. If you opt into the WebRTC transport, a dedicated STUN/TURN server for NAT traversal and traffic relaying can be flexibly configured within any location at or between the server and the client.

**Second, Selkies can utilize the hardware video encoders of GPUs, as well as falling back to software encoding.**

Screen capture and video encoding are handled by `pixelflux`, a Rust library the server links, which encodes with hardware NVENC (NVIDIA), VA-API (Intel/AMD), or Windows' Media Foundation when available, and otherwise in software; JPEG is the path every browser plays. Audio is captured from PulseAudio, or from WASAPI on Windows, by `pcmflux`, a companion Rust library, and encoded to Opus, or sent uncompressed over WebSockets where that is asked for. Check the [Components](components/index.md#encoders) section for the current list of encoders and interfaces.

Both the default WebSocket transport and the opt-in WebRTC transport are engineered for minimum latency from the server to the HTML5 web client. NVIDIA GPUs are supported with NVENC, Intel and AMD GPUs with VA-API, and on Windows AMD and Intel GPUs through Media Foundation. H.264, H.265, VP8, VP9, and AV1 are all encoded in the capture path, and a frame reaches the encoder without a copy wherever the hardware allows: from the compositor's dmabuf on Wayland, and through DRI3, or NvFBC with an NVIDIA GPU, on X11. Additional encoders, interfaces, or protocols may be contributed from the community easily.

**Third, Selkies was designed not only for desktops and bare metal servers, but also for unprivileged Docker® and Kubernetes containers.**

Unlike other similar Linux solutions, there are no dependencies that require access to special devices not available inside containers by default, and is also not dependent on `systemd`.

This enables virtual desktop infrastructure (VDI) using containers instead of virtual machines (VMs) which tend to have high overhead.

Root permissions are also not required at all, and all components can be installed completely to the userspace in a portable way. This indicates that no administrator intervention is typically required for a user to deploy Selkies in any shared infrastructure.

**Fourth, Selkies is modularized, easy to use, and expand to various usage cases, attracting users and developers from diverse backgrounds.**

The runtime is a single [Rust](https://www.rust-lang.org) executable, `selkies`, built around an [`axum`](https://github.com/tokio-rs/axum) server on the [`tokio`](https://tokio.rs) runtime. Media capture and encoding are delegated to two small, self-contained Rust libraries it links directly — `pixelflux` for screen capture and video encoding, and `pcmflux` for audio capture and Opus encoding — so the performance-critical code is isolated and reusable, and no interpreter runs in the process. This clean separation lets developers and researchers customize to their own needs, as long as the MPL-2.0 license terms are met.

For the opt-in WebRTC transport, Selkies carries its own WebRTC stack, the `selkies-rtc` crate under `crates/selkies-rtc`, built over the sans-IO `rtc-*` crates of [webrtc-rs](https://github.com/webrtc-rs/rtc), rather than depending on any native WebRTC multimedia-framework stack. Input injection into the X11 display uses XTEST and XFixes through [`x11rb`](https://github.com/psychon/x11rb). The web client is a WebCodecs-based application under [`web/selkies-web-core`](https://github.com/selkies-project/selkies/tree/main/web/selkies-web-core).

Therefore, Selkies is meant from the start to be a community-built project, where developers from all backgrounds can easily contribute to or expand upon.

### HTTP and media stack choices

The server is [`axum`](https://github.com/tokio-rs/axum) on [`hyper`](https://hyper.rs) and `tokio`: authentication, file routes, and the sockets of every transport compose as one Tower service, hyper's own connections keep custom TLS, Unix-socket listeners, and WebSocket upgrades, and encoded frames go out as shared `Bytes` without a copy. WebTransport runs on [`quinn`](https://github.com/quinn-rs/quinn), with the HTTP/3 session from `web-transport-proto`, and hands its messages to the same code as the WebSocket.

For WebRTC, `selkies-rtc` is built on the sans-IO [webrtc-rs](https://github.com/webrtc-rs/rtc) crates rather than on Google's libwebrtc, because Selkies controls what libwebrtc keeps to itself: its own FEC and pacing, per-peer reference-frame invalidation, and sending encoded Opus (with RED), camera and microphone streams without transcoding. Bindings such as [LiveKit's](https://github.com/livekit/rust-sdks) accept pre-encoded video, but the rest would need a maintained C++ fork and a C++ toolchain on every release target.

**Head to [Getting Started](start.md) to deploy your own instance.**
