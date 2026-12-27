# Selkies Core API 

This document outlines the API for an external dashboard to interact with the client-side Selkies Core application. Interaction primarily occurs via the standard `window.postMessage` mechanism.

## Connection & Authentication Modes

Before interacting with the client via `postMessage`, it must first connect to the server. The client supports multiple modes for establishing its role and permissions, determined by the URL used to access the page.

### 1. Token Authentication Mode (Primary)
*   **URL Format:** `https://<server>/#token=<ACCESS_TOKEN>`, after a mode keyword when there is one (`/#display2-right&token=<ACCESS_TOKEN>`), or `https://<server>/?token=<ACCESS_TOKEN>`
*   **Behavior:** The token is sent to the server during the WebSocket handshake: as a subprotocol when it came in the fragment, which keeps it out of every request line, and as `?token=` when it came in the query. If valid, the server responds with the client's assigned role (e.g., `controller`, `viewer`), permissions, and controller `slot`. This mode takes precedence over legacy modes.

### 2. Legacy Hash & Multi-Monitor Modes
*   **URL Format:** `https://<server>/#<mode>` (e.g., `/#shared`, `/#player2`, `/#display2-right`)
*   **Behavior:** Used if the page carries no token. 
    *   `#shared` or `#playerX`: Assigns a specific controller slot or viewer role.
    *   `#displayN-<position>`: Configures the client to act as another monitor (`display2`, `display3`, ...) placed on `<position>` of the primary (or `duplicate` to mirror the primary display on Windows).

### URL Query Parameters

*   **`token`** — Access token for Token Authentication Mode (see above); a `token=` item in the fragment takes precedence.
*   **`display`** — The display the page streams, by number (`2`) or name (`display2`). A viewer is shown it while a controller streams it, and the primary otherwise.
*   **`view`** — `1` opens the page as a viewer.
*   **`offscreen_worker`** — `false` disables the worker video sink (see *Video Rendering* below), forcing main-thread rendering. Defaults to `true`, and only takes effect on browsers without a main-thread track generator (i.e. non-Chromium).
*   **`still_reuse`** — `true` lets Chromium share a decoded bitmap between consecutive identical small PNG tiles. Defaults to `false`.

### Trying bitmap reuse

Use a session that already sends lossless stills (`--video-lossless-still` with subsampled video and a supported capture source). Add `?still_reuse=true` before the URL fragment, or `&still_reuse=true` after existing query parameters, and reload. The video encoder, refresh budget, and wire format stay unchanged.

Consecutive PNGs of at most 2 KiB with identical dimensions and bytes share one bitmap within a refresh. Each position honors its own clears. The page skips draws for tiles a newer clear has invalidated completely and closes the bitmap after its last use. The remaining tiles appear together in refresh order.

---

## Video Rendering & Browser Support

The WebSocket client renders decoded H.264 frames through a zero-copy `<video>` sink wherever the browser provides a track generator, avoiding the per-frame 2D-canvas draw. Sink priority (standard first):

*   **`VideoTrackGenerator`** (standard; **Safari 18+**, and Firefox once it ships): the generator is `DedicatedWorker`-only, so the video worker constructs it, transfers its `MediaStreamTrack` back to the page for `<video>.srcObject`, and writes decoded frames to its writable.
*   **`MediaStreamTrackGenerator`** (Chromium; non-standard, main-thread): feeds a `<video>` element directly.
*   **OffscreenCanvas worker** (browsers with neither, e.g. current **Firefox**): decoded `VideoFrame`s are transferred to the same worker, which composites them on an `OffscreenCanvas`.

The worker paths are on by default and can be disabled with `?offscreen_worker=false` (forces main-thread rendering).

The H.264 decoder is configured from the profile/level parsed from the stream's actual SPS (on Chromium) rather than a heuristic guess. The client can also ask the server for a fresh keyframe (`REQUEST_KEYFRAME`), e.g. after its decoder is recreated. The server-rendered cursor is automatically restored after a tab is backgrounded and woken (both WebSocket and WebRTC modes).

Held keys are protected against loss: the client heartbeats each held key so the server can auto-release any key whose key-up was dropped, preventing stuck keys after network congestion or a tab switch. A shortcut's key whose key-up the OS or a window manager swallowed (Alt+S, a desktop shortcut) is released once its modifiers are up and the autorepeat a held key keeps giving does not come; a key held across a modifier tap (walking on W across a crouch on Control) keeps repeating, and stays held.

