---
title: Native client
description: The Selkies client as a program of its own on Linux, Windows, macOS, and Android, where to get it, and what it can do.
---

# Native client

The native client is experimental. The [web client](usage.md) stays the way to use Selkies.

It opens a Selkies desktop in a window of its own, with nothing of a browser around it, and keeps the desktops you use in one place, its hub. The server is the same one a browser opens.

## Get it

Releases from 2.4.0 on carry its programs beside the server's, and so do the [pre-releases](#builds-of-main). Its files have names that begin with `selkies-client-`; those that begin with `selkies-` and a version, the `.deb`, the `.rpm`, and another `.msi` and `.exe` among them, are the server, which is also what [the installer](native.md) installs. There is no `.deb` or `.rpm` of the client, and no app store has it.

| System | File in the newest release | To start it | To update it |
| --- | --- | --- | --- |
| Linux, x86_64 and aarch64 | [`selkies-client-<version>-<arch>.AppImage`](https://github.com/selkies-project/selkies/releases/latest) | Make it executable and run it, [as below](#on-linux) | Take the newer file in place of the old one, and start it once |
| Linux, to unpack | [`selkies-client-<version>-<arch>-linux-gnu.tar.gz`](https://github.com/selkies-project/selkies/releases/latest) | Unpack it, [into `~/.local`](#on-linux) for the command and a menu entry | Unpack the newer one in the same place |
| Windows 10 and 11, x86_64 | [`selkies-client-<version>-x86_64.msi`](https://github.com/selkies-project/selkies/releases/latest) | Run [the installer](#on-windows). It is for you alone and asks for no administrator. **Selkies Client** is then in the Start menu | Run the newer installer, which replaces the old version |
| Windows, without installing | [`selkies-client-<version>-x86_64.exe`](https://github.com/selkies-project/selkies/releases/latest) | Run it | Take the newer file |
| macOS 11 and later, Apple silicon and Intel | [`selkies-client-<version>-macos.dmg`](https://github.com/selkies-project/selkies/releases/latest) | Open it and drag the application to your applications | Do the same with the newer one |
| Android 9 and later | In no release yet | See below | |
| iPhone and iPad | There is none for a device yet | | |

A release says in its notes for which systems it has the client.

Nothing is signed by a developer your system knows yet, so it asks before it runs the program the first time:

- **Windows** shows *Windows protected your PC*. Choose **More info**, then **Run anyway**. [More of what it may say](#on-windows).
- **macOS** refuses to open it. Open **System Settings**, **Privacy & Security**, and choose **Open Anyway** there.

To see that a file is the one the project's workflow built, compare it with the release's `SHA256SUMS`, or ask GitHub:

```bash
gh attestation verify <file> --repo selkies-project/selkies
```

On Windows one line in PowerShell finds the newest installer, checks it, and opens it. It needs no administrator:

```powershell
$env:SELKIES_CLIENT = '1'; irm https://docs.selkies.io/install.ps1 | iex
```

### A newer version

The client does not look for updates unless you turn on *Tell me of newer versions* in its hub, at the end of the page of hosts, by the version you have. It then asks GitHub for the number of the newest release, at most once a day and in the hub alone, and a notice offers to open that release's page. It installs nothing. The request names neither you, your version, nor your system; GitHub sees the address it comes from, as of any visit. Pre-releases are not told of, and builds of `main` have no version to compare, so they neither ask nor show the switch.

### Builds of `main`

The [pre-releases](https://github.com/selkies-project/selkies/releases) carry the same files, with the version `0.0.0.dev0`, where the client changed since the last one that has them. The run of [the CI workflow](https://github.com/selkies-project/selkies/actions/workflows/ci.yaml?query=branch%3Amain+is%3Asuccess) that made one keeps for 14 days, for those signed in to GitHub, what no release has:

- `client-android`, the package for arm64 and x86_64 devices. Android asks to allow installing from the program you opened it with. Each run signs with a key of its own, and Android takes no update from another key: remove the package you have first, which removes its saved desktops too.
- `client-ios-simulator`, a build for the simulator of Xcode.

### What it keeps, and where

Your desktops, your settings, and the log, `client.log`, are in one folder of your profile. The hub names it at the end of the page of hosts, under *Kept on this computer*.

| System | Folder |
| --- | --- |
| Windows | `%LOCALAPPDATA%\selkies-client` |
| Linux | `~/.config/selkies-client` |
| macOS | `~/Library/Application Support/selkies-client` |

On Windows a folder that a build before 2.4.0 made in `%APPDATA%\selkies-client` goes on being used.

The passwords and keys in it are encrypted with a key that lies beside them, so keep the folder to yourself. `--data-dir` names another one.

The files you download, and the documents you print from a session, are in your downloads folder and are yours. Where that is full, a printed document is in `printed` in the client's folder.

#### Beside the program, on Windows

The single `.exe` can keep everything in a folder beside itself, on a stick or in a folder of its own. Press *Keep everything beside the program* in the hub: it moves all of it into `selkies-client-data` and starts again. Or make an empty folder of that name before the first start. Without that folder it goes back to your profile.

Whoever can open the folder has your logins. On a disk of Windows' own kind, NTFS, the client closes it to other accounts where Windows lets it. A stick mostly has no such protection, so whoever holds it has what is on it.

A folder that someone else may have put there is not used, and the hub says so: one that belongs to another account or holds a file of the client's that does, one that others can write into while they cannot into the program's own folder, and one whose files Windows marked as coming from the internet. Not every program that unpacks an archive hands that mark on, so do not keep the client where you unpack downloads.

#### Remove all of it

What the client keeps stays when you update it, and when you remove it. *Remove everything* in the hub asks once, takes all of it away, and closes the client. This does the same, with the client closed:

```bash
selkies-client --forget
```

It removes the folder and, where the client registered itself for links and in the menu, that too. It takes only files whose names the client gives. All others stay, and printed documents too. If the client is gone already, delete the folder; on Windows in PowerShell:

```powershell
Remove-Item -Recurse "$env:LOCALAPPDATA\selkies-client", "$env:APPDATA\selkies-client" -ErrorAction SilentlyContinue
```

### On Windows

The installer and the single `.exe` are the same program. Take the installer, unless you may not install anything or want [everything in one folder](#beside-the-program-on-windows).

1. The **browser** may hold the file back, as one that is not commonly downloaded. Choose to keep it: in Edge that is under the three dots beside the file, **Keep**, and then **Show more** and **Keep anyway**.
2. **Windows protected your PC** has no button to go on until you press **More info**. Then it has **Run anyway**.
3. The installer shows the folder it installs to, and asks whether the client is to open `selkies://` links, by which a web page can offer you a desktop. Leave that off if you do not know such a page.
4. **Finish** opens the client. Later it is **Selkies Client** in the Start menu.

On some computers with Windows 11 **Smart App Control** blocks both files, as it does every program that has no signature and that Microsoft does not know. It has no exception for a single program ([Microsoft's answers](https://support.microsoft.com/en-us/windows/smart-app-control-frequently-asked-questions-285ea03d-fa88-4d56-882e-6698afdb7003)). Use the browser there, which opens the same desktops.

To remove the client, press *Remove everything* in its hub if you want none of your desktops and settings to stay, and then find **Selkies Client** in Windows' settings under **Apps**. Windows asks nothing there, so the removal itself leaves [what the client keeps](#what-it-keeps-and-where).

This is all it changes on the computer:

| What | When | Gone |
| --- | --- | --- |
| `%LOCALAPPDATA%\Programs\Selkies Client`, **Selkies Client** in the Start menu, and the key `HKCU\Software\Selkies\Client`, by which Windows knows that they are installed | With the installer | With its removal |
| The key `HKCU\Software\Classes\selkies`, which opens `selkies://` links with it | If you tick it in the installer, or run `--register-handlers` | With its removal, or `--unregister-handlers` |
| [Its folder](#what-it-keeps-and-where) | From the first start | *Remove everything*, or `--forget` |
| A folder `selkies-client-` and a long number in `%TEMP%` | Only where Windows names no profile | As the client ends, or at the next start |

It has no service, no driver, and no task, and starts with nothing. What Windows itself notes of every program that ran or was installed is not listed, nor is `%LOCALAPPDATA%\Programs`, its folder for the programs of one user, which stays when it is empty.

### On Linux

On Linux the program needs what a desktop has: glibc 2.17 on x86_64 or 2.28 on aarch64, ALSA's library, udev's, and the libraries of X11 or Wayland. Make the AppImage executable and run it:

```bash
chmod +x selkies-client-*.AppImage
./selkies-client-*.AppImage
```

Where there is no FUSE, as in most containers, it says that it cannot be mounted: put `APPIMAGE_EXTRACT_AND_RUN=1` in front, and it unpacks itself at each start instead.

To have it in the menu of your desktop, keep it where it is to stay and turn on *Add to the menu and open selkies:// links* in its hub, at the end of the page of hosts, or run it once with `--register-handlers`. It then opens [links and `.selkies` files](#its-window) too, and turning the switch off, or `--unregister-handlers`, takes all of it away again.

The `.tar.gz` holds the same program in a folder of its own. Unpacked without that folder into `~/.local`, it gives you the command `selkies-client`, where `~/.local/bin` is on your `PATH`, and an entry in the menu of your desktop:

```bash
mkdir -p ~/.local
tar -xzf selkies-client-*-linux-gnu.tar.gz --strip-components=1 -C ~/.local
```

## Open a desktop

It needs a server, such as the [desktop container](start.md) on this computer or another. Tried servers are those of 2.3.2 and later.

1. Start the client. It shows its hub: press **Add**.
2. Type the address you would open in a browser, `localhost:8080` for a container on this computer, and the user name and password, `ubuntu` and `mypasswd` unless you set others. Press **Connect**.
3. The first time, it asks about an **unknown server**, since nobody vouches for the certificate a server makes for itself. Nothing was sent yet. Compare the fingerprint it shows with the one [the server says](#the-servers-fingerprint), and press **Trust and connect**.

The server is now among your hosts, where **Connect** opens it again. A [SealSkin](https://github.com/selkies-project/sealskin) server, with its applications, is added on the same page by its pairing code.

While you are in a desktop:

- The **handle** at the middle of the window's left edge, or Ctrl+Shift+M, opens the controls: picture, sound, input, files, and **Disconnect**. It says so by itself in the first session, and it can be dragged elsewhere. In a language written from the right it is at the right edge.
- A **bar** comes down as the pointer touches the upper edge. It leads back to the hub, and minimizes, maximizes, and closes the window.
- Ctrl+Shift+F fills the screen and gives it back.

### The server's fingerprint

The server says it in its log at each start, `The certificate's SHA-256 fingerprint is 9E:B2:…`. For the container:

```bash
docker logs selkies 2>&1 | grep fingerprint
```

On Windows [one command finds it](windows.md#from-another-computer) in the log of the service. Servers before 2.4.0 do not say it, and `openssl` does. In a container of 2.3.2:

```bash
docker exec selkies openssl x509 -noout -fingerprint -sha256 -in /etc/ssl/certs/ssl-cert-snakeoil.pem
```

A certificate that takes the place of one you trusted is a warning, and takes a second step to trust. A container that is removed takes its certificate with it, so the next one brings that warning, unless its home is [on a volume](start.md#keep-your-files).

### From a command line

It opens a server at once, here with the AppImage; unpacked, the command is `selkies-client`:

```bash
./selkies-client-*.AppImage --connect https://192.168.0.10:8080 --username ubuntu
```

On Windows, with the client installed:

```
"%LOCALAPPDATA%\Programs\Selkies Client\selkies-client.exe" --connect https://192.168.0.10:8080 --username ubuntu
```

It asks for a password you leave out. `--password` gives it one, which your shell keeps in its history and other accounts of the computer may see. `--fingerprint` trusts a certificate, and `--help` lists the rest. It takes the transport the server asks for, WebRTC, WebSockets, or WebTransport, unless `--transport` names one. Where WebRTC finds no path, it offers WebSockets.

### Its window

The window opens where you left it, whole on a screen that is there. It has no title bar: the hub's header moves it and has the buttons to minimize, maximize, and close, as the bar at the upper edge does while you are in a desktop. On Windows 11 that bar's Maximize button offers the snap layouts.

On a computer it takes no links from other programs unless you ask: `selkies-client --register-handlers` has your system open `selkies://` links with it, as the box in the Windows installer does, and `--unregister-handlers` undoes that. On Linux it has `.selkies` files opened with it too, and gives the program an entry with its icon in your menu where it has none, as an AppImage has not. Both are for you alone, under `~/.local/share`, and start the file you ran it with. Once that file is gone, the next one you start takes its place. A link, or a `.selkies` file, says where it leads and connects only once you agree, unless it leads to a server you have saved. The Android and iOS packages take both without being asked to. The macOS application cannot take them yet.

## What works where

*Tested* means that the program did it on that system, with a running server where it takes one. *Built* means that the code is in the program there and nobody has tried it yet. *Missing* means that the program does not do it there.

| | Linux | Windows | macOS | Android | iOS |
| --- | --- | --- | --- | --- | --- |
| Starts and shows its hub | tested | tested | tested | tested ⁷ | tested ⁷ |
| Connects | tested | tested | tested ⁹ | tested ⁷ | tested ⁷ ⁹ |
| Picture | tested | tested | tested ⁹ | tested ⁷ | tested ⁷ ⁹ |
| Sound | tested | tested | built | built | built |
| Keyboard and mouse | tested | tested ¹ | built | tested ² | built ² |
| Touch | tested ³ | built | built | tested ⁷ | built |
| Pen, with its pressure | tested ³ | built | built | missing | missing |
| Copied text | tested | tested | built | tested ⁷ | built |
| Files | tested | tested | built | tested ⁷ | built |
| Camera | tested | built | built | tested ⁷ | built |
| MIDI devices | tested ⁸ | built | built | missing | missing |
| Printing ⁴ | tested | built | built | tested ⁷ | built |
| Several displays | tested ⁵ | built | built | missing | missing |
| Windows of the session as your own | tested ⁶ | built | built | missing | missing |

1. On Windows 11 an earlier build typed some characters wrong, let held keys go, and took no input method. That was changed since, and not tried there again.
2. On Android text was typed, on the keyboard on the screen too, and no mouse was tried. On iOS neither was.
3. With the touchscreen and the pen an X server can be given, and not with real ones.
4. When a document is printed in the session, a notice names it. Once you open it, it is put among your downloads and opened in your system's PDF viewer, and you print it from there.
5. Two displays. No more were tried.
6. On an X11 desktop under KWin. Wayland desktops and other window managers were not tried.
7. On an Android emulator and in the iPhone simulator. Neither was tried on a device.
8. With devices that a program made, not with a real one.
9. With a recording in a server's place, which shows the picture and nothing else.

## What it can do

- **Picture**: H.264 and JPEG with nothing installed. On Windows its own decoders show H.264, and H.265, VP9, and AV1 where their extensions are installed, on the graphics card where its driver decodes them. macOS and iOS decode H.264 and H.265, and AV1 and VP9 where the chip does, and Android what the device has a decoder for. On Linux an NVIDIA graphics card decodes what its driver takes, with nothing else installed, and an Intel or AMD one what its VA-API driver takes, for which FFmpeg's libraries have to be there. Where the system has those it decodes H.264, H.265, VP8, VP9, and AV1 through them, in full color and at 10 bits too. What it cannot decode it does not offer, and a stream it cannot show is changed to one it can, or the client says why there is no picture. `selkies-client --decoders` lists what this device decodes and how. Still pictures become lossless as they do in a browser. A decoder that cannot keep up has the server send fewer frames. A window nobody can see, minimized, covered, or put away on a phone, has no picture sent to it and has it back at once when it is seen; the sound goes on. While a window shows a session the screen stays on. Where the frame rate follows the display, it is that of the screen the window is on. On an X server without a compositor a frame waits for the screen's next turn and is made of the newest picture there is just before it, so that none shows as two halves; in a game, where the pointer is the session's alone, each comes at once, and so they do on a screen that only exists in memory, such as that of a virtual X server. `SELKIES_WAIT_FOR_SCREEN=false` has them all come at once, and `true` has them wait there too.
- **Sound**, stereo or in 5.1 or 7.1 as the server's `--audio-channels` says, on the speakers the device has, and the **microphone**, on the devices you pick. Android asks you before the client hears the microphone for the first time. As long as the session has it, a red badge at the top of the window says so, in full screen and in seamless mode too, and turns it off when pressed. In the hub, behind which the session goes on hearing it, a line under the tabs does. The lists follow what is plugged in, and a device that goes is left for the system's own until it is back. On Linux it goes by PipeWire's own interface where the sound server is PipeWire 1.0 or newer and gives the client's sound a thread of realtime priority, as desktops do, and by PulseAudio's otherwise, which holds some 20 ms more; `selkies-client` says in its log which of the two it is and why. Over WebSockets you pick whether the sound comes compressed (Opus) or as it is (PCM), for everybody in the session, and over WebSockets and WebTransport the size of its buffer. Up to 10 ms it is the length of the packets, which everybody on the display then gets, and on Linux the device is asked for as little at a time. 5 or 2.5 ms can break the sound up on a computer whose sound server has no realtime priority. A longer buffer is kept by this client alone.
- **Camera**: it opens once you turn it on. If a program in the session asks for one, a notice offers to turn it on, and the session then has it whenever it asks, until you disconnect; without your yes it is not asked again. Every opening is told, and as long as the session has your camera, a red badge at the top of the window says so and turns it off when pressed. It is closed while you are in the hub, and there is none in seamless mode. A phone gives the camera on its front, upright however you hold it, and closes it while the client is out of sight. If the first camera is in use by another program, the next one is taken; the notice names it.
- **Keyboard, mouse, and gamepads**, on any layout, and with your system's input method: what it has not finished shows at the desktop's text caret where the server knows it, and else where you last clicked. Ctrl+Alt+G gives the desktop the pointer and your system's own shortcuts too, such as Alt+Tab and the Windows key, and takes both back, as opening the controls does. On macOS only switching programs stops, and what no program may have stays your system's: Ctrl+Alt+Del and Windows+L.
- **MIDI devices**, on a computer: the **MIDI Devices** button of the interface has the session play the keyboards and controllers of this machine, as [the browser does](usage.md#midi-devices). They stay yours until you turn it on, whatever the server says, and the choice is kept for that server alone. Each device then has a button of its own on the **Input** page, which leaves it out for another program; Windows gives a device to one program at a time.
- **SealSkin applications** keep their files: each has a home folder of its own on the server, the one SealSkin's own launchers use as well, unless you pick another above the applications, or none, which is deleted with the session. Below them you make and remove folders. If a running session has the folder already, the client asks before a second one shares it. A **link or a file** of yours opens there too: put it in above the applications, or above the sessions, and pick the application or the running session that is to have it. No other gets it, and on a phone it is links alone.
- **A SealSkin room** opens from its invite link, which you put where a host's address goes or open from another program, and from the sessions of your own server where one of them is a room. The client asks for the name you go by there and shows the application's stream in its window, with a *Room* tab for who is there and the chat; a press on a line answers it, and a new line shows over the stream for a moment. You hear the others beside the session's own volume and see their cameras over the stream and in the tab, where you mute or hide any of them for yourself. **Your own camera and microphone** are off until you turn them on in the *Room* tab, apart from the session's, and a red badge at the top of the window says so and turns them off when pressed; whoever only watches has neither. The room gets a camera of 240x180 at 15 pictures a second, each whole in itself, which takes up to some 0.5 Mbit/s, and of the microphone what is louder than the noise around you. In the hub the camera is off, while the microphone goes on and a line there says so. While a phone has the client out of sight both are off. The others see each of them as it is. Where the system has no decoder for VP8, as on a Mac, an iPhone, and Linux without FFmpeg, the camera of somebody in a browser shows a new picture every four seconds. If the host starts another application or the stream ends, the client opens it again for as long as the room stands. **A room of your own** opens from *Open in a collaboration room* above your applications, which is for the next one you start. In the *Room* tab you then copy the invite links, one for those who take part and one for those who watch, hand the mouse and keyboard and each of the four gamepads to somebody, have the room hear one person alone, and start, show, and stop the room's applications, as far as the server's rules for rooms allow it. The stream takes the size of the window of whoever has the mouse and keyboard, unless *Keep the stream at my size* is on. SealSkin has no way to put somebody out of a room or to renew its links: end the session for that. Everything in a room passes through its SealSkin server, which can read it, and whoever has an invite link gets in.
- **Gaming mode** (the interface's button, or Ctrl+Shift+X): the whole screen, with every key and the mouse the desktop's, so that a game's view goes on turning past the edge. The same chord ends it, and so do three quick presses of Escape. Ctrl+Shift+click locks the mouse alone, until you press Escape.
- **Chords of its own**: Ctrl+Shift+M opens and closes the controls, and Ctrl+Shift+F fills the screen and gives it back. *Shortcuts active* turns them off, with gaming mode's, and the desktop gets them; then the handle at the window's edge opens the controls.
- **The assistant**, where the server has it on: *Session* opens its page in your browser, which asks for the password itself. With a session token there is no such button, since the client hands none to another program.
- **Agents** at work on the desktop, Pelorus's own among them: a notice over the picture names them, with buttons that pause them, stop them, and let them go on. What an agent [asks you](usage.md#questions-from-an-agent) is a notice of its own, with two buttons for the answer.
- **Soft keys**: chords your own system would keep, such as Alt+Tab, Alt+F4, Ctrl+Alt+Del, and Ctrl+Shift+Esc, at one press under *Input*, and up to 24 of your own beside them. On a phone also the keys its keyboard lacks, of which *CTRL*, *ALT*, and *WIN* stay held until you press them again.
- **Clipboard**, for text, formatted text, and pictures; on Android pictures do not cross. Copies cross while you are at one of the session's windows; the last one made meanwhile crosses as you come back, and what you copied elsewhere wins over what the session copied in that time. Plain text that its program marks as secret, as password managers do, stays where it is: yours is not sent, and the session's is put on your clipboard only when you ask for it, and taken off again as soon as the session lets it go. A picture or formatted text marked so, as Firefox marks every copy of a private window, crosses like any other, on a phone only out of the session, and is not shown. A phone tells you when the client reads what another program copied: Android shows a line, and iOS asks. A paste waits for its copy, for ten seconds at most, and is left out where the copy does not arrive. Files you copied are not pasted into the session, and a notice says so: drop them on its window. Files copied in a Windows session are offered with their number and size, up to 4 GiB of them, and once you take them they are on your clipboard, for as long as the program runs.
- **Printing**: what you print in the session is offered to you, and nothing of it is fetched before you say so. It is then kept in your downloads folder, or in the program's own where that is full, and opened in your system's PDF viewer, to print from there. If you close the notice you are not asked again for ten minutes; what waits is among the session's files meanwhile. Over HTTPS you can let one server's documents open without asking, in the menu of the session. On an address of your own computer, where a forwarded port may lead to another server tomorrow, that takes a certificate you trusted yourself.
- **Files**, on the desktop systems: what you drop on the window goes into the session, the Files panel downloads and uploads, a notice says how far a long download or upload is, and an application there that asks for a file, or saves one, gets your system's own dialog, or the session's files where you pick those. After two of these questions in a row that you said no to, *No more from this session* answers the rest until the session ends; the Files panel says so and takes it back. On a phone you pick files in its own picker, for the Files panel, for an application that asks, and to open in SealSkin. What you download there is in the phone's *Download* folder on Android, which up to Android 10 asks you to allow it, and under *Selkies* in the Files app on iOS; the notice of it has a button that opens it. An application there saves where you say on Android, and into the same folder on iOS. On the Android emulator picking a file, saving one, and keeping a printed document were tried. No real phone was, and nothing of it on iOS.
- **Touch**, as in a browser: a tap clicks, a drag holds the button, a long press is a right click, two fingers scroll, and a pinch zooms. On a phone the Input tab makes the glass a trackpad instead, at the speed you pick, or has one finger scroll.
- **A pen**, as in a browser: it draws in the session with its pressure, its tilt, its eraser, and its buttons where the server has a tablet for it, as the images do, and is a mouse or a finger elsewhere.
- **More displays**, each in a window, as many as the server allows, on the desktop systems. A new one opens on a monitor of its own where there is one, and what you drag goes from one window into the next. Where the server runs on Windows, *Displays* lists its monitors: a press opens one in a window, or brings its window to the front.
- **Seamless mode**, on the desktop systems: the session's windows as windows of your own desktop, with nothing of the session's own desktop around them. A switch in the interface turns it on, or `selkies-client --seamless` from the start. Who controls the session has it, over WebSockets and WebTransport, where the server runs Selkies' window manager (`--wm` or `--desktop`, as the desktop image does). There is none over WebRTC. It takes a graphics card, and on X11 a compositor; without one the client says so.
- **What plays** in the session, with its controls and the track's picture. *Control media with this device's media keys* puts it among your system's media controls, on the desktop systems, and the picture with it. *Fetch artwork* turns the picture off.
- **Five looks**: Pulse, which it starts with, Tactile, VECTOR-01, Aura, and Classic, which is laid out like the dashboard's sidebar. `--shell` names one at the start.
- **Your language, and what your system is set to**: the interface is in the system's language, one of 19, reads out to a screen reader, and follows less motion, more contrast, and less transparency, and on Linux and Windows the system's size of text. Its translations beyond the web dashboard's were not read by native speakers yet; [corrections](https://github.com/selkies-project/selkies/issues) are welcome.

## What is missing

- Trial elsewhere than on Linux: media keys and screen readers were tried there alone so far, and the rest as the table says.
- The camera in seamless mode. MIDI devices on phones. A pen on a phone counts as a finger, without its pressure.
- Trial of the graphics card's decoders on real devices: on Windows they were tried under Wine alone so far, and through VA-API on NVIDIA's cards alone.
- Trial of the waiting for the screen on a real one, where no compositor runs: on an X server without a screen the frames come with its turns, and whether a torn picture is gone only a screen shows.
