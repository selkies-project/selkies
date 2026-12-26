---
title: Unified Pure-Rust UI and Native Client Architecture
description: Workspace topology, web coexistence, native platforms, file-driven presets, virtual-carved Seamless mode, and the 80-byte GPU display-list ABI.
---

# Unified Pure-Rust UI and Native Client Architecture

Selkies shares one pure-Rust UI engine (`selkies-ui`) and one instanced GPU display-list ABI across web browsers (via WebAssembly and WebGL 2) and native clients on Linux, Windows, macOS, Android, and iOS. The server stack remains strictly isolated from client UI and rendering dependencies, and the existing `web/selkies-dashboard` web client stays the default web interface and end-to-end test baseline.

## Workspace Crate Topology and Server Isolation

The unified client initiative adds six crates under `crates/` alongside the existing server workspace:

| Crate | Responsibility | Target Platforms |
| --- | --- | --- |
| `crates/selkies-ui` | The interface: one tree of panels and controls (`tree`, `panels`), drawn in four looks (`look`, `arrange`, `paint`), with its texts in 19 languages (`i18n`), the file-driven preset catalog (`presets`), the contract with its hosts (`contract`), and the GPU display-list ABI (`batch`) | All (native + `wasm32`) |
| `crates/selkies-ui-wasm` | Opt-in WebAssembly ABI bridge (`cdylib`, `rlib`) exposing `selkies-ui` and WebGL 2 instanced rendering to `web/selkies-web-core` | `wasm32-unknown-unknown` |
| `crates/selkies-client-core` | Shared native streaming core: WebSockets, WebTransport (`selkies-wt`), and WebRTC (`selkies-rtc`) transports, signaling, media decode pipeline, input routing, settings resolution, and Seamless window reconciliation | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-sealskin` | Sealskin server discovery, connection profiles, pairing/QR metadata, and launcher session state | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-app` | Native client application shell hosting `selkies-ui`, GPU presentation (OpenGL / Metal), input ownership, and chromeless Seamless window hosting on desktop | Linux, Windows, macOS, Android, iOS |
| `crates/selkies-client` | Standalone native client executable wiring `selkies-app`, `selkies-client-core`, `selkies-sealskin`, and `selkies-ui`, and the library Android's `NativeActivity` loads in its place | Linux, Windows, macOS, Android, iOS |

Server isolation is enforced at the dependency graph boundary:

- `crates/selkies`, `crates/pixelflux`, `crates/pcmflux`, `crates/selkies-rtc`, `crates/selkies-wm`, `crates/selkies-desktop`, and `crates/selkies-draw` do not depend on `selkies-ui`, `selkies-ui-wasm`, `selkies-client-core`, `selkies-sealskin`, `selkies-app`, or `selkies-client`.
- `default-members` in the workspace `Cargo.toml` remains `["crates/selkies", "crates/selkies-rtc", "crates/selkies-desktop"]`, keeping the server executable headless-first with zero client windowing, GPU UI shader, or mobile SDK dependencies in its build graph or container images.
- `crates/selkies-wt`, the wire of a WebTransport session, links neither, and the server and `selkies-client-core` both use it, as they both use `selkies-rtc`.
- `crates/selkies-ui` depends only on `std`, `serde`, and `serde_json` at the contract, preset, and batch layer so it compiles cleanly on `wasm32` and every native target without system graphics headers.

## Web Coexistence and Shell Policy

The browser deployment keeps `web/selkies-dashboard` as the default web UI and the end-to-end suite baseline:

- **Untouched streaming core:** `web/selkies-web-core` remains the single browser transport, WebCodecs decode, audio, gamepad, and input engine. Both `web/selkies-dashboard` and the opt-in Rust WASM UI (`selkies-ui-wasm`) talk to it rather than duplicating browser media code.
- **Opt-in Rust WASM UI:** Deployments opt into `selkies-ui-wasm` explicitly through configuration. When active, `web/selkies-dashboard` mounts it as one more of its layouts (`src/rust-ui`): it reads the state the other layouts read and changes it through the same actions, so what is stored, derived, and sent to `selkies-web-core` is the same under each, and what the interface asks for beyond that arrives as [`UiCommand`](../../crates/selkies-ui/src/contract.rs) messages.
- **Zero cross-engine hot-swap:** A browser session boots into either legacy `selkies-dashboard` or Rust `selkies-ui`. Runtime hot-swapping between the two engines is intentionally unsupported to avoid dual DOM/canvas input owners and duplicated state machines.
- **Allow-listed Rust shell switching:** Inside `selkies-ui`, [`ShellPolicy`](../../crates/selkies-ui/src/contract.rs) defines `default_shell` and a deduplicated `allowed` list over `UiShellId` (`tactile`, `aura`, `vector01`, `pulse`). Normalization guarantees `default_shell` is always admitted and falls back to `[default_shell]` when `allowed` is empty. `ShellPolicy::can_switch()` returns `true` only when `allowed.len() > 1`; configuring a single allowed shell locks the session and disables live shell switching in every shell and host bridge.

