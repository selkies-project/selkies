---
title: Usage
description: Keyboard shortcuts, touch, clipboard, file transfers, printing, session sharing, the microphone and webcam, the operator API, and the command-line options and environment variables.
---

This page is about the client in the browser and the server behind it. The [native client](client.md) (experimental) opens the same server, and its page says what it does.

## Shortcuts

**Fullscreen: `Control + Shift + F` or the Fullscreen Button**

**Gaming Mode (fullscreen with the pointer and keyboard held): `Control + Shift + X` or the Gaming Mode Button**

**Remote (Game) Cursor Lock: `Control + Shift + Left Click`**

**Open Side Menu: `Control + Shift + M` or the Side Menu Button**

**Keyboard to the Side Menu and Back: `Control + Alt + Shift + M` (`Control + Command + Shift + M` on a Mac or an iPad)**

**On-Screen Touch Gamepad: `Control + Shift + G`**

Fullscreen mode is available with the shortcut `Control + Shift + F`, or by pressing the fullscreen button in the side menu. It leaves the pointer and the keyboard to the browser, so the side menu and its button stay usable, and `Escape` leaves it.

Gaming mode, on `Control + Shift + X` or the gaming mode button, fullscreens the session and holds the pointer and the keyboard as well, so a game receives `Escape`, `Alt + Tab`, the browser's own shortcuts such as `Control + W`, and raw pointer motion instead of the browser. The dashboard folds away for it. The same chord leaves it, as does `Escape` held for at least two seconds, because a locked keyboard delivers a short press to the session instead. Chromium-based browsers hold the keyboard through the Keyboard Lock API. Firefox and Safari hold it for a fullscreen asked for with a keyboard lock, which gaming mode asks for whether it starts the fullscreen or finds one already open; a version without that option leaves `Escape` to the browser. Brave has the Keyboard Lock API but its Shields block it by default as part of fingerprinting protection, so a single `Escape` leaves gaming mode there until the site's Shields allow the keyboard API. The client says so when it enters gaming mode without a keyboard lock. A game inside a nested `kwin_wayland` (the KDE image on the Wayland backend) turns with the mouse like any other: KWin makes the capture compositor's pointer absolute, so each locked delta is delivered through its `org_kde_kwin_fake_input` device instead, which KWin advertises while `KWIN_WAYLAND_NO_PERMISSION_CHECKS` is in its environment, as the KDE image sets it.

The cursor can be locked into the web interface using `Control + Shift + Left Click` in web browsers supporting the Pointer Lock API. Press `Escape` to exit this remote cursor mode. This remote cursor capability is useful for most games or graphics applications where the cursor must be confined to the remote screen. The lock is the page's, the pointer the whole desktop's: locked movement moves the one remote pointer, bounded by the extended desktop rather than by the page's own display, so with a second display open it crosses onto that page's stream, and the cursor is drawn into whichever display's stream it stands on.

Locked movement is relayed to the remote desktop as-is, so the only acceleration applied to it is your own machine's. The client asks the browser for raw mouse movement to leave that curve out, which is what games and 3D applications expect; browsers offer it on Windows, and refuse it on Linux and Android, where locked movement keeps the local acceleration curve. macOS offers it too but is not asked by default, because its curve is what carries a slow hand across the remote screen and the client has nothing to put in its place, which makes the pointer feel heavy. The **Raw pointer motion** toggle in the screen settings decides either way, on any platform; the choice is kept per browser, and `--raw-pointer-motion` sets the deployment's default or locks it.

The side menu is available by clicking the small button on the right side of the interface, or by using the shortcut `Control + Shift + M`; gaming mode is the one mode that hides both. The shortcut leaves the keyboard to the session, so you can type on beside the open menu. `Control + Alt + Shift + M` moves the keyboard to the menu, opening it if needed, for use without a mouse; pressed again there, it returns the keyboard to the session. On a Mac or an iPad `Command` in place of `Alt` does the same, since VoiceOver keeps the chord with `Option` for itself.

