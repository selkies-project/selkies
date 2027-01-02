---
title: Windows streaming
description: Streaming a Windows desktop from the Selkies server, its displays, audio, input, clipboard, and gamepads.
---

# Windows streaming

Streaming a Windows desktop is experimental.

On Windows the server streams the desktop of the signed-in user through Win32. A browser opens the usual Selkies URL, and nothing is installed on the client. The screen comes from Windows.Graphics.Capture, the sound from WASAPI, and the keyboard and pointer go in through `SendInput`.

## Requirements

- Windows 10 or 11 on x64. The program of a release brings every library it needs. One you build yourself with MSVC may need the [Microsoft Visual C++ Redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe).
- A sound output for the desktop's audio. A machine without sound hardware needs a virtual one; see [Windows drivers](windows-drivers.md).
- Nothing else for the screen, the keyboard, the pointer, the clipboard, or file transfer. Virtual monitors need a driver of their own, gamepads one that you have to choose, and printing [a command](windows-drivers.md#printing) that uses the driver of Windows; see [Windows drivers](windows-drivers.md).

Run the server in the session whose desktop it streams, by hand or through [the service](#as-a-service). A window of a program running as administrator takes input only from a server that runs as administrator too.

## Install

Open **Windows PowerShell** from the Start menu, paste this line, and press Enter:

```powershell
irm https://docs.selkies.io/install.ps1 | iex
```

It takes the installer of the newest release that has one, or else of the newest pre-release, and says which. It checks the file against the release's `SHA256SUMS`, asks GitHub whether the project built it, and opens it. Windows asks once whether Windows PowerShell may make changes, which takes an administrator of the computer; without one, [run the server by hand](#run-by-hand). What the installer asks then is [below](#what-it-asks); your password is asked for in the window where you pasted the line, once the installer is closed. The same line upgrades. To read it first, open [the script](https://docs.selkies.io/install.ps1).

`SELKIES_VERSION` names another release by its tag, such as a pre-release by its hash:

```powershell
$env:SELKIES_VERSION = '<tag>'; irm https://docs.selkies.io/install.ps1 | iex
```

The window keeps that tag until you close it, so upgrade in a new one.

`SELKIES_OPTIONAL_DRIVERS` names drivers of others to install as well: `vdd`, a monitor for a computer without one ([Virtual Display Driver](windows-drivers.md#virtual-display-driver)); and `audio`, a sound device for one without sound ([VB-CABLE](windows-drivers.md#sound), which is donationware). Read there first what each is:

```powershell
$env:SELKIES_OPTIONAL_DRIVERS = 'vdd,audio'; irm https://docs.selkies.io/install.ps1 | iex
```

Each is downloaded from its maker, in the one version the script names, and checked against the SHA-256 it has for it. Windows asks about the publisher of `vdd`, SignPath Foundation; with `SELKIES_SILENT` nobody could answer, so it is left out then. The setup of `audio` has not been tried from this line yet; [tell us](https://github.com/selkies-project/selkies/issues) what you find. Where Selkies is installed already, close its installer, and the drivers come all the same. A driver that is there is left as it is, and removing Selkies leaves them: they are in the Device Manager.

Where the line fails, it says why. What helps:

| It says | What to do |
| --- | --- |
| Error 407, or that the proxy wants authentication | Run `[Net.WebRequest]::DefaultWebProxy.Credentials = [Net.CredentialCache]::DefaultNetworkCredentials` first, or install [by hand](#by-hand) |
| It could not download something | Look whether a browser on this computer opens `https://github.com`. Error 403 for the list of releases is GitHub's limit for one address: wait an hour, or name a tag |
| A policy of this computer limits PowerShell | Install [by hand](#by-hand) |
| There is no installer for ARM64 | Selkies has none for Windows on ARM |

On some computers with Windows 11 **Smart App Control** blocks the installer, whichever way you take it, as it does every program that has no signature and that Microsoft does not know. It has no exception for a single program ([Microsoft's answers](https://support.microsoft.com/en-us/windows/smart-app-control-frequently-asked-questions-285ea03d-fa88-4d56-882e-6698afdb7003)), so Selkies does not run there while it is on.

### By hand

Download `selkies-<version>-x86_64.msi` from the [releases](https://github.com/selkies-project/selkies/releases) and open it. Take the newest release that has one, or else the newest pre-release, whose files have `0.0.0.dev0` for a version. Once Selkies is installed you can delete the file: the installer keeps a copy of itself, and says so where it could not. The files that begin with `selkies-client-` are the [native client](client.md), which opens desktops and streams none.

The installer is not signed yet, so you are asked more than once:

1. The **browser** may hold the file back, as one that is not commonly downloaded. Choose to keep it: in Edge that is under the three dots beside the file, **Keep**, and then **Show more** and **Keep anyway**.
2. **Windows protected your PC** has no button to go on until you press **More info**. Then it has **Run anyway**.
3. Once you press **Install**, Windows asks whether an app from an unknown publisher may make changes. That takes an administrator of the computer; without one, [run the server by hand](#run-by-hand).

The files of a release are built from the tagged source by the project's [release workflow](https://github.com/selkies-project/selkies/blob/main/.github/workflows/release.yaml), those of a pre-release from its commit by the [CI workflow](https://github.com/selkies-project/selkies/blob/main/.github/workflows/ci.yaml); see the [code signing policy](code-signing.md). Check that the file is the one the project built:

```
gh attestation verify selkies-<version>-x86_64.msi --repo selkies-project/selkies
```

### What it asks

It installs Selkies for every user of the computer, in `C:\Program Files\Selkies`, with the [display agent](windows-drivers.md#virtual-monitors) and the licenses beside it, and asks for three things, each off unless you tick it. **To reach this computer from another one, tick the first two.**

- **Start it when somebody signs in** installs [the service](#as-a-service), with the server on port 8080. Without it you start the server yourself, with **Selkies server** in the Start menu, and it runs until you close its window.
- **Let private networks reach it** adds rules to Windows' firewall that let others connect to this program alone, over TCP and UDP, in networks Windows has as private, and keep public ones out, which Windows would ask about otherwise. The service installed with it answers them (`--public`), over HTTPS alone (`--enable-https`), without which a browser plays no stream of another computer. Windows takes a new network as public until you say otherwise, and nobody reaches the server through one: open the network's properties in the settings of Windows, under **Network & internet**, and choose **Private network** where you trust who else is in it. To let public ones in as well, allow **Selkies in public networks** in the firewall's settings under **Allow an app through firewall**. A browser that is kept out gets no answer at all; the server says why in its window or its [log](#files), and says so too once others reach it. Without these rules only a browser on the same computer reaches the server, until Windows asks about a server you start by hand with `--public`.
- **Bring a camera for applications** adds what Windows 11 needs to show a client's webcam to the applications of this computer ([Webcam](#webcam)).

The last page offers to set your password, in a window that shows nothing of what you type and asks twice. The server does not start without one, and each user who streams has their own: **Selkies password** in the Start menu asks for it again. The window then says where the page is and which name to sign in with. It is the name of your Windows account, which `echo %USERNAME%` prints too, and can differ from the name Windows greets you with.

With the service alone, the page is at `http://localhost:8080` within a minute, for this computer.

### From another computer

With the first two choices ticked:

1. Open `https://<name or address of this computer>:8080` there. The installer shows the name, and `ipconfig` prints the address. Type the `https://`, since plain HTTP gets no answer. On this computer the page is at `https://localhost:8080` now.
2. The browser warns that the connection is not private, or that something does not look right, because the server made its certificate itself. Choose **Advanced**, open the certificate with the link you find there, and compare its SHA-256 fingerprint with the server's. The [native client](client.md) shows it by itself. If the two differ, something else answers: do not go on. The server's is in its log, which this command searches in a prompt on this computer:

   ```
   findstr fingerprint "%LOCALAPPDATA%\Selkies\server.log"
   ```

3. If they are the same, choose **Continue to** or **Proceed to** the address, and sign in.

No answer at all? Look whether Windows has the network as private, as above, and whether somebody is signed in.

### Before you leave the computer

- **Stay signed in.** Nobody signed in, no server: after a restart the page answers only once somebody has signed in at the computer itself, or over Remote Desktop.
- **Do not lock it.** The page cannot unlock the computer, and shows nothing of the desktop until somebody does. The service can be told [to show the lock screen and let the page answer it](#the-lock-screen-and-prompts-for-administrator-rights), at a price that is told there.
- **Keep it awake.** The display stays on while a page streams. Between visits the computer sleeps as the settings of Windows say, under **System**, **Power**, and no page wakes it.

### Change, upgrade, and remove

To add a choice you left out, or take one back, find Selkies in Windows' settings under **Apps** and choose **Modify**, or paste the line again, or open the installer of the same version, and choose **Change**. Windows takes the files for this and for a repair from the installer's own copy, in a folder that only administrators can change. A service that is there stays as it is: one that was added without the rule for private networks answers this computer alone, until you take the service out and add it again. One that was added with it goes on listening for others when you take the rule back, and two rules then keep every other computer out, so that Windows does not ask for what you took back. They go when you choose the rule again, or take the service out.

**Repair**, beside **Change**, writes the programs anew. It stops the service for that and starts it again, with its arguments, so a page that streams from it loses the desktop for a moment.

Open the installer of a newer version to upgrade. It stops the service, exchanges the programs, and starts the service again; its arguments, the firewall rules as they are by then, and every user's password and settings stay. A server that was started by hand goes on with the old version until you restart it. A higher version is not replaced by a lower one. The pre-releases of a commit all have the version `0.0.0.dev0`: any of them replaces any other, a release replaces them, and none replaces a release, however new it is. To go from a release to one of them, or back to an older release, remove Selkies first. That takes the service with its arguments and, of your user, the password, the certificate, and what was set up for Pelorus, so copy `password.txt`, `selkies.pem`, `selkies.key`, `pelorus.json`, and `pelorus-agents.json`, as far as they are there, out of `%LOCALAPPDATA%\Selkies` before, and back into it afterwards, if browsers and clients are to know the server again.

End a server that you started by hand, which the installer would leave running, and remove Selkies in Windows' settings under **Apps**. That takes the programs, the service with its helper, one that `selkies.exe service install` made included, the firewall rules for the program, those Windows made when it asked about it among them, and the printer of `selkies.exe printer install`. Of the user who removes it, it also takes the server's certificate and key, the password, what was set up for Pelorus, and the logs, and it puts a saved display layout back. Windows refuses that while it asks for a password or for administrator rights, and the layout's file, `display-layout.txt`, then stays. Your own files in `%LOCALAPPDATA%\Selkies` stay: `rtc.json`, a tokens file, and printed documents.

Once a removal has begun to take these, breaking it off does not bring them back.

What is kept of another user stays too, since the installer does not reach into other profiles. Have each run `"C:\Program Files\Selkies\selkies.exe" service forget` before you remove it, or delete `%LOCALAPPDATA%\Selkies` by hand.

Without the installer, end the server, run `selkies.exe service uninstall` as administrator where the service was installed and `selkies.exe printer uninstall` where the printer was, then `selkies.exe service forget`, and delete the program. If Windows asked about the program, its firewall keeps the rules it made then, whatever the answer was. Take them away in a prompt started as administrator, with the path the program had:

```
netsh advfirewall firewall delete rule name=all program="C:\selkies\selkies.exe"
```

### What it changes on the computer

The installer adds only this:

| What | When | Gone |
| --- | --- | --- |
| `C:\Program Files\Selkies Setup`, the installer itself, 28 MB, from which Windows repairs Selkies or adds a choice | Always | With its removal |
| `C:\Program Files\Selkies`, **Selkies server** and **Selkies password** in the Start menu, and the key `HKLM\Software\Selkies` | Always | With its removal |
| The key `HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\Selkies`, which tells the Event Viewer where the text of the service's entries is | Always | With its removal, or `service uninstall` |
| The service `Selkies`, which starts with Windows and starts the server as somebody signs in | Only if you tick it, or name `Service` | With its removal, or `service uninstall` |
| Four inbound firewall rules for this program, over TCP and UDP: two let private networks in, and two keep public ones out | Only if you tick it, or name `Firewall` | With its removal |
| Two inbound firewall rules for this program, over TCP and UDP, that keep every other computer out | If you take those four back, and leave the service | With the service, or when you choose those four again |
| `selkies-camera.dll` in the same folder, and its class under `HKLM\Software\Classes\CLSID` | Only if you tick it, or name `Camera` | With its removal |

It installs no driver, no printer, no sound or display device, and no certificate into Windows' store. `selkies.exe printer install`, which you run yourself, makes a printer and its port, and `printer uninstall` removes both. The server, once it runs:

- keeps its own files in `%LOCALAPPDATA%\Selkies` of the user, listed under [Files](#files);
- keeps the display on while a page streams, and makes a virtual monitor the primary display where a driver for one is installed, until the last page leaves ([Displays](#displays));
- changes the settings of a Virtual Display Driver only from **Manage displays**, as administrator;
- adds a camera to those of the user while a page sends its webcam, where the installer brought it ([Webcam](#webcam));
- turns the host's monitors black and its keyboard and mouse off only with `--privacy-screen`;
- lets a page answer the prompts for administrator rights only with `--secure-desktop`, and then sets a policy of Windows for the moment of each `Ctrl+Alt+Del` ([more](#the-lock-screen-and-prompts-for-administrator-rights)).

### What it contacts

The server has no telemetry and looks for no updates. It answers the browsers that connect to it. With `--mode=webrtc`, which is not the default, it and the browser also ask STUN servers for the address they are seen under, which so learn that address: the public ones of Google and Cloudflare, also behind a TURN or STUN server of your own. Until you set a TURN server, they use the public one of [Open Relay](https://www.metered.ca/tools/openrelay) as well, which learns the address too and passes the encrypted stream on where the two find no direct path. An RTC configuration file (`--rtc-config-json`) names your servers alone. Any other service is contacted only where you configure it: a webhook of the audit log, another machine over VNC, the model of [Pelorus](usage.md#pelorus).

### Without a dialog

`Service`, `Firewall`, and `Camera` name the choices. In PowerShell, naming one or more takes back the installed ones that you leave out, and naming none keeps them all. Windows still asks for the administrator unless you started it as one:

```powershell
$env:SELKIES_SILENT = '1'; $env:SELKIES_FEATURES = 'Service,Firewall'; irm https://docs.selkies.io/install.ps1 | iex
```

With a file you downloaded, in a prompt started as administrator:

```
msiexec /i selkies-<version>-x86_64.msi ADDLOCAL=Selkies,Service,Firewall,Camera /qn
```

Add `/l*v selkies.log` for a log. Where the service cannot be installed, nothing is, and the Application log of the Event Viewer says why, at the end of the entry with the source Selkies: the entry begins with a description that is not found, since the program which has it is gone again.

An upgrade keeps them and needs neither `SELKIES_FEATURES` nor `ADDLOCAL`; one that is told some takes back the others. For the version that is installed, `REMOVE=Service`, `REMOVE=Firewall`, or `REMOVE=Camera` takes one back, and `ADDLOCAL=Camera` or another of them adds one. Where the service runs a copy of the program from another folder, the installer stops and says so. For a server with other arguments, leave `Service` out and install the service [with your own](#as-a-service), or change the one that is there: remove it with `service uninstall` and install it again. The rule alone, added to a service that is there, leaves the service answering the same computer only, so install it again with `--public --enable-https`. The installer takes no password, since its log holds what it is given.

The folder is fixed, because the service runs what is in it as SYSTEM. For the same reason the installer refuses a `C:\Program Files\Selkies` that it did not make itself: remove a service that runs from there, move the folder elsewhere, and start again.

## Run by hand

A release also has the server as one file, `selkies-<version>-x86_64.exe`, which needs no installation. The commands below call it `selkies.exe`; an installed one is `"C:\Program Files\Selkies\selkies.exe"`.

Open it, and it asks for a password the first time, says where the page is, and streams until you close its window. An installed one is **Selkies server** in the Start menu. Where [the service](#as-a-service) serves the page already, it says so and starts nothing. In a prompt:

```
selkies.exe service password
selkies.exe --port 8080
```

The first asks for the password, without showing it, and keeps it where only you, SYSTEM, and the Administrators may read it: in `%LOCALAPPDATA%\Selkies\password.txt`, which the server reads unless you name another file (`--basic-auth-password-file`) or a password. The second answers browsers on the same computer; `--public --enable-https` opens it to others. Unless the installer added its rules, Windows then asks once whether its firewall is to let the program through: allow it for private networks alone, which takes an administrator. If you cancel, others get no answer and Windows does not ask again, until you allow Selkies in its settings under **Allow an app through firewall**. A server that runs goes on with the password it started with.

Every setting and its environment variable are in [Settings](settings.md). As on Linux, the server refuses to start without a password unless authentication is turned off on purpose. The settings of the X11, Wayland, and desktop shell backends and `--publish-input-devices` have no effect on Windows, and with `--unix-socket` the server does not start.

The server ends in order on Ctrl-C, when its console closes, and when Windows signs the user out, restarts, or shuts down: held keys are released and the display layout is put back. What the server started, such as a hook, ends with it.

### Files

What the server keeps is in `%LOCALAPPDATA%\Selkies`, which no account but yours, SYSTEM, and the Administrators may open: the self-signed certificate and its key, the password that `selkies service password` asked for (`password.txt`), the models set up for [Pelorus](usage.md#pelorus) with their keys (`pelorus.json`) and the agents let in (`pelorus-agents.json`), the logs of a server the service started, the print spool, and the saved display layout. `rtc.json`, the file of `--rtc-config-json`, is looked for there too.

The variable `SELKIES_DATA_DIR` names another folder for all of it, from its drive on, such as one beside a program you run without installing it:

```
set SELKIES_DATA_DIR=D:\selkies\data
selkies.exe service password
selkies.exe --port 8080
```

Every command of `selkies.exe` goes by it, so set it for `service forget` too. For a server the service starts, set it in the environment settings of the user; the installer's removal clears the usual folder alone. The folder is closed to other accounts, which takes NTFS: on a stick without it the server keeps nothing, and says so. The printer of `printer install` prints into the usual folder all the same. Make it in a prompt without the variable, and start the server with `--print-spool-path=%LOCALAPPDATA%\Selkies\print`, or what you print does not reach the page.

The server removes what an earlier one left that was ended by force: it puts the display layout back as it starts, and an upload that stopped halfway, `.selkies-upload-` and a number, goes with the next upload into the same folder once it is a day old.

A file with a secret in it that another account may read, change, or owns is refused: the password file, a `--tokens-file`, a TLS key, and an RTC configuration file, which may name the login of a TURN server. So is a certificate that another account may change or owns. Files made at the root of a drive let every signed-in account change them, and files made in Program Files let every account read them. Take the inherited rights away and grant your own:

```
icacls C:\selkies\tokens.json /inheritance:r /grant:r "%USERNAME%:F" "*S-1-5-18:F" "*S-1-5-32-544:F"
```

### As a service

The service starts the server when somebody signs in, and again when it fails. The installer sets it up with the server's defaults, and with `--public --enable-https` where private networks may reach it. To choose the arguments yourself, or without the installer, use a prompt started as administrator, with Selkies in a folder only administrators may change:

```
selkies.exe service install --port 8080 --basic-auth-password-file AppData\Local\Selkies\password.txt
selkies.exe service uninstall
```

The arguments after `install` are the server's. Every account may read them, so a password or a token among them is refused, and so are an address with a user or a query in it, the address of a webhook, and an argument no setting takes: name a file, or set the variable of the setting in the environment settings of the user. That is also the way for a command with a variable like `%TEMP%` in it, which `install` refuses, since Windows would fill in the value SYSTEM has. A path that does not start with a drive starts at the profile of whoever signs in, so each user who streams has a password file of their own, `%LOCALAPPDATA%\Selkies\password.txt` here, which `selkies.exe service password` makes. The variable `SELKIES_BASIC_AUTH_PASSWORD` in the environment settings of the user does as well.

A file elsewhere may be read by one user beside SYSTEM and the Administrators, and `install` refuses it otherwise. What is made in `C:\Program Files` every account may read, until the inherited rights are taken away as [above](#files).

The service itself opens no port. It finds the session a user is in, the one on the console before one of Remote Desktop, starts the server there with that user's rights, and moves it when another session becomes the active one. The server writes its log to `%LOCALAPPDATA%\Selkies\server.log`, and the service to the Application log of the Event Viewer.

Before anyone has signed in there is no server to connect to. On Windows 11 the page shows the lock screen as far as its clock, and neither where it asks for the password nor the prompt for administrator rights; the picture goes on when they are gone. On Windows 10 the page shows all of them, also from a server that was started by hand, and can answer none; with `PIXELFLUX_WINDOWS_CAPTURE=dda` it shows what it does on Windows 11. On both, the service can be told [to show them and let the page answer](#the-lock-screen-and-prompts-for-administrator-rights).

### The lock screen and prompts for administrator rights

Windows shows the lock screen and the prompt for administrator rights (User Account Control) on a desktop of its own, which only its SYSTEM account may capture and type into. The server has the rights of the user, so the service can start a helper beside it that runs as SYSTEM and does this alone. It is off by default, and only an administrator turns it on, among the arguments of the service:

```
selkies.exe service install --secure-desktop=true --port 8080 --basic-auth-password-file AppData\Local\Selkies\password.txt
```

While that desktop is up, the stream shows it, the keyboard and the mouse go to it, and the key frame at each switch keeps every client on the stream. `Ctrl+Alt+Del` from a controller, such as the chord under **More keys** of the touch keyboard, opens the security screen of Windows, and each one is written to the Application log. It takes the policy **Disable or enable software Secure Attention Sequence** (Computer Configuration, Administrative Templates, Windows Components, Windows Logon Options). Where that is not configured, it is set for the one call and put back after it. Where it is configured and leaves services out, nothing is pressed.

Whoever drives the session, a collaborator included, can then approve a prompt for administrator rights as the person at the keyboard can: with one click where the user is an administrator, with a password where not. Leave this off where a client should not have that.

The same goes for every program the signed-in user runs. The server has that user's rights and no more, so any program of the user can take it over, and through it ask for administrator rights and approve the prompt by itself, without a client, a click, or a password where the user is an administrator. With the setting on, User Account Control no longer keeps a program of an administrator from administrator rights. The service lets no program of the user open the server's process to write in it, which makes this harder and does not prevent it. Turn the setting on where you trust what the user runs as you trust an administrator, or let the user who streams be none, so that a prompt asks for the password of one.

The window of a program that runs as administrator still takes no input from the server, and the clipboard does not reach that desktop. A pen and the first finger on a touch screen are the pointer there. The setting has no effect in the environment of the user or on a server started by hand, whose log says so.

### Keeping the session from people beside the host

`--privacy-screen=true` turns the host's own monitors black while a page streams, and its keyboard and mouse have no effect. The page sees and drives the desktop as ever. `Ctrl+Alt+Del` works at the host, and everything is back once the last page or the server is gone. It takes Windows 10 version 2004 or later.

It does not hide the lock screen and the prompts for administrator rights, which Windows shows on a desktop of its own, or what Windows draws above every window: the Start menu and search, notifications, the touch keyboard, a Task Manager set to stay on top. Turn notifications off where they may tell too much. The pointer is seen too, and a touchscreen or a pen of the host's still works. Where Windows refuses the screen, the log says so and the session is streamed in sight, so look at the monitors once before relying on it.

## What works

| Capability | On Windows |
| --- | --- |
| Screen | Any monitor of the host, one stream each. Windows 10 draws a thin orange line around a monitor while it is streamed, which the page does not show. With `PIXELFLUX_WINDOWS_CAPTURE=dda` in the server's environment the screen comes from Desktop Duplication, which draws none, and shows no more of the lock screen and of prompts than on Windows 11 |
| Encoders | NVENC on NVIDIA; H.264, H.265, and AV1 through Media Foundation where the driver of an AMD or Intel GPU brings an encoder of them, which has not been tried on a real one yet; the software encoders of the build elsewhere |
| Streaming modes | [WebSockets, WebTransport, and WebRTC](components/index.md#transport-protocols) as on Linux; the firewall rule of the installer covers the UDP ports of the last two |
| Desktop audio | What every playback device plays (with surround sound, and where Windows [cannot leave out what the server plays](windows-drivers.md#sound), the default one alone), or the one alone that `--audio-device-name` names by its endpoint ID. Where the server's own sound is left out, that of the programs it starts is too, a command's or a hook's: name the device to hear those |
| Microphone | Played into a virtual cable, which applications record |
| Webcam | On Windows 11, a camera that applications find beside the others, [where the installer brought it](#webcam); not seen on a real computer yet |
| Keyboard and pointer | `SendInput`, with Unicode input for characters the layout lacks |
| Pen | A Windows pen with pressure, tilt, twist, barrel button, and eraser, from Windows 10 version 1809 on; the mouse before it |
| Touch | A touchscreen of ten contacts, from Windows 10 version 1809 on, while the page is in [direct touch](usage.md#touch); the mouse before it |
| Clipboard | Text, HTML, and images both ways. What the page uploads can be pasted in Explorer, and files copied from the upload folder are offered to the page as downloads |
| Gamepads | None by default, which the page says. With the unmaintained kernel driver ViGEmBus, [if you choose it](windows-drivers.md#gamepads), one Xbox 360 controller per slot while a page has a gamepad for it, with rumble; a DualShock 4 with its gyroscope, accelerometer, touchpad button, and light bar while a page with motion (the touch gamepad of a phone or tablet) drives the slot, from ViGEmBus 1.17 on |
| Printing | What is printed to the printer **Selkies**, once an administrator has made it with [`selkies.exe printer install`](windows-drivers.md#printing). No printer is there by itself |
| Commands | With `--command-enabled`, what a controller's page sends runs in `cmd` as the user the server runs as, on the desktop, without a console window; `start` gives a program one. It ends with the server |
| Media players | What Windows' own media controls show, from Windows 10 version 1809 on: the track, its artwork, play, pause, next, previous, seeking, shuffle, and repeat, as far as the application takes them, without its volume |
| Agent interface | With `--pelorus` ([Pelorus](usage.md#pelorus)), the desktop as text for a model or a script, as on Linux: its windows, their controls as the programs tell them to UI Automation, clicks and keys on them, and the Start menu's applications to start. A program that hangs is named so and holds up no other. What runs as administrator tells nothing to a server without those rights. Windows on another virtual desktop are left out |
| Recording | One file with picture and sound, over `/api/recording` |
| Access control | [Secure mode](secure-mode.md) and basic authentication as on Linux |

Not there yet: MIDI inputs for a client's MIDI devices, forwarding of USB devices, and the dashboard's application catalog.

## Webcam

On Windows 11 the webcam of a client can be a camera of the computer, **Selkies Virtual Camera**, which needs no driver. This is there to try: the project's tests saw its picture in a browser on Windows Server 2025, with a made-up one in place of a webcam, but nobody has on a real computer yet, so [tell us](https://github.com/selkies-project/selkies/issues) what you find. Two things turn it on:

- Tick **Bring a camera for applications** in the installer. To add it later, run `msiexec /i selkies-<version>-x86_64.msi ADDLOCAL=Camera` with the installer of the version you have, in a prompt started as administrator, and restart the server.
- Turn the webcam on in the page. `--webcam-enabled="false|locked"` keeps every page from it.

The camera is there while a page sends its webcam, and goes 10 seconds after the last picture or with the server. An application that has it open then finds it unplugged. With `--webcam-on-start=demand` it is always there, and a page is asked for its webcam once an application opens it.

One application at a time has the camera, until **Allow multiple apps to use camera at the same time** is on in the settings of Windows: **Bluetooth & devices**, **Cameras**, the camera, **Advanced camera options**.

`--webcam-width` and `--webcam-height` set the size of its picture, up to 4096 a side, and the page asks the webcam for that size; applications get it as NV12 or YUY2 at 30 pictures a second. `--webcam-pixel-format`, `--webcam-device`, and `--webcam-socket-path` have no effect on Windows.

Only applications of the user the server runs as see the camera, those the camera settings of Windows let use one. There, under **Privacy & security**, **Camera**, desktop apps have to be allowed for the server to make it. Windows' own camera service gets the pictures from the server over a pipe that only that service's account and SYSTEM may open. Nobody has tried yet whether another account of the same computer can still get at them, so leave the camera out where several people use the computer. After an upgrade the camera can stay black, since that service goes on with the library it has loaded: restart the computer.

The page shows the webcam's switch disabled, as not available on this host, on Windows 10, on an edition without the media features, and where the installer did not bring the camera, as with a server that runs from the single file alone. The log says which.

## Displays

The displays of a session are the host's monitors: the primary first, then those of an installed Virtual Display Driver, then the rest. The dashboard shows them as **Display 1**, **Display 2**, and so on.

- The display selector switches the window's stream to another display in place, and **All displays in grid** shows every one. A button beside each display opens it in a window of its own.
- **Add Screen** opens the second display in another window. **Extend** gives it the desktop beside the primary, **Duplicate** shows the primary on both.
- With three monitors or more, all of them can stream at once.

A viewer sees a display other than the primary only while a controller streams that display, and the primary at any other time. The link to a display copied for viewing or for control never holds the token of the page it was copied from.

A page's size changes the mode of a virtual monitor alone, to the largest mode the driver offers that fits the page. Where [SudoVDA](windows-drivers.md#virtual-monitors) is installed, the primary display is a virtual monitor made to the size of the page, and made again as that size changes. A second display gets one of its page's size too where the host has no other monitor for it; it goes with that page. A physical monitor keeps its mode and its place, and the page shows the whole picture with bars where the shapes differ.

The scale of a monitor is the one Windows' display settings give it. No program can change it for a running desktop, so the dashboard offers no interface scaling and `--scaling-dpi` has no effect.

**Manage displays** lists the monitors with the adapter and the size of each. Where a Virtual Display Driver is installed it also changes how many virtual monitors there are and the modes they offer, which rewrites the driver's settings and restarts it. The settings before the change are kept beside them. Only a controller can open it.

While a client is connected, a virtual monitor is the primary display. The layout before that is saved first and restored once the last client leaves, and a monitor made for the page goes then. If Windows asks for a password or for administrator rights at that moment, it goes on asking on the virtual monitor, and the layout is restored once the desktop is back. Windows drops the change as the session ends, so the next sign-in is on your own monitors.
