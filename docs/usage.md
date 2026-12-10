---
title: Usage
description: Keyboard shortcuts, clipboard, file transfers, the microphone and webcam uplinks, and the command-line options and environment variables.
---

## Shortcuts

**Fullscreen: `Control + Shift + F` or the Fullscreen Button**

**Gaming Mode (fullscreen with the pointer and keyboard held): `Control + Shift + X` or the Gaming Mode Button**

**Remote (Game) Cursor Lock: `Control + Shift + Left Click`**

**Open Side Menu: `Control + Shift + M` or the Side Menu Button**

**On-Screen Touch Gamepad: `Control + Shift + G`**

Fullscreen mode is available with the shortcut `Control + Shift + F`, or by pressing the fullscreen button in the side menu. It leaves the pointer and the keyboard to the browser, so the side menu and its button stay usable, and `Escape` leaves it.

Gaming mode, on `Control + Shift + X` or the gaming mode button, fullscreens the session and holds the pointer and the keyboard as well, so a game receives `Escape`, `Alt + Tab`, the browser's own shortcuts such as `Control + W`, and raw pointer motion instead of the browser. The dashboard folds away for it. The same chord leaves it, as does `Escape` held for at least two seconds, because a locked keyboard delivers a short press to the session instead. Chromium-based browsers hold the keyboard through the Keyboard Lock API. Firefox and Safari hold it for a fullscreen asked for with a keyboard lock, which gaming mode asks for whether it starts the fullscreen or finds one already open; a version without that option leaves `Escape` to the browser. Brave has the Keyboard Lock API but its Shields block it by default as part of fingerprinting protection, so a single `Escape` leaves gaming mode there until the site's Shields allow the keyboard API. The client says so when it enters gaming mode without a keyboard lock. A game inside a nested `kwin_wayland` (the KDE image on the Wayland backend) turns with the mouse like any other: KWin makes the capture compositor's pointer absolute, so each locked delta is delivered through its `org_kde_kwin_fake_input` device instead, which KWin advertises while `KWIN_WAYLAND_NO_PERMISSION_CHECKS` is in its environment, as the KDE image sets it.

The cursor can be locked into the web interface using `Control + Shift + Left Click` in web browsers supporting the Pointer Lock API. Press `Escape` to exit this remote cursor mode. This remote cursor capability is useful for most games or graphics applications where the cursor must be confined to the remote screen. The lock is the page's, the pointer the whole desktop's: locked movement moves the one remote pointer, bounded by the extended desktop rather than by the page's own display, so with a second display open it crosses onto that page's stream, and the cursor is drawn into whichever display's stream it stands on.

Locked movement is relayed to the remote desktop as-is, so the only acceleration applied to it is your own machine's. The client asks the browser for raw mouse movement to leave that curve out, which is what games and 3D applications expect; browsers offer it on Windows, and refuse it on Linux and Android, where locked movement keeps the local acceleration curve. macOS offers it too but is not asked by default, because its curve is what carries a slow hand across the remote screen and the client has nothing to put in its place, which makes the pointer feel heavy. The **Raw pointer motion** toggle in the screen settings decides either way, on any platform; the choice is kept per browser, and `--raw-pointer-motion` sets the deployment's default or locks it.

The side menu is available by clicking the small button on the right side of the interface, or by using the shortcut `Control + Shift + M`; gaming mode is the one mode that hides both.

