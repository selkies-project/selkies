---
title: Native client
description: The Selkies client as a program of its own on Linux, Windows, macOS, and Android, where to get it, and what it can do.
---

# Native client

The native client is experimental and in no release. The [web client](usage.md) stays the way to use Selkies.

It opens a Selkies desktop in a window of its own, with nothing of a browser around it, and keeps the desktops you use in one place, its hub. The server is the same one a browser opens.

## Get it

Every change to the client on `main` builds its programs. Open the newest successful run of [the CI workflow](https://github.com/selkies-project/selkies/actions/workflows/ci.yaml?query=branch%3Amain+is%3Asuccess) that has them, signed in to GitHub, and download the artifact of your system at the bottom of the page. GitHub deletes them after 14 days.

| Artifact | What is in it |
| --- | --- |
| `client-linux-x86_64`, `client-linux-aarch64` | An AppImage, and a `.tar.gz` to unpack anywhere or over a prefix such as `~/.local` |
| `client-windows-x86_64` | An installer for you alone, which asks for no administrator, and the bare program |
| `client-macos` | A disk image with the application, for Apple silicon and Intel |
| `client-android` | A package for arm64 and x86_64 devices |
| `client-ios-simulator` | A build for the simulator of Xcode. There is none for a device yet |

Nothing is signed yet, so each system asks before it runs the program:

- **Windows** 10 and later shows *Windows protected your PC*. Choose **More info**, then **Run anyway**.
- **macOS** 11 and later refuses to open it. Open **System Settings**, **Privacy & Security**, and choose **Open Anyway** there.
- **Android** 9 and later asks to allow installing from the program you opened the package with. A package of another run has another key: remove the one you have first, which removes its saved desktops too.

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

The window opens where you left it, whole on a screen that is there. It has no title bar: the hub's header moves it and has the buttons to minimize, maximize, and close, and while you are in a desktop a bar with the same buttons comes down as the pointer touches the upper edge.

It takes no links from other programs unless you ask: `selkies-client --register-handlers` has your system open `selkies://` links with it, as the box in the Windows installer does, and `--unregister-handlers` undoes that. The macOS application cannot take them yet.

## What works where

*Tested* means that the program did it on that system, with a running server where it takes one. *Built* means that the code is in the program there and nobody has tried it yet. *Missing* means that the program does not do it there.

| | Linux | Windows | macOS | Android | iOS |
| --- | --- | --- | --- | --- | --- |
| Starts and shows its hub | tested | tested | tested | built | built |
| Connects | tested | built ¹ | built | built | built |
| Picture | tested | built ¹ | built | built | built |
| Sound | tested | built ¹ | built | built | built |
| Keyboard and mouse | tested | built ¹ | built | built ² | built ² |
| Touch | missing ³ | missing ³ | missing ³ | missing ³ | missing ³ |
| Files | tested | built | built | missing | missing |
| Camera | missing | missing | missing | missing | missing |
| Printing ⁴ | built | built | built | missing | missing |
| Several displays | tested ⁵ | built | built | missing | missing |
| Windows of the session as your own | tested ⁶ | built | built | missing | missing |

1. The program for Windows does this on Linux under Wine. It was not tried on Windows itself.
2. With a keyboard and a mouse attached. The one on the screen writes in the client's own fields and not in the desktop.
3. A tap reaches the client's own controls and not the desktop.
4. A document printed in the session is put among your downloads, and you print it from there.
5. Two displays. No more were tried.
6. On an X11 desktop under KWin. Wayland desktops and other window managers were not tried.

## What it can do

- **Picture**: H.264 and JPEG with nothing installed. Where the system has FFmpeg's libraries it decodes H.264, H.265, VP8, VP9, and AV1 through them, on an NVIDIA GPU where it can. Still pictures become lossless as they do in a browser.
- **Sound** and the **microphone**.
- **Keyboard, mouse, and gamepads**. Ctrl+Alt+G takes the whole keyboard and gives it back.
- **Clipboard**, for text, on the desktop systems.
- **Files**, on the desktop systems: what you drop on the window goes into the session, the Files panel downloads and uploads, and an application there that asks for a file, or saves one, gets your system's own dialog.
- **More displays**, each in a window, as many as the server allows, on the desktop systems.
- **The session's windows** as windows of your own desktop, where the server runs Selkies' window manager.
- **What plays** in the session, with its controls. *Control media with this device's media keys* puts it among your system's media controls, on the desktop systems.
- **Your language, and what your system is set to**: the interface is in the system's language, one of 19, reads out to a screen reader, and follows less motion, more contrast, and less transparency. Its translations beyond the web dashboard's were not read by native speakers yet; [corrections](https://github.com/selkies-project/selkies/issues) are welcome.

## What is missing

- Trial elsewhere than on Linux: media keys and screen readers were tried there alone so far, and the rest as the table says.
- The camera, and touch in the desktop, on every system.
- Hardware decoding without FFmpeg, so a high resolution takes much of the processor on Windows, macOS, and phones.