## One Tree, Four Looks

The interface is described once and drawn four times. A frame goes through these modules of `crates/selkies-ui`, each knowing only the ones before it:

1. **What there is:** `state` and `settings` hold what the session and the user said; `rules` says which settings are offered now, with which values, and why one is not.
2. **The tree:** `panels` builds nodes (`tree::Node`), each with an id, a role, a name in the user's language, a value, and what using it does (`tree::Act`). The same node has the same id in every look, on every device.
3. **The look:** `look` holds the colors, shapes, and faces of Tactile, Aura, Vector-01, and Pulse, and `arrange` which panels each puts where. A new look is a table of values and an arrangement; it describes no control again.
4. **The scene:** `layout` gives every node its place, mirrored for a language written from the right. Input, focus, and the list of controls are read from the scene, so what can be seen, pressed, and reached by keyboard is the same thing.
5. **The picture:** `paint` draws the scene for a GPU, without one, or for the headless inspector.

`act` is the one place where using a control changes the state and yields commands for the host. While nothing changes, no scene is built, nothing is drawn, and the host is not woken.

A field that is written in has a real element in the browser over the drawn one, so input methods, on-screen keyboards, and the clipboard are the browser's own.

## Native Clients Across Desktop and Mobile

All native clients share `selkies-client-core` and `selkies-ui`, differing only in their platform host shell and [`ClientCapabilities`](../../crates/selkies-ui/src/contract.rs) profile:

| Platform Group | Capabilities Profile | Seamless Mode | Multi-Monitor | Sealskin Hub | QR Scan |
| --- | --- | --- | --- | --- | --- |
| Web (`selkies-ui-wasm`) | `ClientCapabilities::web()` | `false` | `false` | `false` | `false` |
| Linux, Windows, macOS (`selkies-client` / `selkies-app`) | `ClientCapabilities::desktop_native()` | `true` | `true` | `true` | `false` |
| Android, iOS (`selkies-client`, the same window host with the mobile capabilities) | `ClientCapabilities::mobile_native()` | `false` | `false` | `true` | `true` |

Mobile clients omit Seamless mode completely (`supports_seamless == false`) and gate display mode transitions through `ClientCapabilities::allows_display_mode`. Input ownership transitions cleanly across `Hub`, `Streaming`, `GamingLock`, and `OsdCaptured` so touch overlays, connection hubs, and relative gaming pointer locks never fight over events.

## Native Client Transports

A native client streams over whichever transport the server is in the mode of, as a page does:

- **One session, three links.** [`ws::session`](../../crates/selkies-client-core/src/ws/session.rs) reads and writes the messages of the WebSockets session, and a [`Link`](../../crates/selkies-client-core/src/link.rs) carries them: a WebSocket, a WebTransport session ([`wt`](../../crates/selkies-client-core/src/wt/mod.rs)), or a peer connection ([`rtc`](../../crates/selkies-client-core/src/rtc/mod.rs)), whose tracks and data channel are read as the messages a WebSocket would have brought.
- **One connection to the application.** [`Carrier`](../../crates/selkies-client-core/src/carrier.rs) follows the server's mode, falls back to the WebSocket where the network carries no UDP and tries WebTransport again beside it, and opens a lost connection again with what the application had set.
- **The user's choice** is the setting `transport` (`automatic`, `webtransport`, `webrtc`, `websockets`), or `--transport` on the command line. WebSockets in the webtransport mode is the client's own choice; any other mode the server is asked to switch to, which moves every client.
- **Displays.** Each display beside the primary has a window and a connection of its own ([`display`](../../crates/selkies-client-core/src/display.rs)), as each page of a browser has: its picture, and the pointer and keys of its window. The sound, the clipboard, the gamepads, and the settings are the primary's. A new one takes the lowest free number from `display2` up to the server's `max_displays`, or two where the server names none, and the server lays them out.
- **Certificates.** A certificate the system's roots accept for the address passes. Any other ends the connection before anything is sent, and is trusted by its user alone, from the fingerprint shown; `--fingerprint` names it on the command line.