`Control + Shift + G` toggles the on-screen touch gamepad overlay (the [Universal Touch Gamepad](components/web-client.md#universal-touch-gamepad)), which is also available from the side menu.

These chords are taken by the client before the session sees them, which collides with an application inside the session that binds the same ones. The shortcuts section of the side menu has a switch that hands every one of them to the session instead; the side menu's own buttons still reach each function, and pressing Escape three times still leaves gaming mode. `--keyboard-shortcuts` sets the starting position for every client and can be locked.

## Touch

On a touch screen the stream takes the fingers in one of two modes, switched with the trackpad button in the side menu.

**Direct touch**, the default, puts the pointer under the finger: a tap clicks there, a drag holds the left button, and a long press right-clicks. Two fingers scroll by the distance they travel, the content following them, and pinching them zooms, which reaches the session as `Control` with the scroll wheel, the way desktop applications take a zoom.

**Trackpad mode** turns the screen into a laptop touchpad. One finger moves the pointer from wherever it is, and a tap clicks as the finger lifts; touching again right after the tap turns that click into a drag, or, lifted again without moving, into a double click. Two fingers scroll and pinch as in direct touch, a two-finger tap right-clicks, as does a finger held still for three quarters of a second and then lifted, and a three-finger tap middle-clicks. When a gesture of several fingers ends with one of them still down, that finger goes on moving the pointer.

A laptop touchpad's own pinch, which browsers deliver as a scroll with `Control` held, reaches the session the same way.

In trackpad mode the pointer moves as far as the finger travels while it moves slowly, for aiming, and up to three times as far the faster it moves, so a flick crosses the desktop. The trackpad speed picker, shown with the touch controls while trackpad mode is on, scales both, and the browser keeps the pick.

The page draws the pointer in trackpad mode itself, where the session reports it and moved on at once by the finger's travel, so it follows the finger without waiting for the video, and moving it adds nothing to the video. A session that cannot report its pointer, such as a capture of another compositor, draws it into the video instead.

Beside the soft `Ctrl`, `Alt`, `Win`, `Tab`, and `Esc` keys, **More keys** opens a palette with what a phone's keyboard lacks: the function keys, the arrows, Home, End, Page Up and Page Down, Insert and Delete, and the chords `Alt+Tab`, `Alt+F4`, `Ctrl+Alt+Del`, and `Ctrl+Shift+Esc`. A chord written into its field as modifiers and a key joined by `+`, like `Ctrl+Shift+T`, is added to the palette and kept by the browser. A key or chord pressed while a soft modifier is held goes out with that modifier too.

## Clipboard

Clipboard synchronization works in both directions and is supported across Chromium, Firefox, and Safari (a valid HTTPS context, or `localhost`, is still required by browsers).

- **Paste into the session:** `Control + V` (`Command + V` on macOS) sends your local clipboard to the remote session.
- **Copy from the session:** `Control + C` (`Command + C` on macOS) reads the remote session's current clipboard back to your browser. On Firefox and Safari the client requests the latest server clipboard and writes it once it arrives, falling back to a synchronous copy when the browser blocks the asynchronous clipboard API.

Image (binary) clipboard contents can also be transferred when binary clipboard support is enabled (see `enable_binary_clipboard`). Larger contents are sent in multiple parts automatically. The side menu's clipboard section also has **Upload Image**, which puts a picture file on the session's clipboard without touching your local one; a JPEG, WebP, or other format is offered to the session's applications as PNG as well, since that is the image type most of them paste.

Formatted content keeps its formatting. A copy that carries markup travels with the plain text its source wrote for it, so pasting into a rich editor keeps the styling and pasting into a terminal or a plain field gets the text rather than a rendering of the markup. Content leaving the session keeps its formatting whatever else is set; sending formatted content from the browser reads the clipboard the same way images are read, so that direction follows `enable_binary_clipboard` and falls back to plain text when it is off.

The side menu's clipboard section carries three switches. **Send to session** and **Receive from session** each turn one direction off for this browser, within whatever `--enable-clipboard` already allows; a direction the server refuses is not offered at all. **Seamless** is what makes the clipboard follow every copy on either side by itself. Turned off, nothing moves automatically and the clipboard box in that same section becomes the deliberate path in both directions, which suits a session whose content should not follow the user out of it by accident. `--clipboard-seamless` sets the starting position for every client and can be locked.

Clipboard behavior is controlled by the server option `SELKIES_ENABLE_CLIPBOARD`/`--enable-clipboard`, which takes `true` (both directions), `in` (paste into session only), `out` (copy from session only), or `false`, plus `SELKIES_ENABLE_BINARY_CLIPBOARD`/`--enable-binary-clipboard` for the image clipboard. The client settings `clipboard_in_enabled` and `clipboard_out_enabled` are derived from that policy and can be toggled per browser within it.

## File Transfers

The side menu's files section uploads files into the session and browses the same directory for downloads. Both directions are on by default; `--file-transfers` (`SELKIES_FILE_TRANSFERS`) narrows them to `upload`, to `download`, or to `none`, and a read-only viewer is refused both whatever the setting says.

`--file-manager-path` (`FILE_MANAGER_PATH`, default `~/Desktop`) is the directory both directions use, created at startup when missing. Transfers in either direction are paced against the video stream so a large one does not stall the session, measured end to end; `--file-transfer-limit-mbps` adds a fixed cap on top for operators who want one. An upload is held to its pace through the receive window of the socket it arrives on, so a reverse proxy in front must pass request bodies through as they arrive: one that buffers them takes each upload at the client's full uplink rate before Selkies sees any of it, and the upload then crowds out the session's own traffic on that link. nginx buffers request bodies by default; set `proxy_request_buffering off;` where it proxies Selkies. That window is no larger than the host lets a process size a receive buffer (`net.core.rmem_max`, 212992 bytes by default), so an upload moves at most that much per round trip, about 17 Mbit/s over 100 ms: raise the limit on the host (`sysctl -w net.core.rmem_max=4194304`) where clients upload over fast links with long round trips.

The Wish dashboard's file manager lists the directory one folder at a time, makes new folders where uploads are allowed, and downloads a whole folder as one zip archive. The archive is packed in full before it is sent and carries the folder's regular files only (links, pipes, and devices are left out); a folder over 8 GiB or 100,000 files is refused rather than packed, and one of more than 50,000 entries is not listed. A symbolic link leading out of the directory is listed as the link itself, and neither listed through nor served.

## Printing

The session has a printer named **Selkies** by default (configurable with `--print-queue-name`), and a document printed to it opens in the browser's own print dialog, ready for whatever printer the browser can reach. Each printed document also appears in the side menu's printing section, which opens with the first one, where it can be printed again or saved as a PDF; its **Print automatically** switch is what opens the dialog on arrival, and off it leaves the documents in the list. A browser that does not show a PDF in a frame leaves every document in the list too, where **Save** hands over the file. No mobile browser prints a PDF from a frame, so on a phone or tablet each document also raises a notice with its name and an **Open** link that hands it to a new tab, where the browser's own viewer prints or saves it; the notice stays until the link is tapped or it is closed, the section there offers **Save** alone, and since a tab opens only from a tap, nothing prints automatically.

Selkies runs the queue itself, as the session user, from a CUPS scheduler installed on the host: `cups-daemon` with the `cups-filters` chain, which turns whatever an application prints into a PDF. The scheduler keeps its state under the runtime directory, needs nothing under `/etc/cups` and no privilege, runs a host's scheduler as a copy of the program (a release bundle's own runs in place) so the confinement a distribution gives its system scheduler, written for the system's own directories, does not apply (so the program has to be readable by the session user: Arch installs `cupsd` for root alone, which the Arch package's pacman hook opens, and the log names it and its mode when that is what stands in the way), and listens on `$XDG_RUNTIME_DIR/selkies-cups/cups.sock`; the containers point the session's `CUPS_SERVER` there unless the operator set it already, so one naming a network scheduler keeps the applications on that server and leaves the Selkies queue unused, and a session started any other way sets that variable for its applications the way it sets `DISPLAY`. Without a scheduler on the host there is no queue, but a PDF placed in the spool by any other means is handed over the same way.

