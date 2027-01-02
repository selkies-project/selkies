---
title: Unified Pure-Rust UI and Native Client Architecture
description: Workspace topology, web coexistence, native platforms, file-driven presets, virtual-carved Seamless mode, and the 80-byte GPU display-list ABI.
---

# Unified Pure-Rust UI and Native Client Architecture

Selkies shares one pure-Rust UI engine (`selkies-ui`) and one instanced GPU display-list ABI across web browsers (via WebAssembly and WebGL 2) and native clients on Linux, Windows, macOS, Android, and iOS. The server stack remains strictly isolated from client UI and rendering dependencies, and the `web/selkies-dashboard` web client is the default web interface and end-to-end test baseline.

## Workspace Crate Topology and Server Isolation

The interface and the client are six crates under `crates/`, beside the server's:

| Crate | Responsibility | Target Platforms |
| --- | --- | --- |
| `crates/selkies-ui` | The interface: one tree of panels and controls (`tree`, `panels`), drawn in five looks (`look`, `arrange`, `paint`), with its texts in 19 languages (`i18n`), the file-driven preset catalog (`presets`), the contract with its hosts (`contract`), and the GPU display-list ABI (`batch`) | All (native + `wasm32`) |
| `crates/selkies-ui-wasm` | Opt-in WebAssembly ABI bridge (`cdylib`, `rlib`) exposing `selkies-ui` and WebGL 2 instanced rendering to `web/selkies-web-core` | `wasm32-unknown-unknown` |
| `crates/selkies-client-core` | Shared native streaming core: WebSockets, WebTransport (`selkies-wt`), and WebRTC (`selkies-rtc`) transports, signaling, media decode pipeline, input routing, settings resolution, and Seamless window reconciliation | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-sealskin` | Sealskin server discovery, connection profiles, pairing/QR metadata, and launcher session state | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-app` | Native client application shell hosting `selkies-ui`, GPU presentation (OpenGL / Metal), input ownership, and chromeless Seamless window hosting on desktop | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-client` | Standalone native client executable wiring `selkies-app`, `selkies-client-core`, `selkies-sealskin`, and `selkies-ui`, and the library Android's `NativeActivity` loads in its place | Linux, Windows, macOS, Android, iOS |

Server isolation is enforced at the dependency graph boundary:

- `crates/selkies`, `crates/pixelflux`, `crates/pcmflux`, `crates/selkies-rtc`, `crates/selkies-wm`, `crates/selkies-desktop`, and `crates/selkies-draw` do not depend on `selkies-ui`, `selkies-ui-wasm`, `selkies-client-core`, `selkies-sealskin`, `selkies-app`, or `selkies-client`.
- `default-members` in the workspace `Cargo.toml` is `["crates/selkies", "crates/selkies-rtc", "crates/selkies-desktop"]`, keeping the server executable headless-first with zero client windowing, GPU UI shader, or mobile SDK dependencies in its build graph or container images.
- `crates/selkies-wt`, the wire of a WebTransport session, links neither, and the server and `selkies-client-core` both use it, as they both use `selkies-rtc`.
- `crates/selkies-ui` depends only on `std`, `serde`, and `serde_json` at the contract, preset, and batch layer so it compiles cleanly on `wasm32` and every native target without system graphics headers.

## Web Coexistence and Shell Policy

The browser deployment keeps `web/selkies-dashboard` as the default web UI and the end-to-end suite baseline:

- **One streaming core:** `web/selkies-web-core` is the single browser transport, WebCodecs decode, audio, gamepad, and input engine. Both `web/selkies-dashboard` and the opt-in Rust WASM UI (`selkies-ui-wasm`) talk to it rather than duplicating browser media code.
- **Opt-in Rust WASM UI:** Deployments opt into `selkies-ui-wasm` explicitly through configuration. When active, `web/selkies-dashboard` mounts it as one more of its layouts (`src/rust-ui`): it reads the state the other layouts read and changes it through the same actions, so what is stored, derived, and sent to `selkies-web-core` is the same under each, and what the interface asks for beyond that arrives as [`UiCommand`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-ui/src/contract.rs) messages.
- **Zero cross-engine hot-swap:** A browser session boots into either legacy `selkies-dashboard` or Rust `selkies-ui`. Runtime hot-swapping between the two engines is intentionally unsupported to avoid dual DOM/canvas input owners and duplicated state machines.
- **Allow-listed Rust shell switching:** Inside `selkies-ui`, [`ShellPolicy`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-ui/src/contract.rs) defines `default_shell` and a deduplicated `allowed` list over `UiShellId` (`pulse`, `tactile`, `vector01`, `aura`, `classic`). Normalization guarantees `default_shell` is always admitted and falls back to `[default_shell]` when `allowed` is empty. `ShellPolicy::can_switch()` returns `true` only when `allowed.len() > 1`; configuring a single allowed shell locks the session and disables live shell switching in every shell and host bridge.

## One Tree, Five Looks

The interface is described once and drawn five ways. A frame goes through these modules of `crates/selkies-ui`, each knowing only the ones before it:

1. **What there is:** `state` and `settings` hold what the session and the user said; `rules` says which settings are offered now, with which values, and why one is not.
2. **The tree:** `panels` builds nodes (`tree::Node`), each with an id, a role, a name in the user's language, a value, and what using it does (`tree::Act`). The same node has the same id in every look, on every device.
3. **The look:** `look` holds the colors, shapes, and faces of Tactile, Aura, Vector-01, Pulse, and Classic, and `arrange` which panels each puts where. A new look is a table of values and an arrangement; it describes no control again.
4. **The scene:** `layout` gives every node its place, mirrored for a language written from the right. Input, focus, and the list of controls are read from the scene, so what can be seen, pressed, and reached by keyboard is the same thing.
5. **The picture:** `paint` draws the scene for a GPU, without one, or for the headless inspector.

`act` is the one place where using a control changes the state and yields commands for the host. While nothing changes, no scene is built, nothing is drawn, and the host is not woken.

A field that is written in has a real element in the browser over the drawn one, so input methods, on-screen keyboards, and the clipboard are the browser's own. A native window hands the field's place to the system's input method.

**Text** is drawn by whoever has the letters (`font::Type`): in a page the browser's own text engine, natively a bundled face for Latin, Greek, and Cyrillic and the system's fonts for the rest. A line is ordered by the Unicode bidirectional algorithm, and drawn letter by letter where letters stand alone, and word by word where they join or stack. The WebAssembly module therefore holds no font and no rasterizer.

**Screen readers** are told of the same scene in words (`access`): a page keeps an unseen element for each control beside the canvas, and a native program hands the nodes to the system through AccessKit. What is done with one comes back by the control's id, as a press or a key does.

## Native Clients Across Desktop and Mobile

All native clients share `selkies-client-core` and `selkies-ui`, differing only in their platform host shell and [`ClientCapabilities`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-ui/src/contract.rs) profile:

| Platform Group | Capabilities Profile | Seamless Mode | Multi-Monitor | Sealskin Hub |
| --- | --- | --- | --- | --- |
| Web (`selkies-ui-wasm`) | `ClientCapabilities::web()` | `false` | `false` | `false` |
| Linux, Windows, macOS (`selkies-client` / `selkies-app`) | `ClientCapabilities::desktop_native()` | `true` | `true` | `true` |
| Android, iOS (`selkies-client`, the same window host with the mobile capabilities) | `ClientCapabilities::mobile_native()` | `false` | `false` | `true` |

Mobile clients omit Seamless mode completely (`supports_seamless == false`) and gate display mode transitions through `ClientCapabilities::allows_display_mode`. Input ownership transitions cleanly across `Hub`, `Streaming`, `GamingLock`, and `OsdCaptured` so touch overlays, connection hubs, and relative gaming pointer locks never fight over events.

Pens reach a window beside `winit`, which knows none: a module for each system hears of them ([`desktop/pens`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/desktop/pens.rs)) and drops the pointer or the finger `winit` makes of one, and [`input::pen`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/input/pen.rs) holds the rules of what the server is told.

## Native Client Transports

A native client streams over whichever transport the server is in the mode of, as a page does:

- **One session, three links.** [`ws::session`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/ws/session.rs) reads and writes the messages of the WebSockets session, and a [`Link`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/link.rs) carries them: a WebSocket, a WebTransport session ([`wt`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/wt/mod.rs)), or a peer connection ([`rtc`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/rtc/mod.rs)), whose tracks and data channel are read as the messages a WebSocket would have brought.
- **One connection to the application.** [`Carrier`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/carrier.rs) follows the server's mode, falls back to the WebSocket where the network carries no UDP and tries WebTransport again beside it, and opens a lost connection again with what the application had set.
- **The user's choice** is the setting `transport` (`automatic`, `webtransport`, `webrtc`, `websockets`), or `--transport` on the command line. WebSockets in the webtransport mode is the client's own choice; any other mode the server is asked to switch to, which moves every client.
- **Displays.** Each display beside the primary has a window and a connection of its own ([`display`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/display.rs)), as each page of a browser has: its picture, and the pointer and keys of its window. The sound, the clipboard, the gamepads, and the settings are the primary's. A new one takes the lowest free number from `display2` up to the server's `max_displays`, or two where the server names none, and the server lays them out.
- **Copies.** The device's clipboard is read and written on a thread of its own ([`clipboard_io`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/clipboard_io.rs)) once the system says that it changed. What goes up waits until the server has read the parts before it, so that keys and the pointer do not wait behind a picture ([`copies`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/input/copies.rs)). A paste typed meanwhile does wait, for ten seconds at most, and the keys, clicks, and touches after it with it; where the copy does not arrive it is dropped ([`front::paste`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/front/paste.rs)). Copies cross while a window of the session has the focus. The last one made meanwhile crosses as one gets it, the user's own before the session's. Copies of files and plain text that is marked as secret are left alone.
- **What a session hands over.** It is written as it comes, and has its name once it is whole ([`keep`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/keep.rs)). Files copied in the session are offered by a number and taken by the notice that has it, into a folder that goes with the program ([`copied`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/copied.rs)); they are put on the clipboard unless something else was copied while they came. A printed document is taken once the device's user said yes to it or to all that this server prints, each word good for so many documents and bytes ([`printing`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/printing.rs)), and the second kept for a server that no other can pass for ([`standing`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/standing.rs)), and handed to the system's viewer only where it begins as a PDF ([`viewer`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/viewer.rs)).
- **What is the user's.** For the clipboard, printed documents, the camera, and the microphone a server's settings only ever take away: each happens where the server allows it and the user wants it, a locked setting included ([`consent`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/consent.rs)).
- **Camera.** It is closed until its user turns it on, in every session anew. What a page leaves to the browser's question, a server that asks for it (`CAPTURE_DEMAND`, `webcam_on_start`), is asked here first, once in a session, and a yes holds until that ends ([`front::capture`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/front/capture.rs)). It is read over V4L2, Media Foundation, or AVFoundation ([`camera`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/camera/mod.rs)) and sent as H.264, or as its own JPEG where `webcam_encoder` is `mjpeg`. What it may take of a narrow link is found out as it goes: over WebRTC from the feedback of its packets, over the others from how long a ping ahead of a frame takes ([`room`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-client-core/src/room.rs)), so that what is typed does not wait behind it. It is closed in the hub, in seamless mode, by a lock that comes later, and at the session's end, and stays open while a lost connection is found again. While it is open the window's bar has a badge that says so and closes it, which no setting of a server's hides ([`chrome::badges`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-app/src/chrome/badges.rs)).
- **Certificates.** A certificate the system's roots accept for the address passes. Any other ends the connection before anything is sent, and is trusted by its user alone, from the fingerprint shown; `--fingerprint` names it on the command line.

## File-Driven Quality Presets

Quality presets are read from a file through [`PresetCatalog`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-ui/src/presets.rs):

- **Placeholder defaults:** `PresetCatalog::placeholders()` provides four concise placeholder presets (`placeholder_crisp`, `placeholder_balanced`, `placeholder_low_bandwidth`, `placeholder_cinema`), named in the interface's language and used only when no external catalog path is configured.
- **File override:** `--ui-presets-file` names a JSON catalog, which the server hands to the interface in the browser at `/api/ui/presets`. The native client has the built-in presets alone.
- **Bounded, validated parsing:** `PresetCatalog::from_json_bytes` and `PresetCatalog::load_file` enforce `MAX_PRESET_FILE_BYTES` (256 KiB via metadata check and capped `Read::take`), `MAX_PRESETS` (32), schema `version == 1`, unique ASCII `[a-zA-Z0-9_-]` identifiers up to 64 characters, and non-empty labels up to 64 characters.
- **Settings precedence:** Effective stream parameters follow `SettingPrecedence` from highest to lowest: `Locked`, `ExplicitClient`, `ServerOverride`, `Conditional`, and `ServerDefault`.

## Virtual-Carved Seamless Mode

Desktop native clients show the session's windows directly over the user's own desktop using one maximized, transparent, click-through overlay window per monitor, without a video stream per window. The switch in the interface or `selkies-client --seamless` turns it on; it is off otherwise.

1. **One picture per monitor:** each display stays a normal full-frame video stream (reusing existing multi-monitor display windows). When seamless mode is active, the compositor omits the desktop wallpaper, clears empty space to solid black `[0, 0, 0, 1]` (zero-bitrate skip macroblocks), and keeps open windows, frames, popups, override-redirect surfaces, panels, and notifications intact.
2. **Frame-attached Y-X banded chop mask (`FRAME_CHOP`):** a controller sends `wm,{"action":"set_mode","data":"chop"}` on any display (`primary`, `display2`, ...). At frame-capture time the compositor builds a canonical Y-X banded union ([`ChopMask`](https://github.com/selkies-project/selkies/blob/main/crates/pixelflux/src/chop.rs)) of every visible non-background surface in physical stream pixels (handling overlapping layered windows and non-square shapes compactly at ~40-150 bytes when changed and 0 bytes when unchanged) and splices `[len_be16, chop...]` directly into `0x04` / `0x03` frames (`FRAME_CHOP = 0x04`) for opted-in seamless connections. The client pairs each decoded mask with its `DecodedFrame` by `frame_id`, eliminating desync even across async hardware decoders.
3. **GPU alpha post-processing & OS click-through:** the native client stays 100% on the GPU (`gpu_gl` / `gpu_metal`), clears the transparent window to `[0, 0, 0, 0]`, and composites only the strictly disjoint rectangles of the frame's `ChopMask` (plus local HUD/chrome). The exact same disjoint rectangles drive the host OS input region (`XShape` `YX_BANDED` on Linux X11, `wl_surface::set_input_region` on Linux Wayland, `SetWindowRgn` on Windows, native alpha hit-testing on macOS) so clicks on transparent background pixels fall straight through to local windows underneath.
4. **Opposite-edge panel placement:** the client infers which edge the host OS taskbar occupies from its maximized workarea and sends `wm,{"action":"panel_edge","data":"top"|"bottom"}`, repositioning `selkies-desktop`'s panel to the opposite edge via IPC so the two bars do not overlap.
5. **Where it cannot be had:** there is none over WebRTC, and only Selkies' own window manager (`--wm`, `--desktop`) knows the windows. A session of another desktop, a remote machine, a Windows host, or a viewer is told why instead. The client needs a graphics card, and on an X server a compositor, as nothing is seen through its window without.

A session of the application alone opens its windows maximized; while a client shows them apart they open at a size of their own, except under a locked `--wm-maximize`.

## GPU Display-List and 80-Byte `UiInstance` ABI

[`crates/selkies-ui/src/batch.rs`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-ui/src/batch.rs) defines the rendering boundary between UI layout and every GPU backend (WebGL 2, OpenGL, and Metal):

- **`UiFrame` batching:** Each frame records a `clear` color (none where its alpha is 0), ordered `UiCmd` operations in `commands` (`Clip`, `Unclip`, `Rect`, `RadialGlow`, `Shadow`, `DotGrid`, `Image`, `Glyph`), and texture atlas deltas (`uploads` as `Full` or `SubRect` in `Rgba8` or `Alpha8`, plus `releases`).
- **Zero-draw-call idle invariant:** When a shell is hidden or unchanged, `clear` has no alpha and `commands` is empty, `UiFrame::is_empty()` returns `true`, and the backend skips pipeline binding and draw submission entirely. `UiFrame::clear_all()` resets the frame for reuse without freeing backing `Vec` allocations.
- **Packed 80-byte `UiInstance` layout:** Renderers lower each drawing command into a `#[repr(C)]` array of 80-byte `UiInstance` structs (`5 x [f32; 4]`) bound as five instanced `vec4` attributes:

| Offset (bytes) | Field | Type | Contents |
| --- | --- | --- | --- |
| `0..16` | `rect` | `[f32; 4]` | Destination quad `[x, y, w, h]` in logical pixels |
| `16..32` | `uv` | `[f32; 4]` | Normalized texture coordinates `[u0, v0, u1, v1]`, the kind of gradient of a rectangle, or the box that casts a shadow |
| `32..48` | `color0` | `[f32; 4]` | Primary RGBA color (fill, gradient start, image tint, glow, shadow, dot, or glyph color) |
| `48..64` | `color1` | `[f32; 4]` | Secondary RGBA color (gradient end), or the fade at an image's edges |
| `64..80` | `params` | `[f32; 4]` | `[p0, p1, p2, kind]`, the kind one of six: rectangle, glow, shadow, dot grid, image, or glyph |
