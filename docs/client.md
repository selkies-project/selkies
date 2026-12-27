---
title: Native client
description: The Selkies client as a program of its own on Linux, Windows, macOS, and Android, where to get it, and what it can do.
---

# Native client

The native client is experimental. The [web client](usage.md) stays the way to use Selkies.

It opens a Selkies desktop in a window of its own, with nothing of a browser around it, and keeps the desktops you use in one place, its hub. The server is the same one a browser opens.

## Get it

Releases from 2.4.0 on carry its programs beside the server's, under names that begin with `selkies-client-`. No app store has it.

| System | File in the newest release | To start it | To update it |
| --- | --- | --- | --- |
| Linux, x86_64 and aarch64 | [`selkies-client-<version>-<arch>.AppImage`](https://github.com/selkies-project/selkies/releases/latest) | Make it executable and run it | Take the newer file in place of the old one |
| Linux, to unpack | [`selkies-client-<version>-<arch>-linux-gnu.tar.gz`](https://github.com/selkies-project/selkies/releases/latest) | Unpack it anywhere, or over a prefix such as `~/.local`, and run `bin/selkies-client` | Unpack the newer one in the same place |
| Windows 10 and 11, x86_64 | [`selkies-client-<version>-x86_64.msi`](https://github.com/selkies-project/selkies/releases/latest) | Run the installer. It is for you alone and asks for no administrator | Run the newer installer, which replaces the old version |
| Windows, without installing | [`selkies-client-<version>-x86_64.exe`](https://github.com/selkies-project/selkies/releases/latest) | Run it | Take the newer file |
| macOS 11 and later, Apple silicon and Intel | [`selkies-client-<version>-macos.dmg`](https://github.com/selkies-project/selkies/releases/latest) | Open it and drag the application to your applications | Do the same with the newer one |
| Android 9 and later | In no release yet | See below | |
| iPhone and iPad | There is none for a device yet | | |

Where there is no FUSE, as in most containers, the AppImage says that it cannot be mounted: set `APPIMAGE_EXTRACT_AND_RUN=1` in front, and it unpacks itself at each start instead.

What you saved, your desktops and settings, stays in your profile when you update. A release says in its notes for which systems it has the client.

Nothing is signed by a developer your system knows yet, so it asks before it runs the program the first time:

- **Windows** shows *Windows protected your PC*. Choose **More info**, then **Run anyway**.
- **macOS** refuses to open it. Open **System Settings**, **Privacy & Security**, and choose **Open Anyway** there.

To see that a file is the one the project's workflow built, compare it with the release's `SHA256SUMS`, or ask GitHub:

```bash
gh attestation verify selkies-client-* --repo selkies-project/selkies
```

### A newer version

The client does not look for updates unless you turn on *Tell me of newer versions* in its hub, at the end of the page of hosts, by the version you have. It then asks GitHub for the number of the newest release, at most once a day and in the hub alone, and a notice offers to open that release's page. It installs nothing. The request names neither you, your version, nor your system; GitHub sees the address it comes from, as of any visit. Pre-releases are not told of, and builds of `main` have no version to compare, so they neither ask nor show the switch.

### Builds of `main`

The [pre-releases](https://github.com/selkies-project/selkies/releases) carry the same files, with the version `0.0.0.dev0`, where the client changed since the last one that has them. The run of [the CI workflow](https://github.com/selkies-project/selkies/actions/workflows/ci.yaml?query=branch%3Amain+is%3Asuccess) that made one keeps for 14 days, for those signed in to GitHub, what no release has:

- `client-android`, the package for arm64 and x86_64 devices. Android asks to allow installing from the program you opened it with. Each run signs with a key of its own, and Android takes no update from another key: remove the package you have first, which removes its saved desktops too.
- `client-ios-simulator`, a build for the simulator of Xcode.

### On Linux

On Linux the program needs what a desktop has: glibc 2.17 on x86_64 or 2.28 on aarch64, ALSA's library, udev's, and the libraries of X11 or Wayland. Make the AppImage executable and run it:

```bash
chmod +x selkies-client-*.AppImage
./selkies-client-*.AppImage
```

## Open a desktop

Started without arguments it shows its hub, where you add a server, or a [SealSkin](https://github.com/selkies-project/sealskin) server with its applications. From a command line it opens a server at once:

```bash
selkies-client --connect https://192.168.0.10:8080 --username ubuntu --password mypasswd
```

`selkies-client --help` lists the rest. A certificate that no authority vouches for is refused until you trust it: the program shows its fingerprint, which you compare with the server's, as `openssl x509 -noout -fingerprint -sha256 -in <certificate>` prints it there, and nothing is sent before you agree. One that takes the place of a certificate you trusted is a warning, and takes a second step to trust. `--fingerprint` trusts one from the command line. It takes the transport the server asks for, WebRTC, WebSockets, or WebTransport, unless `--transport` names one. The passwords and keys it saves are encrypted with a key that lies beside them, in your profile or in the folder `--data-dir` names, so keep that folder to yourself. It holds the log too, `client.log`.

The window opens where you left it, whole on a screen that is there. It has no title bar: the hub's header moves it and has the buttons to minimize, maximize, and close, and while you are in a desktop a bar with the same buttons comes down as the pointer touches the upper edge. On Windows 11 that bar's Maximize button offers the snap layouts.

On a computer it takes no links from other programs unless you ask: `selkies-client --register-handlers` has your system open `selkies://` links with it, as the box in the Windows installer does, and `--unregister-handlers` undoes that. A link, or a `.selkies` file, says where it leads and connects only once you agree, unless it leads to a server you have saved. The Android and iOS packages take both without being asked to. The macOS application cannot take them yet.

## What works where

*Tested* means that the program did it on that system, with a running server where it takes one. *Built* means that the code is in the program there and nobody has tried it yet. *Missing* means that the program does not do it there.

| | Linux | Windows | macOS | Android | iOS |
| --- | --- | --- | --- | --- | --- |
| Starts and shows its hub | tested | tested | tested | tested ⁷ | tested ⁷ |
| Connects | tested | tested | built | tested ⁷ | built |
| Picture | tested | tested | built | tested ⁷ | built |
| Sound | tested | tested | built | built | built |
| Keyboard and mouse | tested | tested ¹ | built | tested ² | built ² |
| Touch | tested ³ | built | built | tested ⁷ | built |
| Pen, with its pressure | tested ³ | built | built | missing | missing |
| Files | tested | tested | built | missing | missing |
| Camera | tested | built | built | built | built |
| MIDI devices | tested ⁸ | built | built | missing | missing |
| Printing ⁴ | tested | built | built | missing | missing |
| Several displays | tested ⁵ | built | built | missing | missing |
| Windows of the session as your own | tested ⁶ | built | built | missing | missing |

1. On Windows 11 an earlier build typed some characters wrong, let held keys go, and took no input method. That was changed since, and not tried there again.
2. On Android typed text was tried, and no mouse. The keyboard on the screen, which the session's panel shows, was not tried on either.
3. With the touchscreen and the pen an X server can be given, and not with real ones.
4. When a document is printed in the session, a notice names it. Once you open it, it is put among your downloads and opened in your system's PDF viewer, and you print it from there.
5. Two displays. No more were tried.
6. On an X11 desktop under KWin. Wayland desktops and other window managers were not tried.
7. On an Android emulator and in the iPhone simulator. Neither was tried on a device.
8. With devices that a program made, not with a real one.

## What it can do

- **Picture**: H.264 and JPEG with nothing installed. On Windows its own decoders show H.264, and H.265, VP9, and AV1 where their extensions are installed, on the graphics card where its driver decodes them. macOS and iOS decode H.264 and H.265, and AV1 and VP9 where the chip does, and Android what the device has a decoder for. On Linux an NVIDIA graphics card decodes what its driver takes, with nothing else installed, and an Intel or AMD one what its VA-API driver takes, for which FFmpeg's libraries have to be there. Where the system has those it decodes H.264, H.265, VP8, VP9, and AV1 through them, in full color and at 10 bits too. What it cannot decode it does not offer, and a stream it cannot show is changed to one it can, or the client says why there is no picture. `selkies-client --decoders` lists what this device decodes and how. Still pictures become lossless as they do in a browser. A decoder that cannot keep up has the server send fewer frames. A window nobody can see, minimized, covered, or put away on a phone, has no picture sent to it and has it back at once when it is seen; the sound goes on. While a window shows a session the screen stays on. Where the frame rate follows the display, it is that of the screen the window is on. On an X server without a compositor a frame waits for the screen's next turn and is made of the newest picture there is just before it, so that none shows as two halves; in a game, where the pointer is the session's alone, each comes at once. `SELKIES_WAIT_FOR_SCREEN=false` has them all come at once.
- **Sound**, stereo or in 5.1 or 7.1 as the server's `--audio-channels` says, on the speakers the device has, and the **microphone**, on the devices you pick. Android asks you before the client hears the microphone for the first time. The lists follow what is plugged in, and a device that goes is left for the system's own until it is back.
- **Camera**: it opens once you turn it on. If a program in the session asks for one, a notice offers to turn it on, and the session then has it whenever it asks, until you disconnect; without your yes it is not asked again. Every opening is told, and as long as the session has your camera, a red badge at the top of the window says so and turns it off when pressed. It is closed while you are in the hub, and there is none in seamless mode. A phone gives the camera on its front, upright however you hold it, and closes it while the client is out of sight. If the first camera is in use by another program, the next one is taken; the notice names it.
- **Keyboard, mouse, and gamepads**, on any layout, and with your system's input method: what it has not finished shows at the desktop's text caret where the server knows it, and else where you last clicked. Ctrl+Alt+G gives the desktop the pointer and your system's own shortcuts too, such as Alt+Tab and the Windows key, and takes both back, as opening the controls does. On macOS only switching programs stops, and what no program may have stays your system's: Ctrl+Alt+Del and Windows+L.
- **MIDI devices**, on a computer: the **MIDI Devices** button of the interface has the session play the keyboards and controllers of this machine, as [the browser does](usage.md#midi-devices). They stay yours until you turn it on, whatever the server says, and the choice is kept for that server alone. Each device then has a button of its own on the **Input** page, which leaves it out for another program; Windows gives a device to one program at a time.
- **SealSkin applications** keep their files: each has a home folder of its own on the server, the one SealSkin's own launchers use as well, unless you pick another above the applications, or none, which is deleted with the session. Below them you make and remove folders. If a running session has the folder already, the client asks before a second one shares it. A **link or a file** of yours opens there too: put it in above the applications, or above the sessions, and pick the application or the running session that is to have it. No other gets it, and on a phone it is links alone.
- **Gaming mode** (the interface's button, or Ctrl+Shift+X): the whole screen, with every key and the mouse the desktop's, so that a game's view goes on turning past the edge. The same chord ends it, and so do three quick presses of Escape. Ctrl+Shift+click locks the mouse alone, until you press Escape.
- **Chords of its own**: Ctrl+Shift+M opens and closes the controls, and Ctrl+Shift+F fills the screen and gives it back. *Shortcuts active* turns them off, with gaming mode's, and the desktop gets them; then the handle at the window's edge opens the controls.
- **The assistant**, where the server has it on: *Session* opens its page in your browser, which asks for the password itself. With a session token there is no such button, since the client hands none to another program.
- **Soft keys**: chords your own system would keep, such as Alt+Tab, Alt+F4, Ctrl+Alt+Del, and Ctrl+Shift+Esc, at one press under *Input*, and up to 24 of your own beside them. On a phone also the keys its keyboard lacks, of which *CTRL*, *ALT*, and *WIN* stay held until you press them again.
- **Clipboard**, for text, formatted text, and pictures; on Android pictures do not cross. Copies cross while you are at one of the session's windows; the last one made meanwhile crosses as you come back, and what you copied elsewhere wins over what the session copied in that time. What a password manager marks as secret stays where it is. A phone tells you when the client reads what another program copied: Android shows a line, and iOS asks. A paste waits for its copy, for ten seconds at most, and is left out where the copy does not arrive. Files copied in a Windows session are offered with their number and size, up to 4 GiB of them, and once you take them they are on your clipboard, for as long as the program runs.
- **Printing**: what you print in the session is offered to you, and nothing of it is fetched before you say so. It is then kept in your downloads folder, or in the program's own where that is full, and opened in your system's PDF viewer, to print from there. If you close the notice you are not asked again for ten minutes; what waits is among the session's files meanwhile. Over HTTPS you can let one server's documents open without asking, in the menu of the session. On an address of your own computer, where a forwarded port may lead to another server tomorrow, that takes a certificate you trusted yourself.
- **Files**, on the desktop systems: what you drop on the window goes into the session, the Files panel downloads and uploads, and an application there that asks for a file, or saves one, gets your system's own dialog. On a phone you pick files in its own picker, for the Files panel, for an application that asks, and to open in SealSkin; on Android an application saves where you say as well. No phone was tried with it yet.
- **Touch**, as in a browser: a tap clicks, a drag holds the button, a long press is a right click, two fingers scroll, and a pinch zooms. On a phone the Input tab makes the glass a trackpad instead, at the speed you pick, or has one finger scroll.
- **A pen**, as in a browser: it draws in the session with its pressure, its tilt, its eraser, and its buttons where the server has a tablet for it, as the images do, and is a mouse or a finger elsewhere.
- **More displays**, each in a window, as many as the server allows, on the desktop systems. A new one opens on a monitor of its own where there is one, and what you drag goes from one window into the next. Where the server runs on Windows, *Displays* lists its monitors: a press opens one in a window, or brings its window to the front.
- **Seamless mode**, on the desktop systems: the session's windows as windows of your own desktop, with nothing of the session's own desktop around them. A switch in the interface turns it on, or `selkies-client --seamless` from the start. Who controls the session has it, where the server runs Selkies' window manager (`--wm` or `--desktop`, as the desktop image does). It takes a graphics card, and on X11 a compositor; without one the client says so.
- **What plays** in the session, with its controls and the track's picture. *Control media with this device's media keys* puts it among your system's media controls, on the desktop systems, and the picture with it. *Fetch artwork* turns the picture off.
- **Your language, and what your system is set to**: the interface is in the system's language, one of 19, reads out to a screen reader, and follows less motion, more contrast, and less transparency, and on Linux and Windows the system's size of text. Its translations beyond the web dashboard's were not read by native speakers yet; [corrections](https://github.com/selkies-project/selkies/issues) are welcome.

## What is missing

- Trial elsewhere than on Linux: media keys and screen readers were tried there alone so far, and the rest as the table says.
- The camera in seamless mode. MIDI devices on phones. A pen on a phone counts as a finger, without its pressure.
- Trial of the graphics card's decoders on real devices: on Windows they were tried under Wine alone so far, and through VA-API on NVIDIA's cards alone.
- Trial of the waiting for the screen on a real one, where no compositor runs: on an X server without a screen the frames come with its turns, and whether a torn picture is gone only a screen shows.