`--printing-enabled=false` (`SELKIES_PRINTING_ENABLED`) turns the feature off: no queue, no documents handed over. `--print-spool-path` (`SELKIES_PRINT_SPOOL_PATH`, default `$XDG_STATE_HOME/selkies/print`, or `~/.local/state/selkies/print` where `XDG_STATE_HOME` is unset) is the directory the queue writes finished jobs into as PDFs. `--print-queue-name` (`SELKIES_PRINT_QUEUE_NAME`, default `Selkies`) sets the queue's CUPS name (spaces become hyphens) and the description shown in print dialogs. The queue prints on A4 unless the server's environment sets `PAPERSIZE` to another size the queue offers, such as `letter`; the host's `/etc/papersize` and locale are not read. A document leaves the spool once the page has taken it, so the spool holds what has not reached a browser yet, and a page that connects later gets it then. Documents go to the page that holds the session; a shared viewer receives none.

## Audit Trail

`--audit-webhook-url` (`SELKIES_AUDIT_WEBHOOK_URL`) POSTs one JSON object to a collector for every clipboard transfer, file upload, file download, and printed document handed over, every page that connects and leaves, every recording, and every screenshot, for deployments that have to produce a record of what moved. Metadata only: the content is never sent, and neither is anything identifying the client, since Selkies has no first-class user of its own. Nothing is sent without a URL. `--audit-webhook-token` adds an `Authorization: Bearer` header a proxy in front of the collector can check, and `--audit-webhook-timeout` bounds one POST; the URL is used as given, so a collector anywhere but this host wants `https://`.

