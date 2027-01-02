---
title: Embedding
description: Stream an application's own frames and sound through Selkies' WebSocket, from a program that links the server as a library.
---

An application that draws its own picture and makes its own sound (an emulator, a game, a renderer) can stream through Selkies without a desktop: it links the `selkies` crate as a library, pushes each frame and each run of samples, and serves the same WebSocket a desktop session serves, so the same web client plays it with the same codecs, congestion control, loss recovery, and stats. Nothing is captured from X11 or Wayland and no Selkies server process runs; the application owns its HTTP listener and mounts the socket on its own router.

## The parts

The building blocks live in [`selkies::ws::app`](/rustdoc/selkies/ws/app/index.html), and stand in for what a desktop session's server wires up itself:

- `AppCaptureHost` takes frames and hands the encoded stream to every page. A frame comes either as host memory, RGBA or BGRA rows at whatever size the application draws (`push_host`, `push_host_scaled`), or as a dmabuf the application rendered into on the GPU (`push_dmabuf`, `push_dmabuf_scaled`). It runs on pixelflux's [`AppPipeline`](/rustdoc/pixelflux/app_pipeline/index.html). `set_knobs` sets what the application wants of the encoder, such as its codec or its rate control, over what the server works out.
- `PushAudioHost` takes interleaved PCM (`push_i16`, `push_f32`) and sends Opus with the same framing, silence gate, RED, and continuous RTP clock as a desktop's capture, through pcmflux's [`PushAudioEncoder`](/rustdoc/pcmflux/struct.PushAudioEncoder.html); RED is held to plain Opus while a page that decodes none is connected. The packets keep the duration the encoder was opened with, so pages are offered no other and no PCM.
- `AppDisplay`, `AppSupervisor`, `AppStats`, `DynamicTokens`, and the no-op clipboard, webcam, and input stand in for the desktop's subsystems; an application that carries input over a protocol of its own keeps it there.
- `app_websocket_handler` is the WebSocket handler to mount on the application's router.

## Frames at the stream's size

The size a frame is pushed at and the size it is encoded at are separate, as a window's and a screen's are: the `_scaled` calls take the size to encode at, and the application draws at its own. On a hardware encoder the scaling happens on the GPU. A host frame is uploaded once and drawn at the stream's size the way the compositor draws a window, whole multiples with nearest sampling, so pixel art keeps hard edges, and only the part a whole multiple leaves over with linear sampling; a dmabuf is scaled by VA-API in the conversion it runs anyway, or drawn at the stream's size first for NVENC, which encodes the buffer it is given. A host frame costs the CPU the upload of the frame's own pixels, whatever the stream's size; a software encoder scales on the CPU the same way, and encodes every pixel of the stream.

A frame says how much of it changed (`Damage`): one that changed nothing is not encoded again, and a still picture is refined and then sends nothing, as a still desktop does. An application that cannot tell reports `Damage::Unknown`, and a host frame is then compared with the one before by a content hash of its bands, as an X11 screen is; a dmabuf, which is not read on the CPU, counts as changed.

## Who reaches the socket

No gate of Selkies' stands in front of `app_websocket_handler`: the application authenticates every request before it reaches the handler. Behind it, the token policy decides who the handshake is: with `DynamicTokens::open()` every connection the application lets through is the operator, as on a Selkies server with no credentials, and with `DynamicTokens::secure()` a connection is what the token it presents names, as on Selkies' own socket. The input verbs a page may send, and the roles that may send them, are Selkies' own either way.