`Control + Shift + G` toggles the on-screen touch gamepad overlay (the [Universal Touch Gamepad](components/web-client.md#universal-touch-gamepad)), which is also available from the side menu. Where the device reports its motion (a phone or tablet; iOS asks for the permission at the first touch with the gamepad on the screen), the touch gamepad's pad carries it as an accelerometer and a gyroscope, which games read through SDL or evdev the way they read a DualSense's: the device held in front of you is the controller, screen up. This needs the Input Interposer the container images preload; kernel gamepads (`--uinput-gamepad`) have no motion. On a Windows host that has [gamepads](windows-drivers.md#gamepads) the pad is a DualShock 4 meanwhile, and the color a game gives its light bar rings the touch gamepad's settings icon.

These chords are taken by the client before the session sees them, which collides with an application inside the session that binds the same ones. The shortcuts section of the side menu has a switch that hands every one of them to the session instead; the side menu's own buttons still reach each function, and pressing Escape three times still leaves gaming mode. `--keyboard-shortcuts` sets the starting position for every client and can be locked.

## Keyboard

What you type arrives as the characters of your own keyboard's layout, whatever layout the session has. The switches below are in the side menu's screen settings, where the client's system has a use for them, and the browser keeps the pick; the setting in brackets is where they start for everybody, and can be locked.

- **An input method**, as for Chinese, Japanese, or Korean, composes over the stream. What it has not finished is typed into the session's program as it changes. A program that acts on every letter, such as a browser's address bar or an editor in a command mode, is better served by **Compose on the page**, which shows the unfinished text in a box over the stream and sends the finished text alone (`--ime-preedit=page`).
- **Keys only** keeps the input method out of the way, and with it the popup with accents some systems open for a key held down, so that a held key repeats in a game (`--keyboard-keys-only`).
- **On a Mac**, `Command` chords arrive as `Control` chords, so `Command + C` copies in the session too; **Command sends Control** turns that off (`--mac-cmd-as-ctrl`). `Option` writes the characters it writes on the Mac, unless it is to be `Alt` (`--mac-option-as-alt`), and a click with `Control` held can be the right click (`--mac-ctrl-click-as-right-click`).

## Touch

On a touch screen the stream takes the fingers in one of two modes, switched with the trackpad button in the side menu.

**Direct touch**, the default, puts the pointer under the finger: a tap clicks there, a drag holds the left button, and a long press right-clicks. Two fingers scroll by the distance they travel, the content following them, and pinching them zooms, which reaches the session as `Control` with the scroll wheel, the way desktop applications take a zoom. Both act on the window between the fingers. The one-finger scroll switch beside the trackpad button makes a one-finger drag scroll instead, as two fingers do: the pointer goes to where the finger landed and the window under it scrolls, while a tap still clicks and a long press still right-clicks. The browser keeps the choice; trackpad mode is not affected by it.

On Windows 10 version 1809 and later direct touch is a touchscreen: up to ten fingers reach the desktop as contacts of their own, and Windows and its applications make the gestures, so one finger scrolls or draws, two pinch, and a long press opens the menu as each application has it. No driver is needed. For the finger to be the pointer, turn on trackpad mode, or the one-finger scroll switch, with which direct touch is what the paragraph above describes.

**Trackpad mode** turns the screen into a laptop touchpad. One finger moves the pointer from wherever it is, and a tap clicks as the finger lifts; touching again right after the tap turns that click into a drag, or, lifted again without moving, into a double click. Two fingers scroll and pinch as in direct touch, but on the window under the pointer, as on a touchpad. A two-finger tap right-clicks, as does a finger held still for three quarters of a second and then lifted, and a three-finger tap middle-clicks. When a gesture of several fingers ends with one of them still down, that finger goes on moving the pointer.

A laptop touchpad's own pinch, which browsers deliver as a scroll with `Control` held, reaches the session the same way.

In trackpad mode the pointer moves as far as the finger travels while it moves slowly, for aiming, and up to three times as far the faster it moves, so a flick crosses the desktop. The trackpad speed picker, shown with the touch controls while trackpad mode is on, scales both, and the browser keeps the pick.

The page draws the pointer in trackpad mode itself, where the session reports it and moved on at once by the finger's travel, so it follows the finger without waiting for the video, and moving it adds nothing to the video. A session that cannot report its pointer, such as a capture of another compositor, draws it into the video instead.

Beside the soft `Ctrl`, `Alt`, `Win`, `Tab`, and `Esc` keys, **More keys** opens a palette with what a phone's keyboard lacks: the function keys, the arrows, Home, End, Page Up and Page Down, Insert and Delete, and the chords `Alt+Tab`, `Alt+F4`, `Ctrl+Alt+Del`, and `Ctrl+Shift+Esc`. A chord written into its field as modifiers and a key joined by `+`, like `Ctrl+Shift+T`, is added to the palette and kept by the browser. A key or chord pressed while a soft modifier is held goes out with that modifier too.

## Pen

On a Wayland session a pen, such as a Surface Pen or an Apple Pencil, reaches the session as a graphics tablet: drawing applications get its pressure, tilt and twist, and its eraser end as an eraser, both natively and as X11 applications through Xwayland. Each browser's pen is a tool of its own, and an application that takes no tablet gets the pen as the mouse. A capture of another compositor gets it as a kernel tablet where `/dev/uinput` is writable, with pressure and tilt. An X11 session on the container images' Xvfb gives it to applications as an XInput stylus and eraser, and so does a desktop's own Xorg where `/dev/uinput` is writable and the server adds input devices as they appear, there with pressure and tilt, under the desktop's settings for tablets but for the monitor they map it to: the pen is where the page shows it. The kernel tablet is the whole machine's: it is written only while the session's server reads it, but a second display server reading input at the same time, on another seat or through a `/dev/uinput` given to a container, gets the strokes too, and a `/dev/uinput` the session's user cannot write turns the tablet off. X takes one browser's pen at a time: while one touches, another's waits. The GLX desktop image's Xorg takes it through the [Input Interposer](components/input-interposer.md), needing no `/dev/uinput`. On any other X server, while the desktop's own is not the one in front, and captures without `/dev/uinput`, a pen is the mouse, its tip the left button.

On Windows 10 version 1809 and later a pen reaches applications as a Windows pen, with pressure, tilt, twist, its barrel button, its eraser end, and hovering, and no driver is needed. On an older Windows it is the mouse.

## Gamepads

A gamepad connected to the client's machine plays in the session once a button on it is pressed, which is when the browser shows it to a page, and only in a secure context (HTTPS, or `localhost`). The session has four, one for each player ([Session Sharing](#session-sharing)), and a game's rumble reaches the controller. The container images need nothing for it; [Gamepads](components/input-interposer.md) says what another Linux installation needs, and a Windows host has none until you [choose a driver](windows-drivers.md#gamepads). `--gamepad-enabled=false` (`SELKIES_GAMEPAD_ENABLED`) turns them off.

## Several Displays

**Add Screen** in the side menu's screen settings opens another browser window that shows a further display of the session, up to four in all. The [FAQ](faq.md#i-want-to-use-multiple-screens-from-one-server-in-the-html5-web-interface) has the settings and the limits.

## Clipboard

Clipboard synchronization works in both directions and is supported across Chromium, Firefox, and Safari (a valid HTTPS context, or `localhost`, is still required by browsers).

- **Paste into the session:** `Control + V` (`Command + V` on macOS) sends your local clipboard to the remote session.
- **Copy from the session:** `Control + C` (`Command + C` on macOS) reads the remote session's current clipboard back to your browser. On Firefox and Safari the client requests the latest server clipboard and writes it once it arrives, falling back to a synchronous copy when the browser blocks the asynchronous clipboard API. What an application copies by itself, with no click or key of yours in the last few seconds, reaches the local clipboard there at your next click or key in the session, unless you switch away first: a copy still waiting then is given up, so it never replaces something you copied elsewhere since. It stays on the session's clipboard, and the side menu's clipboard section shows it for you to copy.

Image (binary) clipboard contents can also be transferred when binary clipboard support is enabled (see `enable_binary_clipboard`). Larger contents are sent in multiple parts automatically. The side menu's clipboard section also has **Upload Image**, which puts a picture file on the session's clipboard without touching your local one; a JPEG, WebP, or other format is offered to the session's applications as PNG as well, since that is the image type most of them paste.

Formatted content keeps its formatting. A copy that carries markup travels with the plain text its source wrote for it, so pasting into a rich editor keeps the styling and pasting into a terminal or a plain field gets the text rather than a rendering of the markup. Content leaving the session keeps its formatting whatever else is set; sending formatted content from the browser reads the clipboard the same way images are read, so that direction follows `enable_binary_clipboard` and falls back to plain text when it is off.

A program can mark a copy as nobody's to keep. Password managers do, and so does Firefox with everything copied in a private window, or in any window where it is set never to remember history. Such a copy arrives like any other, and the clipboard section shows it masked. A picture or formatted text then stays on your computer. Plain text may be a password: Chromium takes it off your clipboard again as soon as the session's clipboard no longer holds it, unless you copied something else since. There is no time limit of its own, so a password whose manager never clears it stays until your next copy; have the manager clear its clipboard after a while. Firefox and Safari let no page do that, and it stays there too.

The side menu's clipboard section carries three switches. **Send to session** and **Receive from session** each turn one direction off for this browser, within whatever `--enable-clipboard` already allows; a direction the server refuses is not offered at all. The browser keeps the pick across reloads, and `--clipboard-send` and `--clipboard-receive` set where the switches start for a browser that has made none; locked, they set the direction for every browser and hide its switch. **Seamless** is what makes the clipboard follow every copy on either side by itself. Turned off, nothing moves automatically and the clipboard box in that same section becomes the deliberate path in both directions, which suits a session whose content should not follow the user out of it by accident. `--clipboard-seamless` sets the starting position for every client and can be locked.

Clipboard behavior is controlled by the server option `SELKIES_ENABLE_CLIPBOARD`/`--enable-clipboard`, which takes `true` (both directions), `in` (paste into session only), `out` (copy from session only), or `false`, plus `SELKIES_ENABLE_BINARY_CLIPBOARD`/`--enable-binary-clipboard` for the image clipboard. The client settings `clipboard_in_enabled` and `clipboard_out_enabled` are derived from that policy and can be toggled per browser within it; the policy only ever closes a direction, never reopens one a browser turned off.

## File Transfers

The side menu's files section uploads files into the session and browses the same directory for downloads. Both directions are on by default; `--file-transfers` (`SELKIES_FILE_TRANSFERS`) narrows them to `upload`, to `download`, or to `none`, and a read-only viewer is refused both whatever the setting says.

`--file-manager-path` (`FILE_MANAGER_PATH`, default `~/Desktop`) is the directory both directions use, created at startup when missing. Transfers in either direction are paced against the video stream so a large one does not stall the session, measured end to end; `--file-transfer-limit-mbps` adds a fixed cap on top for operators who want one. An upload is held to its pace through the receive window of the socket it arrives on. Behind a reverse proxy that window reaches no further than the proxy, so the web client sends its files of 4 MiB or more over a WebSocket of their own at `/api/upload` instead, no faster than the server says the uplink carries. For that the proxy has to name its client (`X-Forwarded-For`, `X-Real-IP`, `Forwarded`, or `Via`; Caddy does, and nginx needs `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`) and to pass WebSockets at that path, as it does for the session. Smaller files, and larger ones where it does not, are posted, and a proxy that buffers request bodies takes them at the client's full uplink rate before Selkies sees any of it, which crowds out the session's own traffic on that link: nginx does by default, so set `proxy_request_buffering off;` where it proxies Selkies. That window is no larger than the host lets a process size a receive buffer (`net.core.rmem_max`, 212992 bytes by default), so an upload moves at most that much per round trip, about 17 Mbit/s over 100 ms: raise the limit on the host (`sysctl -w net.core.rmem_max=4194304`) where clients upload over fast links with long round trips. Where no proxy is in front, the web client sends its files of 4 MiB or more over that WebSocket after an upload that ran into the limit. On a path that itself loses packets they go there as fast as TCP does. On a kernel before Linux 5.14 every upload that no proxy passes on is posted.

The dashboard's file manager lists the directory one folder at a time, makes new folders where uploads are allowed, and downloads a whole folder as one zip archive. The archive is packed in full before it is sent and carries the folder's regular files only (links, pipes, and devices are left out); a folder over 8 GiB or 100,000 files is refused rather than packed, and one of more than 50,000 entries is not listed. A symbolic link leading out of the directory is listed as the link itself, and neither listed through nor served.

### File Dialogs

With `--file-dialogs=true` (`SELKIES_FILE_DIALOGS`), the open and save dialogs of the session's applications are answered from the browser. Chromium and Firefox ask the desktop portal for their dialogs by default; GTK 3 applications do with `GTK_USE_PORTAL=1`, GTK 4 ones with `GDK_DEBUG=portals`, and KDE applications with `PLASMA_INTEGRATION_USE_PORTAL=1` under the Plasma platform theme (`QT_QPA_PLATFORMTHEME=kde`). Such a dialog raises a prompt over the stream in the dashboard, whatever its layout and with the side menu hidden too. To open, what is picked on the client is uploaded into a private folder and handed to the application; to save, the application writes into such a folder, and once it has, the file goes into the file picked in the browser's own save dialog where the browser has one (Chromium-based browsers; closing it cancels the save), else comes down as a download. Opening takes the upload direction of `--file-transfers` and saving the download direction. The prompt's **Session files** answers from the session's own files instead, those under `--file-manager-path` as the file manager lists them: an open hands the application the files picked there, and a save the folder and name picked there, so nothing crosses to or from the browser. The folders sit under the session's runtime directory (`XDG_RUNTIME_DIR`, else `~/.local/state/selkies/file-dialogs`): a save's goes once the browser has the file, or after 15 minutes in which the application wrote nothing to it and no browser took it, and an opened file stays for its application until the server next starts. A dialog is cancelled when no page holding the session stays connected for 20 seconds, when none answers within 15 minutes, when no connected page has the dashboard to show it (the bare client shows no prompt), or when the application withdraws it, since an application whose dialog the portal took shows none of its own. Selkies serves the portal on its window manager's connection under `--wm` or `--desktop`, else on one of its own, and leaves an image's own portal in charge where one is installed. Chromium asks where to save a download only when set to ask each time; its `PromptForDownloadLocation` policy sends every download through the dialog.

## Printing

The session has a printer named **Selkies** by default (configurable with `--print-queue-name`), and a document printed to it opens in the browser's own print dialog, ready for whatever printer the browser can reach. Each printed document also appears in the side menu's printing section, which opens with the first one, where it can be printed again or saved as a PDF; its **Print automatically** switch is what opens the dialog on arrival, and off it leaves the documents in the list. A browser that does not show a PDF in a frame leaves every document in the list too, where **Save** hands over the file. No mobile browser prints a PDF from a frame, so on a phone or tablet each document also raises a notice with its name and an **Open** link that hands it to a new tab, where the browser's own viewer prints or saves it; the notice stays until the link is tapped or it is closed, the section there offers **Save** alone, and since a tab opens only from a tap, nothing prints automatically.

Selkies runs the queue itself, as the session user, from the CUPS scheduler a release brings, which takes the PDFs that browsers and desktop applications print. The container images, and a `selkies` built without the bundle, take the one installed there: `cups-daemon` with the `cups-filters` chain, which turns whatever an application prints into a PDF. The scheduler keeps its state under the runtime directory, needs nothing under `/etc/cups` and no privilege, runs a host's scheduler as a copy of the program (a release bundle's own runs in place) so the confinement a distribution gives its system scheduler, written for the system's own directories, does not apply (so the program has to be readable by the session user: Arch installs `cupsd` for root alone, which the Arch package's pacman hook opens, and the log names it and its mode when that is what stands in the way), and listens on `$XDG_RUNTIME_DIR/selkies-cups/cups.sock`; the containers point the session's `CUPS_SERVER` there unless the operator set it already, so one naming a network scheduler keeps the applications on that server and leaves the Selkies queue unused, and a session started any other way sets that variable for its applications the way it sets `DISPLAY`. Without a scheduler there is no queue, but a PDF placed in the spool by any other means is handed over the same way. On Windows a [command](windows-drivers.md#printing) makes the printer.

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
| `session.connect` | `transport`, `role`, `slot` | a page's connection is accepted, whatever the transport |
| `session.disconnect` | `transport`, `role`, `slot`, `duration_s` | that connection ends, however it ends |
| `recording.start` | `filename` | a recording starts through the operator API |
| `recording.stop` | `filename`, `size_bytes`, `duration_s`, `frames`, `files` | it is stopped and its files are whole: `filename` is the first file and the figures the sums over `files`, one entry per file with its `filename`, `display`, `size_bytes`, `duration_s`, `frames`, `width`, and `height` |
| `agent.create`, `agent.revoke` | `agent`, `name`, `acts`, `sees` | an agent is let in over MCP, or its key is revoked: `agent` is the id it is listed under, `acts` whether it may do more than look, `sees` whether it is given screenshots |
| `agent.call` | `agent`, `tool`, `steps` | such an agent calls a tool, whose arguments are not recorded; `steps` are the tools a `batch` names |
| `agent.answer` | `agent`, `question`, `answer` | a page answers such an agent's question: `question` is `confirm` or `help`, `answer` is `yes` or `no`; what was asked is not recorded |
| `screenshot` | `display`, `size_bytes`, `role` | a screenshot went out through `/api/screenshot`, `display` as the request named it (`primary` when it named none) and `role` the credential's, `viewer` or `controller`; a refused one is not recorded |
| `capture.demand` | `subject`, `action`, `reader` | under a `demand` webcam or microphone policy, a page is asked for (`ask`) or released from (`release`) its `webcam` or `microphone`, with what the sink named as reading the device |
| `audit.dropped` | `count` | events were lost because the collector was slow or down; it is sent once the queue is empty again |

Every object also carries `ts`, an RFC 3339 UTC timestamp with milliseconds taken when the transfer happened, and every transport emits the same objects. An event costs the session an enqueue and nothing else: one task delivers the queue in order over a single keep-alive connection, so a collector that is slow or down never paces the stream. The queue holds 1024 events and drops what overflows, a POST that fails drops its event with no retry, and each outage is logged once.

## Session Sharing

The side menu's sharing section hands out links to the running session. Each one is the page's own address with a fragment on the end, and it carries no credential of its own — whatever already guards the page (HTTP Basic authentication, a reverse proxy) guards the link too, so treat a copied link as one:

| Link | Fragment | What the holder can do |
| --- | --- | --- |
| Viewer | `#shared` | watch the session; no keyboard, mouse, or gamepad |
| Player 2, 3, and 4 | `#player2`, `#player3`, `#player4` | watch, and drive the gamepad in that slot |

Input authority is enforced on the server rather than in the page, so a modified client cannot exceed its role: a viewer's keyboard, mouse, and settings messages are refused whatever it sends, and its gamepad messages are refused unless they drive the slot its own link carries — a `#shared` viewer holds none and drives no gamepad at all.

A second page on the session's own address, in another tab or browser, joins as a controller beside the first rather than taking the session over: both stream and both drive input, while the first keeps the display's size and density as long as its tab shows and its user is at work. The second page starts on the stream settings the first streams with, whatever it has stored, and a stream setting picked in either page's menus applies to both, as long as both hold full permissions; what a page changes on its own, such as the frame rate it follows from its screen, stays with the first. So does the first page's stream: the second page's audio toggle and hidden tab stop only its own audio and video, and its link or decoder does not pull the first page's stream down. A page keeps the display's settings for its tab and its reloads, while a new tab or a later visit starts from its own picks. Once the first page's tab has been hidden for a second, as when a phone is put away, the page beside it that last showed or was used takes the display over at its own window size, as long as it holds full permissions; the first page stays connected beside it, and takes the display back once that page is hidden in turn while its own shows. A page beside the first that its user acts through, with a key, a click, a touch, or a pointer move, takes the display over the same way once the first has gone three seconds without its own user's input, and the first takes it back the same way, so moving from one device to another takes the display along, with no page disconnected. This holds between pages of the same session token, or of none; a page opened with another token, as a collaborator's, stays beside the first. Once the first page closes, the oldest page beside it that holds full permissions takes the display over with full control, at its own window size. A page reloaded in its tab takes its own place back. A page's session ends when its tab is closed or goes to another address, even where the browser keeps the page for a while, as Safari does; a tab that is only hidden stays connected, its sound included. An app added to an iPhone's or iPad's Home Screen can keep playing after it is closed, since iPadOS and iOS tell the page nothing; opened again, it takes that page's place. Once it has been out of sight for five minutes with nothing heard from it, it ends its session itself, unless its microphone is on or it is uploading a file, and it starts a new one when it is opened again.

Every page streams from the one encoder its display has, and a page that does not hold the display, a viewer, a player, or a page beside the first, is sent what its own link carries. On a link narrower than the stream it plays at a lower frame rate a few frames behind rather than stalling. The encoder predicts past the frames that page was not sent, so the stream the other pages see carries no key frame for it. Over WebSockets, H.264 on the CPU and H.264 or H.265 through VA-API keep a single reference frame, which every page decodes faster, while one page streams the display, and take their encoder's own depth once a second page joins, on the key frame that page starts from; x264 (the CPU's H.264 in the default build) also takes it, on a key frame, once a link narrower than the stream has the one page left frames, so the frames that link carries go on predicting from the last the page got rather than each coming as a key frame, and gives it back, on another key frame, once the link has kept up for ten seconds and the stream is no longer held below its bitrate, or at a constant quality below what its last ten to twenty seconds asked for, to fit the link. While x264 keeps that depth and the link is busy, the frame that predicts past five frames the page was not sent goes all the same, one at a time, unless the link cannot carry the newest frame already on its way in time, or would take five frames or longer to carry that frame, so the frames left out while a key frame crosses are bridged rather than answered with another key frame. Where key frames come one after another anyway, it goes at most once every three seconds, and the frames left out that only a key frame can answer are reported once the link has nothing on its way, or after a second at most, so each key frame goes out alone and the server reads the link's longer round trip from them, which ends the run of key frames. The depth stays until the stream next restarts, as for a changed encoder setting, or on the CPU until the display next resizes. The server also tells the encoder which frames every page holds. NVENC, VA-API's H.264 and H.265 on AMD's radeonsi driver, libvpx's VP8 and VP9, SVT-AV1 4.2 or later at a constant bitrate, and OpenH264 (the CPU's H.264 in a build without GPL code) keep the newest of their long-term references every page holds, so even a link carrying too little of the stream to keep up is resynced from it rather than with a key frame; elsewhere, as with x264 (the CPU's H.264 in the default build), such a link is answered with a key frame, at most once a second. Where the encoder cannot say which frame each one predicts from (H.265 on the CPU; AV1 on the CPU at a constant quality, or before SVT-AV1 4.2; H.264 and H.265 through VA-API on a driver that takes no slice headers from the encoder, and AV1 on one that takes no picture headers; H.264 and AV1 on a Tegra; a stateful V4L2 encoder; Media Foundation's encoders on Windows), such a page skips ahead to the next key frame instead.

`--enable-sharing=false` (`SELKIES_ENABLE_SHARING`) turns the feature off, and one page then holds the session: a second one takes it over instead of joining. `--enable-shared` and `--enable-player2` through `--enable-player4` drop individual links, and `--ui-sidebar-show-sharing=false` hides the section while leaving the links working.

How many people control the session at once, and how many watch it, has no limit unless you set one. With `--max-controllers=1` (`SELKIES_MAX_CONTROLLERS`) one person drives and everybody else watches, whoever opens the session's own address first:

- A page that comes when every place is taken watches the session, and says so. With sharing or the viewer links off it is refused with a reason instead.
- Nobody is given a place unasked. Once the person who drives has left, somebody who watches gets the place by reloading their page.
- A page that leaves keeps its place for 15 seconds, so a reload, a dropped connection, or a change of the streaming mode finds it again. A new tab of the same browser takes that place too. A browser that stores nothing for the page cannot be known again, and its place is free at once.
- One person's pages on several displays count once. The pages of one browser are one person; a second display opened on another device counts as somebody else, unless both hold the same session token. Two pages on the same display are two places, in one browser as well.

`--max-viewers` (`SELKIES_MAX_VIEWERS`) limits the pages that watch. One more is refused, and its page shows why. Every page that does not control the session counts: the links above, the players among them, a login with the view-only password, and the pages that watch because of `--max-controllers`. Agents and Computer Use count for neither limit.

The limits decide who drives the session. What a login opens besides, such as the file routes of the API, follows the login as before.

These fragments apply when the server has no master token. Under [Secure Mode](secure-mode.md) a client presents a provisioned session token that carries its own role and gamepad slot, and the sharing fragments are ignored. A copied link carries no token, the sharer's own included, so each holder needs a token of their own, which follows the fragment after `&token=`. A viewer's page has no menu; it shows the touch gamepad's button while its token holds a gamepad slot (on a touch screen, and not while a physical gamepad is in use) and the on-screen keyboard's button while it holds keyboard and mouse input (until a physical keyboard is used), each added and removed as a new token table changes what it holds.

## Operator API

Every control endpoint lives under `/api`, behind the same credentials as the rest of the API: the login or session token a page holds, or the master token for a deployment that automates the session from outside. A change to the session is refused to view-only credentials; reading is not.

| Endpoint | What it does |
| --- | --- |
| `GET /api/sessions` | The pages connected to the active transport: `id`, `transport` (`websockets`, `webtransport`, or `webrtc`), `role`, `slot`, `display`, `connected_at`, and `rtt_ms`, the round trip the page's own reports carry, `null` before the first one |
| `DELETE /api/sessions/<id>` | Closes that page's connection |
| `GET /api/session` | The session's mode under `--wm`: `desktop` (the shell runs), `switchable` (the window manager's menus offer the switch), `server_switch` (this route may switch it), and `application` (whether what the `autostart` file started runs, `null` without one). A 404 where no window manager runs |
| `POST /api/session` | Switches to the desktop or to the application alone, the body `{"desktop": true}` or `{"desktop": false}`, through the window manager as its menus switch, and answers the mode as `GET` does. The master token switches whatever `--session-switch` says, a controller only where the menus offer the switch; a locked `--desktop` or a missing shell is a 409. The switch is not kept: the next session starts in the image's mode or the user's own kept choice |
| `GET /api/recording` | The recording under way, or the last one: `active`, `path` (its first file), `frames`, `audio_frames`, and `bytes` (the sums over its files), `duration_s`, `width` and `height` (the primary's latest picture), `files`, and `error` when it failed. `files` lists every file written, the primary's first: its `path`, `display`, `start_s` (where it starts in the recording), `frames`, `audio_frames`, `bytes`, `duration_s`, `width`, and `height` |
| `POST /api/recording` | Starts a recording. A JSON body may name a `path`, ending in `.mp4` in any case of the letters (a 400 otherwise, before anything is made); it is a path within the file-manager directory, and any other is a 400, and no body at all names a timestamped file there, where the files section then offers it for download. A recording never writes over a file: where the name is taken it is made at the first free one, `-2`, `-3` before the extension (`take.mp4`, then `take-2.mp4`), the name its `path`, its `files`, and the audit trail give. On X11 it records the root, the screen of `--agent-screen` included. On Wayland a body's `display` (the screenshot's names) records that display alone, into the named path with the audio, and one the compositor does not have is a 404. One recording at a time: a second start is a conflict |
| `DELETE /api/recording` | Stops it and reports its finished files |
| `GET /api/screenshot?display=<name>` | A PNG of that display, the primary when unnamed. On X11 the root, which holds every display, with the cursor drawn in and without the screen `--agent-screen` adds; on Wayland the output, with the cursor where the stream draws it into the picture. A display pixelflux does not know is a 404; a screenshot it is too busy for, or that timed out, is a 503 with `Retry-After` |
| `GET /api/status` | The transport in use, those that can be chosen, and what the dashboard draws before a stream connects. It answers without a login, as `GET /api/health` does, for a probe |
| `POST /api/switch` | Changes the transport for every page, the body `{"mode": "webrtc"}`, `"websockets"`, or `"webtransport"`, unless `--enable-dual-mode=false` took the choice away |
| `GET /api/metrics` | The figures of the session for Prometheus, with `--enable-metrics-http`; [Secure Mode](secure-mode.md#how-the-routes-are-bound) has a scrape job |
| `GET /api/diagnostics` | Controller-only redacted JSON diagnostics bundle for bug reports: server version, native libraries, effective settings (tokens, passwords, TURN credentials, and TURN/STUN addresses redacted), cached GPU/encoder probe, per-display `stream_info` and `stream_stats`, host stats, and a bounded server-log tail (included only for the master/operator token when secure mode is active). View-only credentials are refused (`403`) |

### Session diagnostics

To gather a diagnostics bundle for a bug report, open the side menu (or floating stats panel) as a controller and select **Export diagnostics**. The dashboard combines `GET /api/diagnostics` with the browser's decoder probe results, chosen codec, transport statistics (WebSockets RTT/hold state or WebRTC `getStats` figures without raw IP addresses), recent `stream_stats` samples, and recent console warnings/errors, and shows the redacted JSON bundle for review before you copy it with **Copy JSON** or save it with **Download JSON**. View-only sessions cannot access server diagnostics.

Under `--wm` the server also writes the environment it starts the session's programs in (its display sockets, session bus, and device interposers) to `$XDG_RUNTIME_DIR/selkies-session-env.json`, a JSON object readable by the session user alone, once the session's displays are known, so a program running beside the server can start applications into the session the way its menus do. Every start of the desktop shell carries a random `SELKIES_SHELL_ID` of its own, which the applications it launches inherit.

The recording is the one pixelflux makes: H.264 fragmented MP4s, each playable from its first frame, with the session's audio as an Opus track when audio is on. On X11 the video is a capture of its own of the whole desktop, every display in one picture, so it follows the desktop rather than a client's link; on Wayland the primary is a capture of its own of the session's screen, and every other display that streams while the recording runs is recorded from its live stream into files of its own, named after the path with `-display2` (the display's name) before the extension. A display streamed in another codec than full-frame H.264 records nothing.