| `event` | Fields | Recorded when |
| --- | --- | --- |
| `clipboard.send` | `mime_type`, `size_bytes` | the session's clipboard goes out to the clients |
| `clipboard.receive` | `mime_type`, `size_bytes`, `multipart` | a client's clipboard is written into the session |
| `file.upload.end` | `filename`, `size_bytes` | an upload lands in the file-manager directory |
| `file.upload.error` | `filename`, `error` | an upload is refused or fails, `filename` as the client asked for it |
| `file.download` | `filename`, `size_bytes`, `partial` | a file went out of the file-manager directory whole, or the range of it a client asked for (`partial`), with the bytes served; a download the client stopped early is not recorded; a folder's archive is recorded under the folder's path |
| `file.mkdir` | `filename` | a folder is made in the file-manager directory |
| `print.document` | `filename`, `size_bytes`, `partial` | a printed document went out of the print spool to a page, on the same terms as `file.download` |
| `session.connect` | `transport`, `role`, `slot` | a page's connection is accepted on either transport |
| `session.disconnect` | `transport`, `role`, `slot`, `duration_s` | that connection ends, however it ends |
| `recording.start` | `filename` | a recording starts through the operator API |
| `recording.stop` | `filename`, `size_bytes`, `duration_s`, `frames`, `files` | it is stopped and its files are whole: `filename` is the first file and the figures the sums over `files`, one entry per file with its `filename`, `display`, `size_bytes`, `duration_s`, `frames`, `width`, and `height` |
| `screenshot` | `display`, `size_bytes`, `role` | a screenshot went out through `/api/screenshot`, `display` as the request named it (`primary` when it named none) and `role` the credential's, `viewer` or `controller`; a refused one is not recorded |
| `capture.demand` | `subject`, `action`, `reader` | under a `demand` webcam or microphone policy, a page is asked for (`ask`) or released from (`release`) its `webcam` or `microphone`, with what the sink named as reading the device |

Every object also carries `ts`, an RFC 3339 UTC timestamp with milliseconds taken when the transfer happened, and both transports emit the same objects. An event costs the session an enqueue and nothing else: one task delivers the queue in order over a single keep-alive connection, so a collector that is slow or down never paces the stream. The queue holds 1024 events and drops what overflows, a POST that fails drops its event with no retry, and each outage is logged once.

## Session Sharing

The side menu's sharing section hands out links to the running session. Each one is the page's own address with a fragment on the end, and it carries no credential of its own — whatever already guards the page (HTTP Basic authentication, a reverse proxy) guards the link too, so treat a copied link as one:

| Link | Fragment | What the holder can do |
| --- | --- | --- |
| Viewer | `#shared` | watch the session; no keyboard, mouse, or gamepad |
| Player 2, 3, and 4 | `#player2`, `#player3`, `#player4` | watch, and drive the gamepad in that slot |

Input authority is enforced on the server rather than in the page, so a modified client cannot exceed its role: a viewer's keyboard, mouse, and settings messages are refused whatever it sends, and its gamepad messages are refused unless they drive the slot its own link carries — a `#shared` viewer holds none and drives no gamepad at all.

