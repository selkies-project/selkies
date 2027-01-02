---
title: pcmflux
description: The audio capture and Opus encoding library behind every Selkies session, and where its own documentation lives.
---

Audio capture and encoding are performed by [`pcmflux`](https://github.com/selkies-project/selkies/tree/main/crates/pcmflux), a Rust library in the workspace's `crates/pcmflux` that the `selkies` server links directly. Its [Rust reference](/rustdoc/pcmflux/index.html) is generated into Selkies' unified Developer Reference.

## What it does

`pcmflux` captures from PulseAudio or PipeWire-Pulse on Linux — the `output.monitor` source by default, `--audio-device-name` names another — or from a WASAPI render endpoint's loopback on Windows, and encodes to Opus, the one full-band codec every browser plays by specification. `--audio-bitrate`, `--audio-channels`, and `--audio-frame-duration-ms` shape the stream, and `--audio-redundancy` adds Opus RED (RFC 2198) redundancy so a lost packet costs no dropout, at the bandwidth of the frames it repeats, which congestion control sheds for a client whose path cannot carry it beside the video and brings back once the path can, on either transport. The same stream is carried over the WebSocket or as the WebRTC audio track, with nothing configured differently between the two. On a steady network, `--audio-codec=pcm` has WebSocket pages sent the captured samples uncompressed instead, while every connected page takes them. A surround session (`--audio-channels` 6 or 8) plays into a capture sink created in that speaker layout; a WebSocket page decodes it itself, and a WebRTC page receives it where its browser decodes Chromium's `multiopus` and a stereo fold of it otherwise (Firefox).

The sink behind that source, `output` by default, is recorded as it is where you made one yourself. Where there is none, Selkies makes a null sink of that name and has applications play into it, also when it went with a sound server that restarted under a running capture; a sink of your own then comes back as such a plain one. One that somebody unloads is made again at once only where the sound server has no other sink; otherwise the server moves the recording to another one, and the sink is made again at the next start of the capture. One named as a sound card's (`alsa_...`, `bluez_...`) is never made: a session that starts while the card is away records the default output there is, and one whose card goes away while it runs waits for it. A source of your own named in `--audio-device-name`, rather than an output's `.monitor`, is recorded as it is, and no output is made for it.

The microphone uplink runs the other way through the same library: the browser's Opus arrives over the transport and is played into a PulseAudio source the session's applications record from, through the sound server the capture reads. A session recording (`--recording-socket`, the [Operator API](../usage.md#operator-api)) carries the sound `pcmflux` hands `pixelflux` over a socket, muxed as a second track beside the video.

Whatever starts off is not captured at all until it is turned on: no capture runs for a page that does not receive audio, and the microphone is only asked for once the client turns it on or, under `--microphone-on-start=demand`, once an application records from the virtual source ([What a Session Starts With](../usage.md#what-a-session-starts-with)).

An application that makes its own sound pushes interleaved PCM into `pcmflux::PushAudioEncoder` instead, which codes it on the caller's thread with the same framing, silence gate, RED, and stereo companion as a capture, and needs no sound server: a build without the `pulse` feature links no `libpulse` and carries the push encoder alone ([Embedding](../embedding.md)).

## Building in the Workspace

As for [pixelflux](pixelflux.md#building-in-the-workspace), the server always builds the local `crates/pcmflux` path dependency. Change its Rust API and callers together, test both the default and `python` configurations, and build its optional standalone wheel from this directory when changing its Python bridge or packaging.