An MP4 holds one picture size, so a recording can be more files than one. A display's next file opens when its picture changes size, once the new size has held for a second (a window dragged through many sizes gets one file, at the size it rests at), and when its screen is destroyed and created again; the next files are named with `-2`, `-3` before the extension (`recording.mp4`, `recording-2.mp4`, `recording-display2.mp4`, `recording-display2-2.mp4`), skipping names already taken. Every file of a recording is created new, so none already in the directory is written over, a name taken while the recording runs included. Each file's timeline starts at zero and its `start_s` places it in the recording; the primary's files carry the audio (a recording of one named display, that display's), the others are silent. The audio is a pcmflux capture of the session's sink that runs for the recorder alone and serves its packets as an Ogg Opus stream over a Unix socket, which pixelflux muxes as they are: nothing is decoded or re-encoded, and a client's audio toggle does not affect it. Its frame rate, bitrate, and keyframe interval come from pixelflux's `PIXELFLUX_RECORD_FPS`, `PIXELFLUX_RECORD_BITRATE`, and `PIXELFLUX_RECORD_KEYFRAME_S`, thirty frames a second and a keyframe every two seconds by default. The audit trail records every connection and recording, so a webhook collector needs no polling.

## Computer Use

With `--computer-use-token` (`SELKIES_COMPUTER_USE_TOKEN`) set, the server answers the [Anthropic Computer Use](https://github.com/anthropics/claude-quickstarts/tree/main/computer-use-demo) actions an agent drives a desktop with, and the recorder beside them, on its own listeners, under the route prefix and with their TLS:

| Endpoint | What it does |
| --- | --- |
| `POST /api/computer-use` | Runs one action, its JSON body naming it: `screenshot`, `zoom`, `cursor_position`, `mouse_move`, the clicks and drags, `scroll`, `key`, `hold_key`, `type`, `wait`, and `wait_for_change`. Every reply includes `change_counter`, which `wait` (opt-in via `since` or `until_change`), `wait_for_change`, and `screenshot` (`since`) accept. The [pixelflux reference](https://github.com/selkies-project/selkies/blob/main/crates/pixelflux/README.md#computer-use-interface-x11-and-wayland) lists each action's fields and replies |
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

## Pelorus

With `--pelorus=true` (`SELKIES_PELORUS`) the desktop can be read and driven as text: which windows are open, the controls in each of them, and the actions on them. A model that cannot see works from it, where Computer Use sends a model pictures, and so does a script. It is off by default. The windows come from Selkies' own window manager, which the desktop image and `selkies` run without arguments have (`--desktop` or `--wm` elsewhere; without it the pointer, the keys, and a screenshot are all there is), and on Windows from the system. A browser built on Chromium, or an Electron application, tells its controls only when it is started with `--force-renderer-accessibility`, as Chrome in the desktop image is.

The dashboard then has a **Pelorus** panel, a chat with a model that does what you ask in the session, and `/pelorus/` is the same as a page of its own. In its settings you add a model: the provider, the name, and a key, which is kept on the server, or sealed so that your browser alone can use it. The server can bring the model along instead:

```bash
export SELKIES_PELORUS_API_KEY=<key>
selkies session --desktop=true --pelorus=true --pelorus-provider=openai --pelorus-model=<model> --basic-auth-password=mypasswd
```

`--pelorus-provider` names whose API is asked, a model on a machine of yours among them (`ollama`, `lmstudio`, `llamacpp`, or `custom` with `--pelorus-endpoint`), and `--pelorus=true|locked` leaves that model as the only one, with nothing to configure in a browser. What the model reads of the windows goes to the provider you name.

| Endpoint | What it does |
| --- | --- |
| `GET /api/pelorus/desktop` | The displays and the open windows, with their numbers |
| `GET /api/pelorus/window/<id>/outline` | The controls of one window as text; `/tree` in place of `/outline` has them as JSON |
| `POST /api/pelorus/window/<id>/<action>` | `activate`, `close`, `minimize`, `restore`, `maximize`, or `unmaximize` |
| `GET /api/pelorus/tools` | The tools a model is given, with their arguments: `look`, `click`, `type`, `key`, `scroll`, and the others |
| `POST /api/pelorus/tool` | Runs one of them: `{"name": "look", "arguments": {}}`. One that acts waits while somebody uses the desktop, and answers after 25 seconds that nothing was done |
| `POST /api/pelorus/run` | Gives the server's model a task, `{"prompt": "..."}`, and answers when it is done, or as it goes with `"stream": true` |

A caller can do whatever the session's user can, so every request takes a controller's credential, and a viewer is refused. The tool that runs commands is there only with `--command-enabled`, which the desktop images turn on.

## Agents over MCP

With `--pelorus` and `--pelorus-mcp` (`SELKIES_PELORUS`, `SELKIES_PELORUS_MCP`) on, an agent that brings its own model works the session through the [Model Context Protocol](https://modelcontextprotocol.io): the server answers its Streamable HTTP transport at `/api/pelorus/mcp`, with the tools Pelorus's own chat has. It reads the windows and their controls as text, clicks and types on them, starts applications, and waits for the screen to change. Commands are offered only where `--command-enabled` is on as well. It is on in the desktop images: `SELKIES_COMMAND_ENABLED=false` turns it off there.

Let each agent in by itself, under Settings, Agents on the Pelorus page, or with a controller's credential:

```bash
curl -s -X POST "https://${HOST}/api/pelorus/agents" \
  -H "Authorization: Bearer ${TOKEN}" -H 'Content-Type: application/json' \
  -d '{"name": "Helper", "acts": true, "sees": false}'
```

The answer holds the agent's key as `token`, once: the server keeps only its hash. Hand the agent the address and the key as a Bearer token, in whatever form its client is configured:

```json
{
  "mcpServers": {
    "desktop": {
      "type": "http",
      "url": "https://HOST/api/pelorus/mcp",
      "headers": { "Authorization": "Bearer KEY" }
    }
  }
}
```

- Without `acts` the agent only looks: it is offered no tool that does anything, and a window it reads stays where it is.
- With `sees` it is given screenshots, which show more than the text does. An address that ends in `?screenshots=0` goes without them, and none can ask for them where the key was made without.
- The key opens this address and nothing else on the server, and no other credential opens it. It is checked at every request, of which an agent has 20 a second and 8 at once.
- `GET /api/pelorus/agents` lists the agents, as the page does, with when each was last at work. `DELETE /api/pelorus/agents/<id>` revokes one, as the page's bin does, which ends the call it is in.
- A key also goes with what let it in: with the session token of the controller who made it, with the master token once that changes, and with a server that is given a login or a master token it did not have. A key made under the login is not among these: **changing the login's password lets no agent out**. Look through the list then, and revoke those you do not want.
- `batch` takes up to ten steps in one call, such as filling in three fields, pressing a button, and looking at the result. It stops at the first step that fails, or when somebody takes over, and says which steps were done. Commands are not among its steps.
- Each tool says whether it only reads (`readOnlyHint`) and whether it may change what cannot be had back (`destructiveHint`), for a client that asks its user before such a call.

While an agent is at work, Pelorus's own chat included, the pages of the session's controllers and the [native client](client.md) say so, with buttons that pause it, stop it, and let it go on. Pausing holds each call, the one under way too: a text goes no further, and what a command answers is kept back, though the command itself runs on. Stopping ends the calls under way, a command among them, and refuses those that follow. No key or button stays pressed after either. An agent acts only while nobody uses the session's pointer or keyboard: it waits until they have been still for three seconds, and then looks again before it does anything. Calls run one at a time, whoever makes them, but for those that only wait, for the screen to change or for your answer.

### Questions from an agent

An agent that may act can ask the person at the desktop: for a yes before something hard to undo (`confirm`), or to do something that is not for it, such as signing in (`request_help`). The question shows over the picture in the pages of the session's controllers and in the native client, with the agent's name. The agent's own words stand apart as a quotation, and are shown as plain text. Viewers neither see it nor can answer.

- **Enter your password in the desktop, never in an answer.** A question has two buttons and nothing to type into. While an agent waits for your help it neither looks at the desktop nor acts on it, until you press *Done* or *No*.
- No key you type into the session answers a question, and a press counts only once it has been there for a second.
- A call waits 25 seconds for the answer and then says that there is none yet; `check_answer` waits on, collects the answer, or takes the question back. Until there is an answer, the agent cannot act.
- A question that nobody answers in 15 minutes is over, which the agent is told to take as a no. One that nobody is there for shows to who opens the desktop in that time, and one that shows is there again after a reload. Stopping the agents or revoking the agent's key takes it away.
- An agent has one question at a time, of up to 240 characters, and may ask five at once and then one a minute. Four questions wait at most, of all agents.

The answer tells the agent what you said. It does not hold an agent to a no that it does not want to keep: what it may do is what its key allows.

### A client that speaks stdio

`selkies mcp` is for a client that starts a program and speaks with it over its input and output. It runs where the client does, and carries each message to the session:

```json
{
  "mcpServers": {
    "desktop": {
      "command": "selkies",
      "args": ["mcp", "--key-file", "/home/me/.config/desktop-agent.key", "https://HOST/api/pelorus/mcp"]
    }
  }
}
```

It reads the key from that file, or from `SELKIES_MCP_KEY` where no file is named, and takes none as an argument, which everyone on the computer could read. For a server whose certificate no authority signed, `--certificate FILE` names a copy of that certificate (PEM), the only one that is taken then.

## Microphone and Webcam

Both send a local device into the session, are off by default, and need a secure context (HTTPS, or `localhost`) before the browser hands the device over. Each is toggled from the side menu while the session runs.

- **Microphone** (`--microphone-enabled` / `SELKIES_MICROPHONE_ENABLED`) publishes the browser's microphone as an ordinary PulseAudio source in the session, so applications record it like any capture device. It rides the audio path, so `--audio-enabled=false` disables it as well.
- **Webcam** (`--webcam-enabled` / `SELKIES_WEBCAM_ENABLED`) publishes the browser's camera as a V4L2 capture device, or on Windows 11 as [a camera of the computer](windows.md#webcam). Where several pages send theirs, it shows the one that sent first, until that one stops. How applications reach it, and what each of its sinks needs, is in [V4L2 Interposer](components/v4l2-interposer.md).

## MIDI Devices

The MIDI keyboards and controllers connected to the client's machine can be played in the session. This is off by default (`--midi-enabled` / `SELKIES_MIDI_ENABLED`) and turned on from the side menu's **MIDI Devices** button, which the browser remembers. The browser asks before it hands the devices over, and does so only in a secure context (HTTPS, or `localhost`). Safari has no Web MIDI, so the button is not there.

Each MIDI input the browser lists appears in the session as `Selkies MIDI <device>`:

- **PipeWire** has it as a MIDI source, like a device connected to the machine itself. JACK applications (Ardour, Carla, Bitwig Studio, REAPER, Qsynth) find it among the MIDI inputs of PipeWire's JACK interface, and a patchbay such as `qpwgraph` connects it by hand. This needs no device passed into a container.
- **The ALSA sequencer** has it as a port, for applications that read ALSA MIDI alone, where the session can open `/dev/snd/seq`: `--device=/dev/snd/seq` for a container, on a host with the `snd-seq` module loaded. The sequencer belongs to the host's kernel, so every container and user given the device sees the port.

A phrase keeps the timing it was played with. Every message carries the browser's time stamp and is held for as long as the network has lately delayed the slowest one, 20 ms at most, which on a local network is close to nothing. Notes, controllers, pitch bend, clock, and SysEx of up to 16 KiB are carried, though PipeWire hands an application no SysEx longer than its buffers: about 8 KiB as MIDI 1.0, and 2 KiB as MIDI 2.0 packets. MIDI output to the client's devices and MIDI 2.0 are not.

An input stays in the session while its page reloads or reconnects, with its held notes released, so what it was connected to stays connected. It goes when the device is disconnected or the button turned off. Firefox does not tell the page of a device connected or disconnected in the meantime: there, turn the button off and on again. A button that turns itself off again was refused by the browser, or found neither a PipeWire daemon nor a sequencer in the session, which the server's log then says. A Windows host has neither yet, so there it always does.

## Media Player

The side menu's **Media Player** section, a button of its own in the toolbar, is for the media player that runs in the session (Spotify, VLC, a browser playing a video, or any other that speaks MPRIS on the session bus, and on Windows any that its own media controls show). It shows the track with its artwork and controls it: play, pause, stop, next, previous, the place in the track, and shuffle, repeat, and the player's own volume where the player has them. Which player it is can be picked there. The last pick is gone back to whenever that application runs, for as long as the server does. Under **Automatic**, the default, and while the one picked is not running, it is the player that last started playing with sound, through its pauses too; another that is paused, or that plays without a sound, is left alone until it is picked. Viewers of a shared session are not shown what plays. The server fetches the artwork, for a page that has **Fetch artwork** on (the default, `--media-artwork` / `SELKIES_MEDIA_ARTWORK`). `--media-player=false` (`SELKIES_MEDIA_PLAYER`) turns the feature off.

**Control media with this device's media keys**, off by default (`--media-keys` / `SELKIES_MEDIA_KEYS`), hands the client's media keys to that player, whichever window has the focus, and shows its track in the client system's own media controls. The browser may ask for a click or a key on the page first. Media Session, the browser interface behind it, has no shuffle or repeat, so those stay in the section.

Without it, and over WebSockets, Safari shows a page that plays sound in those controls itself (Control Center on an iPad or a Mac). Pause there silences the page until Play or the next press in it, except while the microphone is on, when the sound may be a call's.

## What a Session Starts With

A session starts with video, audio, and gamepad input on, and the microphone and webcam off; each is then toggled from the side menu. The `--video-on-start`, `--audio-on-start`, `--microphone-on-start`, `--webcam-on-start`, and `--gamepad-on-start` settings (`SELKIES_VIDEO_ON_START` and so on) change that start state for a session's primary page: an image that should open silent sets `--audio-on-start=false`, one that should ask for the camera at once sets `--webcam-on-start=true` alongside `--webcam-enabled=true`. Whatever starts off is not captured at all until it is turned on, on either transport: no screen or audio capture runs for a page that does not receive it, a microphone or webcam is not asked for, and gamepads are not polled. A toggle made during the session wins over the start state, a shared viewer and a second display page always start their stream, and the choices of the gamepad and MIDI toggles are remembered by the browser.

`--webcam-on-start=demand` and `--microphone-on-start=demand` replace that start state with the session's own use of the device: the browser is asked for the camera while an application holds the virtual V4L2 device open, and for the microphone while one records from the virtual source, and released a few seconds after the last one lets go, so the light beside the user's camera follows the desktop rather than the session. A toggle made during the session still wins, a shared viewer is never asked, and only one page is asked at a time. Neither policy defaults to it because any process on the desktop can then cause a permission prompt; every ask and release is logged with the reader's name and sent to the audit webhook as `capture.demand`. What the sinks report is an open handle rather than an active stream, so an application that keeps the camera open or holds a live recording stream while muted in software keeps the device asked for.

## Commands on Connect and Disconnect

`--run-after-connect` (`SELKIES_RUN_AFTER_CONNECT`) runs a shell command when the first page connects, and `--run-after-disconnect` (`SELKIES_RUN_AFTER_DISCONNECT`) when the last one has left, or the server stops while one is connected. A command that takes longer than five minutes is ended. To stop a job from using the GPU while somebody is at the desktop:

```bash
export SELKIES_RUN_AFTER_CONNECT='pkill -STOP -x blender'
export SELKIES_RUN_AFTER_DISCONNECT='pkill -CONT -x blender'
```

## Another Machine's Screen

`--vnc-url` (`SELKIES_VNC_URL`) streams the screen of a VNC server in place of the desktop Selkies runs on: the console of a virtual machine before its system runs, or a machine Selkies is not installed on. It takes `tcp://host[:port]` or `vnc://host[:port]`, with port 5900 where none is given, and `ws://host[:port]/path` for a server behind a WebSocket, or `wss://` for one over TLS. `SELKIES_VNC_PASSWORD` is the server's password where it asks for one; set it in the environment, since a command line is visible to every user of the host.

On every transport, the keyboard, the pointer, and the clipboard's text then go to that machine, and none of them reaches the desktop of the Selkies host, not even while nothing is captured. The machine is asked for the size of the page where the server allows resizing, and shown at its own size where it keeps it. It is one display, so a second one is not offered, and a pen is the mouse. Where somebody moves the pointer at the machine itself and its server tells of it, the page shows the pointer there until you move your own. Gamepads, MIDI devices, audio, file transfers, applications, and [Computer Use](#computer-use) stay those of the Selkies host.

The page's keyboard may have any layout. A virtual machine is given the keys of a keyboard, and its system reads them with the layout it is set to: where that is not the US one, name it with `--vnc-keyboard-layout` (`SELKIES_VNC_KEYBOARD_LAYOUT`) by its XKB name, as `de` or `ch(fr)`. Each character then goes to the machine by the key it has on that layout. This is read on a Linux host; a Selkies on Windows types on the machine as on a US keyboard. Start QEMU without its own `-k` then: with it, QEMU goes by a list of its own, which lacks some of the layout's characters.

Text of any script crosses the clipboard where the server has the Extended Clipboard of the VNC protocol, or is TightVNC for Windows 2.8.53 or newer; any other takes the characters of Latin-1 alone, and a question mark stands for each other one.

For a Windows machine, TightVNC installed as a service is the one to choose: every character arrives, also one that Windows' own layout lacks, its clipboard carries any script, and a moving part of the screen comes quickest. UltraVNC loses the accented letters that Windows' own layout lacks, and its newest releases ask for Windows accounts by MS-Logon III and IV, which Selkies does not have: give it a VNC password. TigerVNC shows a moving picture there at one or two a second, and types the characters of a US layout alone; for another one turn on its setting `RawKeyboard`, and name the layout with `--vnc-keyboard-layout`. All three show the lock screen and the prompt for administrator rights, and take the keys there.

The connection is encrypted by `wss://`, and on a server that has VeNCrypt with a certificate (its X509 types), which is taken before any other type and may ask for `--vnc-username` beside the password. The certificate has to be for the host in the URL and lead to a root the Selkies host trusts. One that a server signed itself is refused, with its SHA-256 fingerprint in the log: compare that with the server's own and set it as `--vnc-certificate`, and no other certificate is taken from then on, nor anything sent in the clear. The word `trusted` in its place asks for the same encryption with a certificate that leads to such a root. Any other server is spoken to unencrypted, VeNCrypt without a certificate included, and its password protects little by itself. Reach such a server past a network others can read through a tunnel.

With `--vnc-username` set, only such an encrypted connection is taken. A Mac with Screen Sharing, or a Windows server with MS-Logon II, asks for a user name without encrypting anything; `--vnc-weak-login=true` (`SELKIES_VNC_WEAK_LOGIN`) gives the user name and the password to such a server all the same. Neither login shows that it is the server that asks, so whoever can answer in its place gets the password, usually that of an account of the machine, and MS-Logon II hides it from nobody who reads the connection. Turn it on only where the connection runs through a tunnel or over a network of your own.

A machine that is not up yet, or whose server goes away, is tried again for as long as a page is open, after half a second at first and every half a minute at last, with its last picture shown meanwhile where there was one. One that refuses the login, or shows a certificate that is not accepted, is not tried again before somebody who drives the session asks for it with the button on the page, since a wrong password sent with every page that opens can lock the account out. For the same reason a login asked for soon after the last one waits its turn, three seconds at first and five minutes at most. The page says which of these it is; the machine's name, its address, and the fingerprint of its certificate are in the server's log alone, as a viewer's page says it too.

## Command-Line Options and Environment Variables

Use `selkies --help` for all command-line options, and `selkies --version` to print the installed version and the web client it carries.

Every command-line option has a matching environment variable, formed by capitalizing the option and prepending `SELKIES_` (such as `SELKIES_VIDEO_BITRATE` for `--video-bitrate`). The [Settings Reference](settings.md) lists every setting with its flag, environment variables, type, and default; it is generated from [`crates/selkies/src/settings/table.rs`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/settings/table.rs), where the settings are defined.

`SELKIES_VIDEO_BITRATE` is in **kilobits per second (kbps)**, range `100-1000000`, default `8000` (8 Mbps); no unit multiplier is applied, e.g. `4000` is 4 Mbps.

## Configuring Encoders, Display Capture, or Transport Protocols

[Components](components/index.md#encoders) lists every encoder, capture backend, audio path, and transport the runtime implements, with the setting that selects each one, and the ladder a session steps down when a codec cannot be served. The encoder, the bitrates, the frame rate, and the UI scaling are the client's to choose from the dashboard among what the server allows; a deployment sets `SELKIES_ENCODER` only to narrow that menu, and a single value locks it. The [Settings Reference](settings.md) groups every setting by what it governs, the stream settings first.
