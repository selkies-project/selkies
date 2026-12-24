---
title: Windows streaming
description: Streaming a Windows desktop from the Selkies server, its displays, audio, input, clipboard, and gamepads.
---

# Windows streaming

On Windows the server streams the desktop of the signed-in user through Win32. A browser opens the usual Selkies URL, and nothing is installed on the client. The screen comes from Windows.Graphics.Capture, the sound from WASAPI, and the keyboard and pointer go in through `SendInput`.

## Requirements

- Windows 10 or 11 on x64, with the [Microsoft Visual C++ Redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe). Without it the server does not start, and Windows reports a missing `VCRUNTIME140.dll`, `VCRUNTIME140_1.dll`, or `MSVCP140.dll`.
- A sound output for the desktop's audio. A machine without sound hardware needs a virtual one; see [Windows drivers](windows-drivers.md).
- Nothing else for the screen, the keyboard, the pointer, the clipboard, or file transfer. Gamepads, virtual monitors, and printing each need a driver of their own, listed under [Windows drivers](windows-drivers.md).

Run the server in the session whose desktop it streams. A service of session 0 has no desktop to capture, and a window of a program running as administrator takes input only from a server that runs as administrator too.

## Run

```
selkies.exe --port 8080 --basic-auth-password-file C:\path\to\password.txt
```

Every setting and its environment variable are in [Settings](settings.md). As on Linux, the server refuses to start without a password unless authentication is turned off on purpose. The settings of the X11, Wayland, and desktop shell backends, `--unix-socket`, and `--publish-input-devices` have no effect on Windows.

## What works

| Capability | On Windows |
| --- | --- |
| Screen | Any monitor of the host, one stream each |
| Encoders | NVENC where the graphics driver has it, the software encoders of the build elsewhere |
| Desktop audio | What the default playback device, or the one `--audio-device-name` names by its endpoint ID, plays |
| Microphone | Played into that playback device |
| Keyboard and pointer | `SendInput`, with Unicode input for characters the layout lacks |
| Clipboard | Text and images both ways |
| Gamepads | One Xbox 360 controller per slot through ViGEmBus, with rumble |
| Printing | PDF documents a printer writes into the session's spool directory |
| Recording | One file with picture and sound, over `/api/recording` |
| Access control | [Secure mode](secure-mode.md) and basic authentication as on Linux |

Not there yet: a virtual camera for the client's webcam, a pen's pressure and tilt (a pen moves the pointer instead), a gamepad's motion sensors, forwarding of USB devices, the accessibility API, and starting applications from the dashboard.

## Displays

The displays of a session are the host's monitors: the primary first, then those of an installed Virtual Display Driver, then the rest. The dashboard shows them as **Display 1**, **Display 2**, and so on.

- The display selector switches the window's stream to another display in place, and its last entry shows every display in a grid. A button beside each display opens it in a window of its own.
- **Add screen** opens the second display in another window. **Extend** gives it the desktop beside the primary, **Duplicate** shows the primary on both.
- With three monitors or more, all of them can stream at once.

A viewer sees a display other than the primary only while a controller streams that display, and the primary at any other time. The link to a display copied for viewing or for control never holds the token of the page it was copied from.

A page's size changes the mode of a virtual monitor alone, to the largest mode the driver offers that fits the page. A physical monitor keeps its mode and its place, and the page shows the whole picture with bars where the shapes differ.

**Manage displays** lists the monitors with the adapter and the size of each. Where a Virtual Display Driver is installed it also changes how many virtual monitors there are and the modes they offer, which rewrites the driver's settings and restarts it. The settings before the change are kept beside them. Only a controller can open it.

While a client is connected, a virtual monitor is the primary display. The layout before that is saved first and restored once the last client leaves.
