---
title: Components
description: What Selkies is built from, the encoders and interfaces each part provides, and where each one is documented.
---

At runtime Selkies is a **single executable**, `selkies`, whichever package, image, or wheel carries it. The HTML5 web client is compiled into it, and screen and audio capture and encoding come from the `pixelflux` and `pcmflux` libraries, linked into it. Everything else on this page is optional: container images that carry a whole desktop, libraries that give a container's applications gamepads and a webcam, and the TURN pieces the opt-in WebRTC transport may need.

**Refer to [Getting Started](../start.md) on how you can get on board.**

## Core Components

| Component | What it does | Documented at |
| --- | --- | --- |
| Server (`selkies`) | Serves the web client and every endpoint on one port, drives the display's input, clipboard, files, and printing, and streams over WebSockets, WebTransport, or WebRTC | [Usage](../usage.md), [Settings Reference](../settings.md), the [Developer Reference](../development.md#developer-reference) |
| Web client and dashboards | The bundled `selkies-web-core` client and the reference dashboards built on it | [Web Client and Dashboards](web-client.md) |
| `pixelflux` | Screen capture on X11, Wayland, and Windows and video encoding, on the GPU where it carries the codec and in software where it does not | [pixelflux](pixelflux.md), the [Rust reference](/rustdoc/pixelflux/index.html) |
| `pcmflux` | Audio capture from PulseAudio or PipeWire-Pulse, or WASAPI on Windows, Opus encoding, and the microphone and recording paths | [pcmflux](pcmflux.md), the [Rust reference](/rustdoc/pcmflux/index.html) |

## The pixelflux and pcmflux Repositories

pixelflux and pcmflux are developed here, under `crates/`, and released with Selkies at the same version: their wheels go to PyPI from this repository's release. Their own repositories, [selkies-project/pixelflux](https://github.com/selkies-project/pixelflux) and [selkies-project/pcmflux](https://github.com/selkies-project/pcmflux), mirror `crates/pixelflux` and `crates/pcmflux` for one release cycle, so a build or an install from them keeps working: each repository's root is its crate as of a Selkies commit, its README opening with a note that names this repository as the place to send issues and pull requests.

A scheduled workflow in each of them (`.github/workflows/sync.yml`) takes the newest Selkies pre-release that carries the library's wheels, copies the crate at that pre-release's commit into the repository's `main` without carrying history, and publishes those wheels, checked against the pre-release's `SHA256SUMS`, as a GitHub pre-release of its own. The first stable Selkies release after the move is published there as a stable GitHub release, not to PyPI, with notes on the transition; the mirror stops syncing at the stable release after it, and the repository is then archived.

## Optional Components

