---
title: Windows drivers
description: The drivers that virtual monitors, sound, gamepads, and printing need on a Windows host.
---

# Windows drivers

The server installs no driver. Each driver below goes on the machine that hosts the session, and only for the feature it serves. Download it from its own project, and check that it is signed: none of them needs test signing or Secure Boot turned off. One needs a certificate that you would have to trust for the whole computer, and we do not advise that; see [SudoVDA](#sudovda). The [line for PowerShell](windows.md#install) installs the Virtual Display Driver and VB-CABLE for you if you name them; they come from their makers all the same, and what is said of them here holds.

| Feature | Driver |
| --- | --- |
| Gamepads | None the server uses by itself; see [Gamepads](#gamepads) |
| Sound on a host without sound hardware | A virtual sound device, such as [VB-CABLE](https://vb-audio.com/Cable/) |
| Virtual monitors of the sizes in a list | [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) |
| A virtual monitor whose size you choose in Windows | [usbmmidd](#usbmmidd) |
| A virtual monitor of the page's exact size | [SudoVDA](#sudovda), which we do not advise |
| Printing | None beside Windows' own; see [Printing](#printing) |

## Gamepads

Windows gives a program no way to make a gamepad without a driver, and the server has none of its own. A Windows host therefore streams without gamepads, and the page says so in place of its gamepad controls.

One alternative is left to you, off by default: [ViGEmBus](https://github.com/ViGEm/ViGEmBus). It is a kernel driver nobody maintains any more, its project closed since 2023, so a weakness found in it stays, and one in the kernel gives whoever uses it the whole machine. The server never installs it and does not touch one that is installed, unless you start the server with `--gamepad-driver=vigembus`.

With it, each client gamepad is an Xbox 360 controller to Windows, plugged in when a page has a gamepad and unplugged 15 seconds after the page let go of it, so that a page loaded again finds it as it was. A game that looks for controllers only as it starts has to be started once the page has its gamepad. Variants of the driver that computer makers ship with their own tools use another interface and do not work. Where the driver is missing or refuses, the log says why, once, and the page says that there are no gamepads. Restart the server after installing it.

## Sound

The server records what a playback device plays. A machine without sound hardware has no playback device, and the log says `no default audio endpoint`. Install a virtual sound device, make it the default playback device, and restart the server.

[VB-CABLE](https://www.vb-cable.com) is one, by VB-Audio. It is donationware: all participations are welcome, and its [licence](https://vb-audio.com/Services/licensing.htm) asks for a paid one in professional use. Selkies does not contain it. The line for PowerShell downloads it from VB-Audio and runs its setup, if you name `audio`.

The microphone of a client needs a virtual cable, since Windows gives a program no way to make a microphone. The server finds VB-CABLE and Steam's by itself. With VB-CABLE, applications record the voice from **CABLE Output** while the server plays it into **CABLE Input**. Without a cable it plays on the default playback device, where only someone at the machine hears it. The page's microphone button turns the microphone on, and `--microphone-enabled="false|locked"` keeps every page from it.

The voice is never sent back to those who listen. The server records all that is played except what it and the programs it starts play, if Windows can do that: every Windows 11 can, and so can Windows 10 version 22H2, though Microsoft names a later build as the first. If Windows cannot, or if `--audio-device-name` or surround sound is set, it records one playback device, and never plays the microphone into that one: where no other is there, it turns the microphone off and says so in its log.

## Virtual monitors

A host without a monitor needs one to capture, and a virtual one can take the size of the browser window. The server drives the monitors of the Virtual Display Driver and of SudoVDA, and only captures those of others.

A dummy plug in an HDMI or DisplayPort output of the graphics card needs no driver. It is a physical monitor to Windows and to the server, so a page never changes its mode. Selkies has not been tried with one.

### Virtual Display Driver

The server knows its monitors by the hardware ID `Root\MttVDD`. Where SudoVDA is installed too, its monitor is the primary display.

The driver reads its settings from `vdd_settings.xml` in the folder its registry value `VDDPATH` under `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver` names, `C:\VirtualDisplayDriver` without one, and Selkies reads and writes them there. **Manage displays** in the dashboard changes the number of monitors and the list of modes there. A version whose settings have an `<edid_integration>` section can take its modes from the EDID profile in `EDID\monitor_profile.xml` instead. Rewriting the settings and restarting the driver need a server that runs as administrator.

Such a server writes only in a folder that no account without administrator rights may change, since what another account puts there could lead its writes elsewhere. A folder made at the root of a drive lets every signed-in account change it, so **Manage displays** refuses to save until the folder is the administrators' alone. In a prompt started as administrator:

```
icacls C:\VirtualDisplayDriver /setowner "*S-1-5-32-544" /T
icacls C:\VirtualDisplayDriver /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-32-545:(OI)(CI)RX"
icacls C:\VirtualDisplayDriver\* /reset /T
```

The driver itself reads the folder as LocalService, which that leaves it; it writes no log there then.

`selkies-display-agent` makes a virtual monitor the primary display and puts the layout back afterwards. The server does this itself where it may. Where it may not, run `selkies-display-agent serve` as administrator in the same session, and the server asks it over a named pipe. The pipe takes commands from SYSTEM and one account alone, the agent's own unless `--user` names the server's, as it has to where another account is the administrator. `status`, `use-virtual`, and `restore` do each step by hand. The saved layout is in `%LOCALAPPDATA%\Selkies` of the account that saved it. One that a server left behind, because it crashed or Windows ended it, is put back when the next server starts.

### usbmmidd

[usbmmidd](https://www.amyuni.com/downloads/usbmmidd_v2.zip) by Amyuni Technologies is signed by Microsoft, so Windows installs it without a question. In a prompt started as administrator, in the folder of the unpacked archive:

```
deviceinstaller64 install usbmmidd.inf usbmmidd
deviceinstaller64 enableidd 1
```

The monitor starts at 1024x768. Choose another size, up to 3840x2160, in Windows' display settings: a page never changes it. A restart takes the monitor away until the second command is run again.

Before you install it, know that it dates from 2021, that its instructions say "Windows 10 Only!", and that its license has you accept an advertisement page. It was tried on Windows 11 version 26H2 with Secure Boot on: the monitor streamed, and no advertisement came up in half an hour.

To remove it, run `deviceinstaller64 enableidd 0`, `deviceinstaller64 stop usbmmidd`, and `deviceinstaller64 remove usbmmidd`. The driver package stays: `pnputil /enum-drivers` lists it with the original name `usbmmidd.inf`, and `pnputil /delete-driver <published name> /uninstall` deletes it.

### SudoVDA

We do not advise installing [SudoVDA](https://github.com/SudoMaker/SudoVDA). It is signed with a certificate of its author's own, and Windows refuses the driver until that certificate is a trusted root of the whole computer. Whoever holds its key can then sign programs and drivers that the computer trusts, for every user of it, and removing the driver leaves the certificate there. The project offers the source alone; the built driver comes inside [Apollo](https://github.com/ClassicOldSong/Apollo), by the same author.

SudoVDA makes a monitor of any size for a program that asks, and any account may. With it installed, the first page to connect gets one of its own size, which is the primary display for as long as a client streams. Another size of the page is another monitor: the new one takes the primary display over before the old one goes, and the windows move with it, so the picture stops for a moment. Where that is the computer's only monitor, a page that opens the second display gets one of its own beside it, for as long as it is there. A host with another monitor shows that one as the second display. A second display is one of the host's other monitors, as without the driver.

The driver removes the monitor by itself a few seconds after a server that crashed, unless its `watchdog` setting is 0 or another program keeps it awake; the server then removes it as it next starts. Monitors other programs made are left alone. Where the driver makes none, the log says why, and the displays are used as they are without it.

## Printing

The PDF driver that comes with Windows is enough. In a prompt started as administrator, make the printer once:

```
selkies.exe printer install
selkies.exe printer uninstall
```

What you then print to **Selkies**, from any program, opens in the page as [on Linux](usage.md#printing). The printer is for one user, by default the one who runs the command: `--user ACCOUNT` names another, whose server has to have run once, and running it again for another account moves the printer to that one. Other accounts, SYSTEM and the Administrators aside, can neither print to it nor read the documents. `uninstall` removes the printer, its port, and the documents that wait in it, whoever it is for, and removing Selkies does the same.

- The server has to run while you print. Without one, each document takes the place of the one before, and the last alone reaches the page.
- Documents printed right after one another arrive one by one. One that waits its turn can be shown as an error in the printer's queue, and Windows tries it again after a few seconds.
- Where the command finds no driver, turn on **Microsoft Print to PDF** under **Turn Windows features on or off**.
- The printer writes into `%LOCALAPPDATA%\Selkies\print` and nowhere else, so leave `--print-spool-path` alone, unless [`SELKIES_DATA_DIR`](windows.md#files) names another folder for the server. With another printer that writes PDF files by itself, point that setting at its folder instead: every PDF document that appears there goes to the page.