A second page on the session's own address, in another tab or browser, joins as a controller beside the first rather than taking the session over: both stream and both drive input, while the first keeps the display's size and density as long as its tab shows and its user is at work. The second page starts on the stream settings the first streams with, whatever it has stored, and a stream setting picked in either page's menus applies to both, as long as both hold full permissions; what a page changes on its own, such as the frame rate it follows from its screen, stays with the first. So does the first page's stream: the second page's audio toggle and hidden tab stop only its own audio and video, and its link or decoder does not pull the first page's stream down. A page keeps the display's settings for its tab and its reloads, while a new tab or a later visit starts from its own picks. Once the first page's tab has been hidden for a second, as when a phone is put away, the page beside it that last showed or was used takes the display over at its own window size, as long as it holds full permissions; the first page stays connected beside it, and takes the display back once that page is hidden in turn while its own shows. A page beside the first that its user acts through, with a key, a click, a touch, or a pointer move, takes the display over the same way once the first has gone three seconds without its own user's input, and the first takes it back the same way, so moving from one device to another takes the display along, with no page disconnected. This holds between pages of the same session token, or of none; a page opened with another token, as a collaborator's, stays beside the first. Once the first page closes, the oldest page beside it that holds full permissions takes the display over with full control, at its own window size. A page reloaded in its tab takes its own place back.

Every page streams from the one encoder its display has, and a page that does not hold the display, a viewer, a player, or a page beside the first, is sent what its own link carries. On a link narrower than the stream it plays at a lower frame rate a few frames behind rather than stalling. The encoder predicts past the frames that page was not sent, so the stream the other pages see carries no key frame for it. Over WebSockets, H.264 on the CPU and H.264 or H.265 through VA-API keep a single reference frame, which every page decodes faster, while one page streams the display, and take their encoder's own depth once a second page joins, on the key frame that page starts from (through VA-API the capture restarts for it); x264 (the CPU's H.264 in the default build) also takes it, on a key frame, once a link narrower than the stream has the one page left frames, so the frames that link carries go on predicting from the last the page got rather than each coming as a key frame, and gives it back, on another key frame, once the link has kept up for ten seconds and the stream is no longer held below its bitrate, or at a constant quality below what its last ten to twenty seconds asked for, to fit the link. While x264 keeps that depth and the link is busy, the frame that predicts past five frames the page was not sent goes all the same, one at a time, unless the link cannot carry the newest frame already on its way in time, or would take five frames or longer to carry that frame, so the frames left out while a key frame crosses are bridged rather than answered with another key frame. Where key frames come one after another anyway, it goes at most once every three seconds, and the frames left out that only a key frame can answer are reported once the link has nothing on its way, or after a second at most, so each key frame goes out alone and the server reads the link's longer round trip from them, which ends the run of key frames. The depth stays until the stream next restarts, as for a changed encoder setting, or on the CPU until the display next resizes. The server also tells the encoder which frames every page holds. NVENC, VA-API's H.264 and H.265 on AMD's radeonsi driver, libvpx's VP8 and VP9, SVT-AV1 4.2 or later at a constant bitrate, and OpenH264 (the CPU's H.264 in a build without GPL code) keep the newest of their long-term references every page holds, so even a link carrying too little of the stream to keep up is resynced from it rather than with a key frame; elsewhere, as with x264 (the CPU's H.264 in the default build), such a link is answered with a key frame, at most once a second. Where the encoder cannot say which frame each one predicts from (H.265 on the CPU; AV1 on the CPU at a constant quality, or before SVT-AV1 4.2; H.264 and H.265 through VA-API on a driver that takes no slice headers from the encoder, and AV1 on one that takes no picture headers; H.264 and AV1 on a Tegra; a stateful V4L2 encoder), such a page skips ahead to the next key frame instead.

`--enable-sharing=false` (`SELKIES_ENABLE_SHARING`) turns the feature off, and one page then holds the session: a second one takes it over instead of joining. `--enable-shared` and `--enable-player2` through `--enable-player4` drop individual links, and `--ui-sidebar-show-sharing=false` hides the section while leaving the links working.