| Component | What it is for | Documented at |
| --- | --- | --- |
| Base Container | The whole session with no desktop in it: display servers, audio, GPU wiring, s6, coTURN, and Selkies, to build a desktop on | [Base Container](base-image.md) |
| Desktop Container | The reference desktop, selkies-desktop, on the base, the quickest way to try Selkies | [Desktop Container](desktop-image.md) |
| KDE Plasma desktops | `docker-selkies-egl-desktop` and `docker-selkies-glx-desktop`, full desktops with hardware acceleration in separate repositories | [KDE Plasma Desktops](kde-images.md) |
| Input Interposer and fake-udev | Gamepads for a container's applications without kernel devices, and kernel gamepads where `/dev/uinput` is writable | [Gamepads](input-interposer.md) |
| V4L2 Interposer | The browser's camera as a V4L2 device for the session's applications | [Webcam](v4l2-interposer.md) |
| coTURN and TURN-REST | A TURN server and a credential service for the WebRTC transport behind restrictive networks | [TURN](turn.md) |
| Universal Touch Gamepad | An on-screen gamepad for touch devices, part of the web client | [Web Client and Dashboards](web-client.md#universal-touch-gamepad) |

[Sealskin](https://github.com/selkies-project/sealskin) is a separate project of the same organization, an example of orchestrating these images one desktop container per user on a single server, with its own web, mobile, and browser-extension clients; its documentation is at <https://docs.sealskin.app>.

## Container Images

Retrieve the latest `SELKIES_VERSION` release, and pick the `DISTRIB_FLAVOR` of the container images (`ubuntu26.04` or `debiantrixie`). The flavor names the distribution inside the image, so it is a free choice and not a property of the host:

```bash
export SELKIES_VERSION="$(curl -fsSL "https://api.github.com/repos/selkies-project/selkies/releases/latest" | jq -r '.tag_name')"
export DISTRIB_FLAVOR="ubuntu26.04"
```

| Image | Built from | Tags |
| --- | --- | --- |
| `ghcr.io/selkies-project/selkies/base` | [`addons/base`](https://github.com/selkies-project/selkies/tree/main/addons/base) | [below](#tags) |
| `ghcr.io/selkies-project/selkies/desktop` | [`addons/desktop`](https://github.com/selkies-project/selkies/tree/main/addons/desktop) | the same |
| `ghcr.io/selkies-project/selkies-egl-desktop`, `ghcr.io/selkies-project/selkies-glx-desktop` | [their repositories](kde-images.md) | `26.04`, `26.04-<build>`, `latest` |
| `ghcr.io/selkies-project/selkies/coturn`, `ghcr.io/selkies-project/selkies/turn-rest` | [`addons/coturn`](https://github.com/selkies-project/selkies/tree/main/addons/coturn), [`addons/turn-rest`](https://github.com/selkies-project/selkies/tree/main/addons/turn-rest) | `main`, `${SELKIES_VERSION}`, `latest` |

### Tags

`base` and `desktop` are published with these tags, here for the release 2.4.0:

| Tag | What it is |
| --- | --- |
| `2.4.0-ubuntu26.04`, `2.4.0-debiantrixie` | That release, on that distribution. **Pin one of these for what you build on** |
| `latest-ubuntu26.04`, `latest-debiantrixie` | The newest release, moved with each one |
| `main-ubuntu26.04`, `main-debiantrixie` | The newest commit of `main` that passed its checks |
| `2.4.0`, `latest`, `main` | Other names of the `ubuntu26.04` images above, from 2.4.0 on |

The package pages on GitHub also list versions without a tag. They are the parts of an image for each processor, which the tagged one points to, and nothing to pull by hand.

The path has two segments after the organization's name, `selkies/desktop`: there is no `ghcr.io/selkies-project/selkies`. The images under `ghcr.io/selkies-project/selkies-vdi` are those of the former project and are not maintained.

Every image is multi-architecture (`x86_64` and `aarch64`). When instructed to install [binfmt](https://github.com/tonistiigi/binfmt) for building the other architecture, use the following command with Docker®/Podman:

```bash
docker run --rm --privileged tonistiigi/binfmt:latest --install all
```

The run that builds each release records, per flavor and architecture, the digest of every image, the digest of the distribution image it was built from, and the list of packages it holds as its artifact `images-<flavor>-<architecture>`, which is what a downstream qualification build pins. GitHub deletes a run's artifacts 90 days after the run, the most this repository can keep them, so a build that pins one copies it before then; the published images carry the same facts afterwards, the distribution image in their build provenance and the packages in their own package database.

## Encoders and Interfaces

This section lists the encoders and interfaces that are actually implemented in the current runtime. The set of available video encoders depends on the transport mode.

### Encoders

Video is encoded by [`pixelflux`](pixelflux.md). `SELKIES_ENCODER` or `--encoder=` names the allowed encoders as a comma-separated list whose first item is the default, and a single value locks the choice; the dashboard chooses among them.

The dashboards list every encoder the server allows. One this browser cannot play on the transport (no WebCodecs decoder for its codec over WebSockets and WebTransport, no RTP receiver for it over WebRTC) stays in the menu disabled and marked as unsupported by the browser, so a missing H.265 or AV1 reads as the browser's limit rather than a server option left out; Chrome and Firefox on Linux, for one, decode no HEVC. A stream the browser cannot play at all, from an encoder the server holds, is reported on the page on every transport.

| Encoder (`--encoder=`) | Codec | Acceleration | Notes |
|---|---|---|---|
| `h264enc` (default) | H.264 AVC | NVIDIA NVENC / Intel & AMD VA-API / Tegra and V4L2 M2M engines, software fallback (`x264`, or OpenH264 in a GPL-free `pixelflux`) | Uses hardware encoding when a supported GPU is available; add `--use-cpu=true` to force software |
| `h265enc` | H.265 HEVC | NVIDIA NVENC / Intel & AMD VA-API / Tegra and V4L2 M2M engines, software fallback (`x265`, or kvazaar in a GPL-free `pixelflux`) | Carries 4:4:4 like H.264; a browser without an HEVC decoder falls back to `h264enc` |
| `vp8enc` | VP8 | Intel & AMD VA-API, software fallback (libvpx) | Decodes everywhere |
| `vp9enc` | VP9 | Intel & AMD VA-API, software fallback (libvpx) | Carries 4:4:4 as profile 1 where the browser decodes it |
| `av1enc` | AV1 | NVIDIA NVENC (Ada and newer) / Intel & AMD VA-API / Tegra Orin, software fallback (SVT-AV1) | Best quality per bit at low bitrates |
| `jpeg` | Motion JPEG | Software | Maximum-compatibility fallback |

When a codec cannot be served as asked, whether the host has no encoder for it or the browser declines it, the session steps down one ladder on every transport: the codecs the host encodes in hardware, most efficient first (AV1, H.265, VP9, H.264, VP8), then the ones it encodes in software in order of encode time (H.264, AV1, VP8, H.265, VP9), and JPEG last of all. Only the encoders the deployment allows are stepped to, and a single allowed value is held: a stream the browser cannot play is reported on the page rather than replaced.

**WebSocket mode (default) and WebTransport mode (`--mode=webtransport`)** — every encoder above is available. The full-frame encoders are decoded by WebCodecs in the browser, `jpeg` without WebCodecs at all.

**WebRTC mode (`--mode=webrtc`)** — the same allowed set and dashboard choice drive every transport. WebRTC carries the full-frame encoders (`h264enc`, `h265enc`, `vp8enc`, `vp9enc`, `av1enc`), packetized by the vendored RTP stack (RFC 6184, RFC 7798, RFC 7741, RFC 9628, and the AV1 RTP payload format); the striped framing of `jpeg` belongs to the other two, so in this mode the published menu is filtered to the five and `jpeg` falls back to the default with a logged warning; switching back to either restores the configured menu and value. The offer puts the display's codec first and the rest of the menu behind it down the ladder: a browser that declines the codec answers with the next one it decodes and the display moves to that encoder for every viewer, logged as a warning, unless the operator's menu holds the encoder, in which case that peer gets no video rather than another codec's bitstream; a live encoder change switches each peer's payload type to the codec it already negotiated, with no renegotiation. Which codecs a browser takes over WebRTC is the browser's own RTP receiver's business (its `RTCRtpReceiver.getCapabilities`, which the dashboards filter the menu by), not WebCodecs': Chromium and Firefox take VP8, VP9, and AV1 everywhere and H.265 only where the platform decodes it, Safari takes H.265 as well.

Full color (4:4:4 chroma, `--video-fullcolor`) is carried by H.264 and H.265 on NVENC, VA-API, x264, and x265, and by VP9 profile 1 on VA-API and libvpx. The server learns from `pixelflux` which of its encoders carry it on the host, and the browser tells the server which 4:4:4 profiles its decoder takes, so a full-color stream is only ever sent where both ends carry it; elsewhere the session streams 4:2:0 and says so.

10-bit samples (`--video-10bit`) are carried by H.264 on x264, and by H.265 (Main 10, and Main 4:4:4 10 with full color), VP9 (profiles 2 and 3), and AV1 on VA-API, x265, libvpx, and SVT-AV1, and by H.265 and AV1 on NVENC; H.264 on NVENC, OpenH264, kvazaar, VP8, and JPEG stay 8-bit. The server learns from `pixelflux::hardware_encoders` and `pixelflux::encoders::software_formats` which formats the encode node and the software encoders carry, and a format the GPU does not encode runs on the software encoder, as a 4:4:4 it lacks does, which the stream statistics show. A client offers the setting only where its own decoder gives back a picture of a 10-bit key frame of that format, since engines accept 10-bit decoder configurations they then fail to decode. A client that shows none turns the setting off for itself, and a WebRTC client names the 10-bit formats it decodes in its hello, so the first offer already fits it. The capture is an 8-bit desktop, so 10 bits add precision to the conversion rather than new shades, and a software encoder pays for them in CPU: every frame is converted to 10-bit samples and coded at high bit depth. The setting is recommended only together with 4:4:4 full color, where that precision shows.

### Display Capture

| Interface | Device Selector | Input Injection | Operating Systems | Notes |
|---|---|---|---|---|
| X.Org / X11 (via `pixelflux`) | `DISPLAY` environment | XTEST/XFixes through [`x11rb`](https://github.com/psychon/x11rb) | Linux | Default backend |
| Wayland (via `pixelflux`) | headless compositor started by Selkies (`--wayland=true` / `SELKIES_WAYLAND=true`), or an external compositor captured through its screencopy and portal protocols (`--wayland-host-display`) | input injection through the `pixelflux` Wayland backend | Linux | Native Wayland mode |
| Windows desktop (via `pixelflux`) | the host's monitors | `SendInput` | Windows 10 and 11 | Experimental; see [Windows streaming](../windows.md) |
| Another machine's screen over VNC (via `pixelflux`) | `--vnc-url` / `SELKIES_VNC_URL` | the VNC connection | Linux, Windows | One display; see [Another machine's screen](../usage.md#another-machines-screen) |

### Audio Encoder

Opus is the default on every transport, since every browser plays it by specification.

| Encoder | Codec | Operating Systems | Browsers | Notes |
|---|---|---|---|---|
| `pcmflux` | Opus | Linux, Windows | All major | Bitrate via `--audio-bitrate`; Opus RED (RFC 2198) redundancy via `--audio-redundancy` |
| `pcmflux` | PCM | Linux, Windows | All major, over WebSockets alone | Uncompressed 32-bit float at 48 kHz, about 3 Mbit/s for stereo, via `--audio-codec=pcm` |

### Audio Capture

| Interface | Device Selector | Operating Systems | Notes |
|---|---|---|---|
| PulseAudio or PipeWire-Pulse (via `pcmflux`) | `PULSE_SERVER` or `PULSE_RUNTIME_PATH` environment, `--audio-device-name` | Linux | Default capture device is `output.monitor` |
| WASAPI (via `pcmflux`) | `--audio-device-name` with the ID of an endpoint | Windows | Every playback device by default, or the default one where Windows [cannot leave out what the server plays](../windows-drivers.md#sound) |

### Client Uplinks

All are off by default and need a secure context in the browser; see [Usage](../usage.md#microphone-and-webcam).

| Uplink | Selected with | Codec | Delivered to the session as |
|---|---|---|---|
| Microphone | `--microphone-enabled` | Opus (WebRTC) or Opus over the WebSocket | a PulseAudio source, through the same sound server the capture reads; on Windows, sound played into a [virtual cable](../windows-drivers.md#sound) |
| Webcam | `--webcam-enabled` | H.264, VP8, VP9, AV1, H.265, or MJPEG, chosen by `--webcam-encoder` (`auto` measures the client) | a V4L2 device: the [V4L2 Interposer](v4l2-interposer.md) socket, a v4l2loopback device, or a PipeWire `Video/Source` node; on Windows 11, [a camera of the computer](../windows.md#webcam) |
| [MIDI devices](../usage.md#midi-devices) | `--midi-enabled` | MIDI 1.0 messages, stamped by the browser | a PipeWire `Midi/Source` node each, and an ALSA sequencer port where `/dev/snd/seq` opens |

### Transport Protocols

| Transport | Selected with | Ports | Notes |
|---|---|---|---|
| WebSockets (default) | `--mode=websockets` | single TCP port (default `8080`) | WebCodecs-based client decode (striped JPEG without WebCodecs); no STUN/TURN required |
| WebTransport (experimental) | `--mode=webtransport` | the WebSocket's TCP port, and the same port number on UDP | The WebSockets session over QUIC, for the pages whose browser and network carry it; the others use the WebSocket |
| WebRTC (opt-in) | `--mode=webrtc` | signaling over the same port; media over UDP (or TCP) with ICE: ephemeral ports, a port range, or one shared UDP and/or TCP port | Uses the `selkies-rtc` crate, Selkies' own WebRTC stack over the [webrtc-rs](https://github.com/webrtc-rs/rtc) `rtc-*` crates; may need STUN/TURN, and offers a port range, UDP/TCP mux, and ICE-lite, see [WebRTC and Firewall Issues](../firewall.md#restricting-the-ports-port-range-udp-mux-tcp-mux-and-ice-lite) |

The dashboard's **Streaming Mode** switches between the three for the whole server, and every connected page follows. `--enable-dual-mode=false` takes the choice away. A switch to or from WebRTC loads each page again; one between WebSockets and WebTransport keeps the page, the session, and the capture, and shows as a short pause.

WebTransport mode carries the WebSocket's session over [WebTransport](https://developer.mozilla.org/en-US/docs/Web/API/WebTransport_API): the same session on QUIC, where a lost packet holds up the frame it was part of and not the input and sound sent after it. It is experimental. A server is in it once it is started so or somebody chooses it, and listens on UDP only then.

- **Who gets it.** A page takes it where the browser has it (Chrome and Edge 100, Firefox 125) and the page is a secure context: HTTPS, or `localhost`. Safari and every browser on iOS keep the WebSocket, as WebKit stops a WebTransport session once its streams have carried 16 MiB ([bug 319818](https://bugs.webkit.org/show_bug.cgi?id=319818)). Any other page, and one whose network lets no UDP through, streams over the WebSocket, which it opens 1.5 to 3 seconds after the server's offer came to nothing; the dashboard says under the choice that it does, and why.
- **A path that dies.** Nothing tells a page of a network that stopped carrying its packets, so after two seconds without a word it opens a second connection beside the session, a new session where the network carries one and else the WebSocket, and goes over to it as it stands. A session that speaks again before that is kept, as over an outage of the whole network of up to ten seconds.
- **The way back.** A page that fell back to the WebSocket tries a session beside it after ten seconds, and then after waits that double up to ten minutes. Once a trial has carried packets both ways for two seconds the page goes over to it, its picture and sound running on; the microphone and the webcam start again.
- **The port.** It listens on UDP on the number of the HTTPS port (of the HTTP one where there is no other), so one port number serves both: publish it for each, `-p 8080:8080 -p 8080:8080/udp`. `--webtransport-port` names another.
- **The certificate.** It is the server's own, made as the mode begins and replaced once it is a day old, and the page learns its fingerprint from the server it was loaded from, so it needs no certificate from an authority and shows no warning. HTTPS keeps the certificate it has.
- **Reverse proxies.** A proxy for HTTP carries the page and not the UDP. Behind one, set `--webtransport-port` to a UDP port that reaches the server at the page's host name, or leave the mode alone.