---

## 1. Window Messaging API (Dashboard -> Client)

The client listens for messages sent via `window.postMessage`. To ensure security, the client **only accepts messages from the same origin** (`event.origin === window.location.origin`).

All messages sent to the client must be JavaScript objects with a `type` property.

### Display & Resolution Controls

*   **`switchDisplay`**
    *   **Payload:** `{ type: 'switchDisplay', displayId: <string>, position?: <string> }` (`primary`, `display2`, ...; `left`, `right`, `up`, `down`, or `duplicate`)
    *   **Description:** Moves a controller's page to another display of a Windows host without leaving the page. The WebSocket client answers with `{ type: 'displayChanged', displayId: <string> }` once the server has moved it; the WebRTC client loads the page again.
*   **`setManualResolution`**
    *   **Payload:** `{ type: 'setManualResolution', width: <number>, height: <number> }`
    *   **Description:** Switches the client to manual resolution mode. Sends the new resolution to the server. *(Note: Ignored in shared/viewer mode).*
*   **`resetResolutionToWindow`**
    *   **Payload:** `{ type: 'resetResolutionToWindow' }`
    *   **Description:** Disables manual resolution mode and reverts to automatic resizing based on the browser window size. *(Note: Ignored in shared/viewer mode).*
*   **`setScaleLocally`**
    *   **Payload:** `{ type: 'setScaleLocally', value: <boolean> }`
    *   **Description:** When in manual resolution mode, `true` scales the video canvas locally to fit the container (letterboxing). `false` renders at exact pixel dimensions. *(Note: Ignored in shared/viewer mode).*
*   **`setUseCssScaling`**
    *   **Payload:** `{ type: 'setUseCssScaling', value: <boolean> }`
    *   **Description:** Toggles between CSS-based scaling and Canvas buffer pixel scaling based on Device Pixel Ratio (DPR).
*   **`setAntiAliasing`**
    *   **Payload:** `{ type: 'setAntiAliasing', value: <boolean> }`
    *   **Description:** Toggles canvas rendering between `auto` (smoothed) and `pixelated` (crisp edges).

### Media & Pipeline Controls

*   **`pipelineControl`**
    *   **Payload:** `{ type: 'pipelineControl', pipeline: <string>, enabled: <boolean> }`
    *   **Description:** Enables or disables specific media pipelines.
        *   `'video'`: Sends `START_VIDEO` / `STOP_VIDEO` to the server. *(Ignored in shared mode).*
        *   `'audio'`: Sends `START_AUDIO` / `STOP_AUDIO`. *(Ignored on secondary displays).*
        *   `'microphone'`: Toggles local microphone capture. *(Ignored in shared mode).*
*   **`setVolume`**
    *   **Payload:** `{ type: 'setVolume', value: <number> }` (0.0 to 1.0)
    *   **Description:** Adjusts the local audio playback volume via the Web Audio API GainNode.
*   **`setMute`**
    *   **Payload:** `{ type: 'setMute', value: <boolean> }`
    *   **Description:** Mutes (`true`) or unmutes (`false`) the local audio playback.
*   **`audioDeviceSelected`**
    *   **Payload:** `{ type: 'audioDeviceSelected', context: <string>, deviceId: <string> }`
    *   **Description:** Sets the preferred audio device. `context` can be `'input'` (microphone) or `'output'` (speakers).

### Input & Interaction Controls

*   **`gamepadControl`**
    *   **Payload:** `{ type: 'gamepadControl', enabled: <boolean> }`
    *   **Description:** Enables or disables gamepad input polling.
*   **`showVirtualKeyboard`**
    *   **Payload:** `{ type: 'showVirtualKeyboard' }`
    *   **Description:** Focuses a hidden input element to force mobile devices to display their OS virtual keyboard. *(Ignored in shared mode).* iOS raises its keyboard only for a focus made within the user's tap, which a message's own task is not: a button on the page calls `showVirtualKeyboard` from `lib/virtual-keyboard.ts` in its own click handler.
*   **`setUseBrowserCursors`**
    *   **Payload:** `{ type: 'setUseBrowserCursors', value: <boolean> }`
    *   **Description:** Toggles between using local browser cursors vs. server-rendered video cursors.