These fragments apply when the server has no master token. Under [Secure Mode](secure-mode.md) a client presents a provisioned session token that carries its own role and gamepad slot, and the sharing fragments are ignored. A copied link carries no token, the sharer's own included, so each holder needs a token of their own, which follows the fragment after `&token=`. A viewer's page has no menu; it shows the touch gamepad's button while its token holds a gamepad slot (on a touch screen, and not while a physical gamepad is in use) and the on-screen keyboard's button while it holds keyboard and mouse input (until a physical keyboard is used), each added and removed as a new token table changes what it holds.

## Operator API

Every control endpoint lives under `/api`, behind the same credentials as the rest of the API: the login or session token a page holds, or the master token for a deployment that automates the session from outside. A change to the session is refused to view-only credentials; reading is not.

| Endpoint | What it does |
| --- | --- |
| `GET /api/sessions` | The pages connected to the active transport: `id`, `transport`, `role`, `slot`, `display`, `connected_at`, and `rtt_ms`, the round trip the page's own reports carry, `null` before the first one |
| `DELETE /api/sessions/<id>` | Closes that page's connection |
| `GET /api/session` | The session's mode under `--wm`: `desktop` (the shell runs), `switchable` (the window manager's menus offer the switch), `server_switch` (this route may switch it), and `application` (whether what the `autostart` file started runs, `null` without one). A 404 where no window manager runs |
| `POST /api/session` | Switches to the desktop or to the application alone, the body `{"desktop": true}` or `{"desktop": false}`, through the window manager as its menus switch, and answers the mode as `GET` does. The master token switches whatever `--session-switch` says, a controller only where the menus offer the switch; a locked `--desktop` or a missing shell is a 409. The switch is not kept: the next session starts in the image's mode or the user's own kept choice |
| `GET /api/recording` | The recording under way, or the last one: `active`, `path` (its first file), `frames`, `audio_frames`, and `bytes` (the sums over its files), `duration_s`, `width` and `height` (the primary's latest picture), `files`, and `error` when it failed. `files` lists every file written, the primary's first: its `path`, `display`, `start_s` (where it starts in the recording), `frames`, `audio_frames`, `bytes`, `duration_s`, `width`, and `height` |
| `POST /api/recording` | Starts a recording. A JSON body may name a `path`, ending in `.mp4` in any case of the letters (a 400 otherwise, before anything is made); a relative one lands in the file-manager directory, and no body at all names a timestamped file there, where the files section then offers it for download. A recording never writes over a file: where the name is taken it is made at the first free one, `-2`, `-3` before the extension (`take.mp4`, then `take-2.mp4`), the name its `path`, its `files`, and the audit trail give. On Wayland a body's `display` (the screenshot's names) records that display alone, into the named path with the audio, and one the compositor does not have is a 404. One recording at a time: a second start is a conflict |
| `DELETE /api/recording` | Stops it and reports its finished files |
| `GET /api/screenshot?display=<name>` | A PNG of that display, the primary when unnamed. On X11 the root, which holds every display, with the cursor drawn in; on Wayland the output, with the cursor where the stream draws it into the picture. A display pixelflux does not know is a 404; a screenshot it is too busy for, or that timed out, is a 503 with `Retry-After` |
| `GET /api/diagnostics` | Controller-only redacted JSON diagnostics bundle for bug reports: server version, native libraries, effective settings (tokens, passwords, TURN credentials, and TURN/STUN addresses redacted), cached GPU/encoder probe, per-display `stream_info` and `stream_stats`, host stats, and a bounded server-log tail (included only for the master/operator token when secure mode is active). View-only credentials are refused (`403`) |

### Session diagnostics

To gather a diagnostics bundle for a bug report, open the side menu (or floating stats panel) as a controller and select **Copy diagnostics**. The dashboard combines `GET /api/diagnostics` with the browser's decoder probe results, chosen codec, transport statistics (WebSockets RTT/hold state or WebRTC `getStats` figures without raw IP addresses), recent `stream_stats` samples, and recent console warnings/errors, and displays the redacted JSON bundle for review before you copy or download it. View-only sessions cannot access server diagnostics.

