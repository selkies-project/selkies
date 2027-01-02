# Selkies Server

This document outlines the fundamental responsibilities and architecture of this server component, designed for real-time interactive streaming.

## Overview

This server provides the backend infrastructure for establishing and managing interactive streaming sessions. It caters to different client requirements and network environments with three streaming modes: direct streaming over WebSockets, the same over WebTransport (experimental), and WebRTC-based peer-to-peer connections.

## Core Responsibilities

1.  **Streaming Modes:**
    *   **WebRTC Mode:** Facilitates full peer-to-peer (P2P) interactive streaming. This mode manages the complete WebRTC lifecycle, including signaling, media transport negotiation (SRTP), and data channel communication for low-latency interaction.
    *   **WebSockets Streaming Mode:** Offers an alternative, server-relayed streaming approach. Media is streamed directly over WebSockets, supporting specialized, efficient protocols such as striped JPEG (akin to the `pixelflux` methodology). This mode is advantageous in scenarios where P2P WebRTC is constrained or a simpler, direct stream is preferred.
    *   **WebTransport Streaming Mode (experimental):** Carries the WebSockets session over QUIC, where a lost packet holds up one frame rather than everything sent after it. Pages whose browser or network does not carry it use the WebSocket.

2.  **WebRTC Connection Management (WebRTC Mode):**
    *   Handles Session Description Protocol (SDP) offer/answer exchanges.
    *   Manages Interactive Connectivity Establishment (ICE) candidate exchange for NAT traversal.
    *   Establishes secure media transport (SRTP) for audio and video.

3.  **Audio/Video Processing and Delivery:**
    *   Captures, encodes, and streams audio and video from the server.
    *   Captures and encodes media through the in-tree `pixelflux` (video) and `pcmflux` (audio) modules, supporting multiple encoders selected by name (e.g., `h264enc`).
    *   Delivers media via SRTP in WebRTC mode or custom WebSocket protocols (full-frame video, striped JPEG) in WebSockets and WebTransport modes.
    *   Supports dynamic adjustments to streaming parameters such as bitrate and framerate.

4.  **Remote Input Handling:**
    *   Receives and processes user input events (e.g., mouse, keyboard, clipboard) from the client, over the WebSocket, the WebTransport session, or a WebRTC data channel.
    *   Injects these inputs into the server's environment to enable remote control and interaction.

5.  **Dynamic RTC Configuration (WebRTC Mode):**
    *   Manages STUN/TURN server configurations crucial for robust NAT traversal in WebRTC.
    *   Supports fetching RTC configurations from multiple sources:
        *   Static JSON configuration files.
        *   External REST APIs.
        *   Dynamically generated credentials (e.g., HMAC-based for TURN).
        *   Cloud-provider TURN services.
    *   Includes mechanisms for periodic monitoring and updating of these configurations.

6.  **Session and Display Adaptation:**
    *   Supports dynamic resizing of the remote display to match the client's viewport dimensions.
    *   Manages DPI scaling and remote cursor state updates to ensure a consistent user experience.

7.  **Integrated Web Server & Signaling:**
    *   Provides an embedded HTTP/HTTPS server to:
        *   Serve client-side web application assets.
        *   Host the WebSocket endpoint necessary for WebRTC signaling.
    *   Supports basic authentication for access control to the web server and signaling endpoints.

8.  **System Monitoring and Metrics:**
    *   Collects and exposes key performance indicators (KPIs) and metrics, including:
        *   System resource utilization (CPU, memory).
        *   GPU performance (if applicable).
        *   WebRTC and streaming connection statistics.

9.  **Token-Based Authentication & Authorization:**
    *   Features an optional secure mode, enabled by setting a `master_token`.
    *   When enabled, it exposes a token-management API (`POST /api/tokens`) on the main streaming port, gated by the master token.
    *   Clients must present a valid token to establish a WebSocket connection: a token from the page's fragment as a WebSocket subprotocol, or `?token=...`.
    *   Assigns roles (e.g., `controller`, `viewer`) and properties (e.g., gamepad `slot`) to clients based on their token.
    *   Enforces permissions on the server-side, restricting actions that viewers can perform.
    *   Automatically disconnects clients if their token is revoked or its role changes.