*   **`setRawPointerMotion`**
    *   **Payload:** `{ type: 'setRawPointerMotion', value: <boolean> }`
    *   **Description:** Whether pointer lock asks the browser for unaccelerated (raw) movement. Persisted as the user's `raw_pointer_motion` choice; a lock already held is switched in place where the engine allows it.
*   **`setMacCmdAsCtrl`**
    *   **Payload:** `{ type: 'setMacCmdAsCtrl', value: <boolean> }`
    *   **Description:** Whether a macOS Command chord is sent as its Control chord. Persisted as the user's `mac_cmd_as_ctrl` choice.
*   **`setMacCtrlClickAsRightClick`**
    *   **Payload:** `{ type: 'setMacCtrlClickAsRightClick', value: <boolean> }`
    *   **Description:** Whether a macOS Control-click is sent as a right click, with Control released, rather than as Control and the left button. Persisted as the user's `mac_ctrl_click_as_right_click` choice.
*   **`setKeyboardKeysOnly`**
    *   **Payload:** `{ type: 'setKeyboardKeysOnly', value: <boolean> }`
    *   **Description:** Whether the keyboard is taken as keys only, the overlay read-only so no text helper of the client desktop is offered a key. Persisted as the user's `keyboard_keys_only` choice.
*   **`setImePreedit`**
    *   **Payload:** `{ type: 'setImePreedit', value: 'remote' | 'page' }`
    *   **Description:** Where the text a client input method composes is shown before its commit: typed into the remote program as keys (`remote`), or in a box on the page with only the commit sent (`page`). Persisted as the user's `ime_preedit` choice.
*   **`setMacOptionAsAlt`**
    *   **Payload:** `{ type: 'setMacOptionAsAlt', value: <boolean> }`
    *   **Description:** Whether a macOS Option key is sent as `Alt_L`/`Alt_R` so Option chords reach the session as Alt shortcuts instead of level-3 composition. Persisted as the user's `mac_option_as_alt` choice.
*   **`setMediaKeys`**
    *   **Payload:** `{ type: 'setMediaKeys', value: <boolean> }`
    *   **Description:** Whether the page holds the client's media keys for the session's current media player, through the browser's Media Session. Persisted as the user's `media_keys` choice.
*   **`setMediaArtwork`**
    *   **Payload:** `{ type: 'setMediaArtwork', value: <boolean> }`
    *   **Description:** Whether the page shows the artwork of what plays, which the server reads once the page asks for it: while a media player panel is open (`mediaPanelOpen`) or the page holds the media keys. Persisted as the user's `media_artwork` choice.
*   **`mediaControl`**
    *   **Payload:** `{ type: 'mediaControl', action: <string>, value?: <string | number | boolean> }`
    *   **Description:** Acts on the session's current media player: `play`, `pause`, `stop`, `next`, `previous`, `seek` (seconds), `shuffle` (a boolean), `repeat` (`none`, `track`, or `playlist`), `volume` (0 to 1), or `pick` (a player's id, or empty for the automatic choice). The core tells the player on the `mediaPlayer` message, `{ type: 'mediaPlayer', player: <PlayerState | null>, players: <PlayerChoice[]> }` (`lib/media-player.ts`). Both are the primary display's controllers' alone: a viewer is told of no player, and its actions are refused.
*   **`mediaPanelOpen`**
    *   **Payload:** `{ type: 'mediaPanelOpen', open: <boolean> }`
    *   **Description:** Whether a media player panel is on screen, which has the page ask for the artwork of what plays. A dashboard says it as the panel opens and closes, and again with each `mediaPlayer` message while it is open, since the core may have started after it.
*   **`setMidi`**
    *   **Payload:** `{ type: 'setMidi', value: <boolean> }`
    *   **Description:** Whether the page hands the client's MIDI devices to the session, for which the browser asks the user. Persisted as the user's `midi_enabled` choice; the `midi` of `pipelineStatusUpdate` says whether the page has them.
*   **`touchinput:trackpad` / `touchinput:touch`**
    *   **Payload:** `{ type: 'touchinput:trackpad' }` or `{ type: 'touchinput:touch' }`
    *   **Description:** Switches touch interaction between relative trackpad mode and absolute touch mode.

### System & Settings