Under `--wm` the server also writes the environment it starts the session's programs in (its display sockets, session bus, and device interposers) to `$XDG_RUNTIME_DIR/selkies-session-env.json`, a JSON object readable by the session user alone, once the session's displays are known, so a program running beside the server can start applications into the session the way its menus do. Every start of the desktop shell carries a random `SELKIES_SHELL_ID` of its own, which the applications it launches inherit.

The recording is the one pixelflux makes: H.264 fragmented MP4s, each playable from its first frame, with the session's audio as an Opus track when audio is on. On X11 the video is a capture of its own of the whole desktop, every display in one picture, so it follows the desktop rather than a client's link; on Wayland the primary is a capture of its own of the session's screen, and every other display that streams while the recording runs is recorded from its live stream into files of its own, named after the path with `-display2` (the display's name) before the extension. A display streamed in another codec than full-frame H.264 records nothing.

An MP4 holds one picture size, so a recording can be more files than one. A display's next file opens when its picture changes size, once the new size has held for a second (a window dragged through many sizes gets one file, at the size it rests at), and when its screen is destroyed and created again; the next files are named with `-2`, `-3` before the extension (`recording.mp4`, `recording-2.mp4`, `recording-display2.mp4`, `recording-display2-2.mp4`), skipping names already taken. Every file of a recording is created new, so none already in the directory is written over, a name taken while the recording runs included. Each file's timeline starts at zero and its `start_s` places it in the recording; the primary's files carry the audio (a recording of one named display, that display's), the others are silent. The audio is a pcmflux capture of the session's sink that runs for the recorder alone and serves its packets as an Ogg Opus stream over a Unix socket, which pixelflux muxes as they are: nothing is decoded or re-encoded, and a client's audio toggle does not affect it. Its frame rate, bitrate, and keyframe interval come from pixelflux's `PIXELFLUX_RECORD_FPS`, `PIXELFLUX_RECORD_BITRATE`, and `PIXELFLUX_RECORD_KEYFRAME_S`, thirty frames a second and a keyframe every two seconds by default. The audit trail records every connection and recording, so a webhook collector needs no polling.

## Computer Use