### Token Management API

When secure mode is enabled (`SELKIES_MASTER_TOKEN` is set), the server exposes a token-management API on the main streaming port (default: 8080), gated by the master token. It is used to dynamically set and update the access tokens that clients can use to connect.

**Endpoint:** `POST /api/tokens`

**Authentication:** The request must include an `Authorization` header with the master token: `Authorization: Bearer <your-master-token>`

**Request Body:** A JSON object where each key is a unique access token string you create, and the value is a permissions object defining that token's capabilities.

**Permissions Object Fields:**
*   `"role"`: (String; a token without one is a viewer) Can be one of the following:
    *   `"controller"`: Full access. Can send keyboard, mouse, and all other input events (unless overridden by `mk_control`).
    *   `"viewer"`: Restricted access. Primarily for viewing the stream. Can be granted specific input rights via the `slot` or `mk_control` properties.
*   `"slot"`: (Integer, list of integers, or `null`, which is the default) Assigns input slots, primarily for gamepads.
    *   `null`: No specific input slot.
    *   `1` - `4`: Grants the user control over the specific virtual gamepad slot (Player 1 through Player 4).
    *   A list, such as `[3, 4]`: Grants several slots to one client, for several controllers in one browser. Its
        pads take them in the browser's order: its first pad drives the first slot listed, its second the next. With
        more pads than slots, the pad last used takes a slot.
*   `"mk_control"`: (Boolean, optional) Exclusive override for Mouse & Keyboard input.
    *   If `true` on **any** active token in the set, only that specific client processes mouse and keyboard events.
    *   If `false` or omitted on **all** active tokens, mouse and keyboard access defaults to clients with the `"controller"` role.

**Behavior:** When a valid request is received, the server replaces its entire set of active tokens with the new set provided in the payload. It then runs a reconciliation process:
1.  Clients with tokens not present in the new set are disconnected.
2.  Clients whose `role` changed are disconnected, and join again in the new role.
3.  Clients whose `slot` or `mk_control` changed are told so at once and stay connected.

**Example `curl` Command:**
```bash
curl -X POST http://localhost:8080/api/tokens \
-H "Authorization: Bearer my-secret-master-token" \
-H "Content-Type: application/json" \
-d '{
  "token-1": {"role": "controller", "slot": null, "mk_control": false},
  "token-2": {"role": "viewer", "slot": 1, "mk_control": true},
  "token-3": {"role": "viewer", "slot": [3, 4], "mk_control": false}
}'
```

## Technical Foundation

*   **Primary Language/Runtime:** Rust, on the `tokio` runtime for asynchronous operations and I/O handling.
*   **Media Framework:** Media capture and encoding are handled by the in-tree `pixelflux` (video) and `pcmflux` (audio) modules; WebRTC media transport is Selkies' own session layer (`crates/selkies-rtc`) over the sans-IO `rtc-*` crates of webrtc-rs.
*   **Communication Protocols:**
    *   WebRTC (SDP, ICE, SRTP, Data Channels) for P2P mode.
    *   WebSockets for signaling (WebRTC mode) and as a direct media transport (WebSockets streaming mode with custom protocols).
    *   WebTransport (QUIC, HTTP/3) as the same transport over UDP.
    *   HTTP/HTTPS for asset delivery and signaling endpoint.

## Server Settings

Every setting has a command-line flag (`--audio-enabled`) and an environment variable (`SELKIES_AUDIO_ENABLED`); the flag wins over the variable, and the variable over the default. The [Settings Reference](../../docs/settings.md) lists all of them with their defaults and says how a value narrows a setting for the clients or locks it. It is generated from `src/settings/table.rs`, which `selkies --help` prints too.

`--manual-resolution`, or a width or a height set with `--manual-width` and `--manual-height`, holds the display at one size for every client. A side that is not set is 1024 wide or 768 high.