*   **`settings`**
    *   **Payload:** `{ type: 'settings', settings: <object>, derived?: <string[]> }`
    *   **Description:** Applies core stream settings and propagates them to the server. Every setting is taken as the user's pick, which a page beside a display's owner changes the display by, but those `derived` names, which the dashboard worked out itself.
    *   **Supported `settings` properties:**
        *   `framerate` (Number): Target FPS (e.g., 60).
        *   `rate_control_mode` (String): `'crf'` or `'cbr'`.
        *   `video_bitrate` (Number): Target bitrate in kbps (used if CBR; e.g. `8000` for 8 Mbps).
        *   `video_crf` (Number): Constant Rate Factor for H.264 (used if CRF).
        *   `encoder` (String): Video encoder (e.g., `'h264enc'`, `'av1enc'`, `'jpeg'`).
        *   `audio_bitrate` (Number): Audio bitrate in bps (e.g., 320000).
        *   `audio_codec` (String): `opus` or `pcm`.
        *   `audio_target_buffer_ms` (Number): How much sound the player aims to keep buffered, in milliseconds. Up to 10 it is the length of one audio packet, which the server is asked for and every page of the display shares. Over that it is what this page's player aims to hold in reserve, and the server is only asked for its longest packets up to 10 ms.
        *   `audio_low_latency_hint` (Boolean): Ask the browser for its smallest audio output buffer. This page's own; its playback is rebuilt.
        *   `scaling_dpi` (Number): Custom DPI scaling for the remote desktop.
        *   `enable_binary_clipboard` (Boolean): Enables image (binary) copy/pasting. The matching `clipboard_in_enabled` / `clipboard_out_enabled` flags toggle paste-into-session and copy-from-session.
        *   *Advanced Toggles:* `use_cpu`, `cpu_encode_threading`, `video_fullcolor`, `video_10bit`, `video_streaming_mode`, `jpeg_quality`, `use_paint_over_quality`.
*   **`clipboardUpdateFromUI`**
    *   **Payload:** `{ type: 'clipboardUpdateFromUI', text: <string> }`
    *   **Description:** Sends text from the local UI to the remote server's clipboard. *(Ignored in shared mode).*
*   **`command`**
    *   **Payload:** `{ type: 'command', value: <string> }`
    *   **Description:** Sends a raw arbitrary command string to the server via WebSocket. *(Ignored in shared mode).*
*   **`getStats`**
    *   **Payload:** `{ type: 'getStats' }`
    *   **Description:** Requests the client to immediately compile and post a `stats` message back to the dashboard.
*   **`sidebarVisibilityChanged`**
    *   **Payload:** `{ type: 'sidebarVisibilityChanged', isOpen: <boolean> }`
    *   **Description:** Notifies the client whether the dashboard sidebar is open. Accepted as an informational signal; the CPU saving itself comes from the dashboard side — the stock dashboards skip their stats rendering while the sidebar is closed, and an external dashboard should do the same (e.g. stop polling `getStats`).

---

## 2. Client State & Statistics (Client -> Dashboard)

The client pushes state changes and telemetry back to the parent window (`window.parent.postMessage`). 

### Core Telemetry & Status Messages

*   **`stats`**
    *   **Payload:** `{ type: 'stats', data: <object> }`
    *   **Description:** Sent in response to a `getStats` message. Contains complete telemetry:
        *   `clientFps`: Client-side rendering frames per second.
        *   `audioBuffer` / `videoBuffer`: Current frames queued in the WebCodecs/AudioWorklet buffers.
        *   `gpu` / `cpu` / `network`: Server-reported hardware and network statistics.
        *   `isVideoPipelineActive`, `isAudioPipelineActive`, `isMicrophoneActive`: Current pipeline states.
        *   `encoderName`: The actively negotiated video encoder.
*   **`pipelineStatusUpdate`**
    *   **Payload:** `{ type: 'pipelineStatusUpdate', video?: <boolean>, audio?: <boolean>, microphone?: <boolean>, gamepad?: <boolean>, midi?: <boolean> }`
    *   **Description:** Sent whenever a media pipeline starts, stops, or errors out. Use this to keep UI toggle buttons in sync.
*   **`sidebarButtonStatusUpdate`**
    *   **Payload:** `{ type: 'sidebarButtonStatusUpdate', video: <boolean>, audio: <boolean>, microphone: <boolean>, gamepad: <boolean>, midi: <boolean> }`
    *   **Description:** Similar to `pipelineStatusUpdate`, explicitly formatted for updating external UI buttons.
*   **`clientRoleUpdate`**
    *   **Payload:** `{ type: 'clientRoleUpdate', role: <string> }`
    *   **Description:** Sent when the server authenticates the user and assigns a role (`'controller'`, `'viewer'`).