With `--computer-use-token` (`SELKIES_COMPUTER_USE_TOKEN`) set, the server answers the [Anthropic Computer Use](https://github.com/anthropics/claude-quickstarts/tree/main/computer-use-demo) actions an agent drives a desktop with, and the recorder beside them, on its own listeners, under the route prefix and with their TLS:

| Endpoint | What it does |
| --- | --- |
| `POST /api/computer-use` | Runs one action, its JSON body naming it: `screenshot`, `zoom`, `cursor_position`, `mouse_move`, the clicks and drags, `scroll`, `key`, `hold_key`, `type`, and `wait`. The [pixelflux reference](https://github.com/selkies-project/selkies/blob/main/crates/pixelflux/README.md#computer-use-interface-x11-and-wayland) lists each action's fields and replies |
| `POST /api/recording` | Starts the recording described above; the Computer Use token is accepted here as the master token is |
| `DELETE /api/recording` | Stops it and reports the finished file |
| `GET /api/recording` | The recording under way or the last one finished |

The paths pixelflux's own server answered stay served for callers written against it: `/computer-use` is `/api/computer-use`, and `/record_start`, `/record_stop`, and `/record_status` drive the same recorder with pixelflux's request format (a file inside `PIXELFLUX_RECORD_DIR`, ending in `.mp4`; another name is a 400).

```bash
curl -s -X POST "https://${HOST}/api/computer-use" \
  -H "Authorization: Bearer ${SELKIES_COMPUTER_USE_TOKEN}" -H 'Content-Type: application/json' \
  -d '{"action":"screenshot"}'
```

A caller drives the desktop with the session user's full authority, so these routes take that token as `Authorization: Bearer <token>` and nothing else: the master token, a session token, and the Basic login are each answered `401`, and the token opens nothing but them and `/api/recording`. Without it the Computer Use paths are `404`. Every answer is JSON: `200` with the action's result, or with an `error` for an action or a recording that could not run; `400` for a body that is no action; `411` for a chunked body; `413` for one over 4 MiB; and `503` while sixteen requests already wait, since actions run one at a time.

`--computer-use-bind` (`SELKIES_COMPUTER_USE_BIND`) serves the four paths kept from pixelflux's own server on a plain-HTTP listener of their own instead, at the root and with nothing else on it: a bare port listens on the loopback addresses only, `host:port` on the address it names. The server's own listeners then do not carry them, so an agent on the same host reaches the session without the routes being published wherever the server listens.

## Microphone and Webcam

Both send a local device into the session, are off by default, and need a secure context (HTTPS, or `localhost`) before the browser hands the device over. Each is toggled from the side menu while the session runs.

- **Microphone** (`--microphone-enabled` / `SELKIES_MICROPHONE_ENABLED`) publishes the browser's microphone as an ordinary PulseAudio source in the session, so applications record it like any capture device. It rides the audio path, so `--audio-enabled=false` disables it as well.
- **Webcam** (`--webcam-enabled` / `SELKIES_WEBCAM_ENABLED`) publishes the browser's camera as a V4L2 capture device. How applications reach it, and what each of its sinks needs, is in [V4L2 Interposer](components/v4l2-interposer.md).

## What a Session Starts With

A session starts with video, audio, and gamepad input on, and the microphone and webcam off; each is then toggled from the side menu. The `--video-on-start`, `--audio-on-start`, `--microphone-on-start`, `--webcam-on-start`, and `--gamepad-on-start` settings (`SELKIES_VIDEO_ON_START` and so on) change that start state for a session's primary page: an image that should open silent sets `--audio-on-start=false`, one that should ask for the camera at once sets `--webcam-on-start=true` alongside `--webcam-enabled=true`. Whatever starts off is not captured at all until it is turned on, on either transport: no screen or audio capture runs for a page that does not receive it, a microphone or webcam is not asked for, and gamepads are not polled. A toggle made during the session wins over the start state, a shared viewer and a second display page always start their stream, and the gamepad toggle's choice is remembered by the browser.

`--webcam-on-start=demand` and `--microphone-on-start=demand` replace that start state with the session's own use of the device: the browser is asked for the camera while an application holds the virtual V4L2 device open, and for the microphone while one records from the virtual source, and released a few seconds after the last one lets go, so the light beside the user's camera follows the desktop rather than the session. A toggle made during the session still wins, a shared viewer is never asked, and only one page is asked at a time. Neither policy defaults to it because any process on the desktop can then cause a permission prompt; every ask and release is logged with the reader's name and sent to the audit webhook as `capture.demand`. What the sinks report is an open handle rather than an active stream, so an application that keeps the camera open or holds a live recording stream while muted in software keeps the device asked for.

## Command-Line Options and Environment Variables

Use `selkies --help` for all command-line options, and `selkies --version` to print the installed version and the web client it carries.

Every command-line option has a matching environment variable, formed by capitalizing the option and prepending `SELKIES_` (such as `SELKIES_VIDEO_BITRATE` for `--video-bitrate`). The [Settings Reference](settings.md) lists every setting with its flag, environment variables, type, and default; it is generated from [`src/selkies/settings.py`](https://github.com/selkies-project/selkies/tree/main/src/selkies/settings.py), where the settings are defined.

`SELKIES_VIDEO_BITRATE` is in **kilobits per second (kbps)**, range `100-1000000`, default `8000` (8 Mbps); no unit multiplier is applied, e.g. `4000` is 4 Mbps.

## Configuring Encoders, Display Capture, or Transport Protocols

[Components](components/index.md#encoders) lists every encoder, capture backend, audio path, and transport the runtime implements, with the setting that selects each one, and the ladder a session steps down when a codec cannot be served. The encoder, the bitrates, the frame rate, and the UI scaling are the client's to choose from the dashboard among what the server allows; a deployment sets `SELKIES_ENCODER` only to narrow that menu, and a single value locks it. The [Settings Reference](settings.md) groups every setting by what it governs, the stream settings first.