## File-Driven Quality Presets

Quality presets are externalized from Day 1 through [`PresetCatalog`](../../crates/selkies-ui/src/presets.rs):

- **Placeholder defaults:** `PresetCatalog::placeholders()` provides four concise placeholder presets (`placeholder_crisp`, `placeholder_balanced`, `placeholder_low_bandwidth`, `placeholder_cinema`) used only when no external catalog path is configured.
- **File override:** Operators point a server or client file path setting at a JSON catalog file loaded via `PresetCatalog::load_file`.
- **Bounded, validated parsing:** `PresetCatalog::from_json_bytes` and `PresetCatalog::load_file` enforce `MAX_PRESET_FILE_BYTES` (256 KiB via metadata check and capped `Read::take`), `MAX_PRESETS` (32), schema `version == 1`, unique ASCII `[a-zA-Z0-9_-]` identifiers up to 64 characters, and non-empty labels up to 64 characters.
- **Settings precedence:** Effective stream parameters follow `SettingPrecedence` from highest to lowest: `Locked`, `ExplicitClient`, `ServerOverride`, `Conditional`, and `ServerDefault`.

## Virtual-Carved Seamless Mode

Desktop native clients support Seamless mode without encoding separate video streams per window:

1. **Single full-frame encode with black clear:** The server continues capturing and encoding one full-frame video stream over a black cleared background, preserving hardware encoder throughput, single-stream bitrate control, and low-latency pacing.
2. **Authoritative `DesktopView` push diffs:** `selkies-wm` already maintains the full window tree (`pixelflux::wm::DesktopView`). In Seamless mode, the server streams monotonic [`SeamlessWindowEvent`](../../crates/selkies-ui/src/contract.rs) messages (`Full` snapshots and `Delta` upserts/removals) carrying `SeamlessWindowMeta` for every `Toplevel`, `Popup`, `OverrideRedirect`, and `Notification` surface, including geometry, z-order, parent links, focus, icon hash, and state flags.
3. **Chromeless local OS windows:** For each visible remote window, the native client creates a chromeless local OS window with zero native OS title bars. Each surface carves its `rect` directly out of the single decoded GPU video frame texture so remote server-side frames, client-side decorations, dropdown menus, and notifications render seamlessly without double title bars or frame-to-frame sync drift.
4. **Bidirectional window actions:** Local moves, resizes, focus changes, raises, minimize/maximize toggles, and close requests emit [`WmAction`](../../crates/selkies-ui/src/contract.rs) commands back to `selkies-wm`.

## GPU Display-List and 80-Byte `UiInstance` ABI

[`crates/selkies-ui/src/batch.rs`](../../crates/selkies-ui/src/batch.rs) defines the rendering boundary between UI layout and every GPU backend (WebGL 2, OpenGL, and Metal):

- **`UiFrame` batching:** Each frame records an optional `clear_color`, ordered `UiCmd` operations (`Clip`, `Unclip`, `Rect`, `Image`, `Glyph`), and texture atlas deltas (`uploads` as `Full` or `SubRect` in `Rgba8` or `Alpha8`, plus `releases`).
- **Zero-draw-call idle invariant:** When a shell is hidden or unchanged and neither `clear_color` nor `cmds` is populated, `UiFrame::is_empty()` returns `true` and the backend skips pipeline binding and draw submission entirely. `UiFrame::clear()` resets the frame for reuse without freeing backing `Vec` allocations.
- **Packed 80-byte `UiInstance` layout:** Renderers lower `UiCmd::Rect`, `UiCmd::Image`, and `UiCmd::Glyph` into a `#[repr(C)]` array of 80-byte `UiInstance` structs (`5 x [f32; 4]`) bound as five instanced `vec4` attributes:

| Offset (bytes) | Field | Type | Contents |
| --- | --- | --- | --- |
| `0..16` | `rect` | `[f32; 4]` | Destination quad `[x, y, w, h]` in logical pixels |
| `16..32` | `uv` | `[f32; 4]` | Normalized texture coordinates `[u0, v0, u1, v1]` |
| `32..48` | `color_a` | `[f32; 4]` | Primary RGBA color (solid fill, gradient start, image tint, or glyph color) |
| `48..64` | `color_b` | `[f32; 4]` | Secondary RGBA color (gradient end or border color) |
| `64..80` | `params` | `[f32; 4]` | `[kind, radius, border_width, extra]` selecting solid, gradient, image, or alpha-glyph shading |