*   **`trackpadModeUpdate`**
    *   **Payload:** `{ type: 'trackpadModeUpdate', enabled: <boolean> }`
    *   **Description:** Sent on connection to sync the UI with the client's current trackpad mode state.

### Server Config & Clipboard

*   **`serverSettings`**
    *   **Payload:** `{ type: 'serverSettings', payload: <object> }`
    *   **Description:** Fired when the server pushes its configuration/settings constraints down to the client.
*   **`displaysUpdate`**
    *   **Payload:** `{ type: 'displaysUpdate', displays: <array> }`
    *   **Description:** Fired when the server says which displays the session has (`primary`, `display2`, ...): when the page connects, and as one is opened or closed. How many it may have is `max_displays` in `serverSettings`.
*   **`systemApps`**
    *   **Payload:** `{ type: 'systemApps', apps: <array> }`
    *   **Description:** Fired when the server sends a list of available applications.
*   **`clipboardContentUpdate`**
    *   **Payload:** `{ type: 'clipboardContentUpdate', text: <string> }`
    *   **Description:** Sent when the client receives new clipboard content from the server. If the payload was an image (binary clipboard), the text will read `"Image (mime/type) received from session and copied to clipboard."`
    *   **Note:** On `Ctrl/Cmd + C` the client sends a `REQUEST_CLIPBOARD` message to fetch the server's current clipboard, so copy-from-session reflects the latest server contents. Large contents and file paths (base64-encoded) are transferred in multiple parts automatically.

### File Uploads
*   **`fileUpload`**
    *   **Description:** Sent during file uploads (drag-and-drop or file input) to report upload progress.
    *   **Payload Variants:**
        *   **Start:** `{ type: 'fileUpload', payload: { status: 'start', fileName: <string>, fileSize: <number> } }`
        *   **Progress:** `{ type: 'fileUpload', payload: { status: 'progress', fileName: <string>, progress: <number (0-100)>, fileSize: <number> } }`
        *   **End:** `{ type: 'fileUpload', payload: { status: 'end', fileName: <string>, fileSize: <number> } }`
        *   **Error:** `{ type: 'fileUpload', payload: { status: 'error', fileName: <string>, message: <string> } }`

---

## 3. Replicating UI Interactions

An external dashboard needs to implement the following to fully control the iframe:

1.  **Settings Controls:** Use the `settings` message type to send changes for bitrate, framerate, encoder, etc.
2.  **Pipeline Toggles:** Use the `pipelineControl` message to toggle Video, Audio, and Microphone pipelines. Listen for `pipelineStatusUpdate` to ensure buttons reflect the actual state.
3.  **Gamepad Toggle:** Use `gamepadControl` to toggle gamepad input polling.
4.  **Resolution Control:**
    *   Implement inputs for manual width/height and send `setManualResolution`.
    *   Implement a checkbox for "Scale Locally" and send `setScaleLocally`.
    *   Implement a "Reset" button sending `resetResolutionToWindow`.
5.  **Stats Display:** Send a `getStats` message on a timer (e.g., every 1 second) and listen for the `stats` response event to populate your dashboard charts/metrics. Only poll while your stats UI is visible — the client also exposes rolling telemetry on `window` globals (`window.system_stats`, `window.gpu_stats`, `window.network_stats`, `window.fps`), which is what the stock dashboards read.
6.  **Server Clipboard:**
    *   Display text received via the `clipboardContentUpdate` message.
    *   Allow editing and send changes back using the `clipboardUpdateFromUI` message.
7.  **File Upload:**
    *   Implement a file input button. When clicked, dispatch a `CustomEvent('requestFileUpload')` on the client's `window` object (`window.dispatchEvent(new CustomEvent('requestFileUpload'))`). This triggers the client's hidden file input. A dashboard browsing a folder names it in the event's detail (`new CustomEvent('requestFileUpload', { detail: { directory: 'Documents/reports' } })`), and the picked files go there instead of the file-manager root.
    *   Listen for `fileUpload` messages to display upload progress bars.
8.  **Audio Device Selection:**
    *   Query `navigator.mediaDevices.enumerateDevices()` in the dashboard.
    *   Populate dropdowns for audio input and output devices.
    *   On selection change, send the `audioDeviceSelected` message with the appropriate `context` ('input' or 'output') and `deviceId`.
