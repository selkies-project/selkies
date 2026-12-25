---
title: Windows drivers
description: The drivers that virtual monitors, sound, gamepads, and printing need on a Windows host.
---

# Windows drivers

The server installs no driver. Each driver below goes on the machine that hosts the session, and only for the feature it serves. Download it from its own project, and check that it is signed: none of them needs test signing or Secure Boot turned off.

| Feature | Driver |
| --- | --- |
| Gamepads | None the server uses by itself; see [Gamepads](#gamepads) |
| Sound on a host without sound hardware | A virtual sound device, such as [VB-CABLE](https://vb-audio.com/Cable/) |
| A virtual monitor of the page's exact size | [SudoVDA](https://github.com/SudoMaker/SudoVDA) |
| Virtual monitors of the sizes in a list | [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) |
| Printing | A printer that writes PDF files into a directory |

## Gamepads

Windows gives a program no way to make a gamepad without a driver, and the server has none of its own. A Windows host therefore streams without gamepads, and the page says so in place of its gamepad controls.

One alternative is left to you, off by default: [ViGEmBus](https://github.com/ViGEm/ViGEmBus). It is a kernel driver nobody maintains any more, its project closed since 2023, so a weakness found in it stays, and one in the kernel gives whoever uses it the whole machine. The server never installs it and does not touch one that is installed, unless you start the server with `--gamepad-driver=vigembus`.

With it, each client gamepad is an Xbox 360 controller to Windows. Variants of the driver that computer makers ship with their own tools use another interface and do not work. Where the driver is missing or refuses, the log says why, once, and the page says that there are no gamepads. Restart the server after installing it.

## Sound

The server records what a playback device plays. A machine without sound hardware has no playback device, and the log says `no default WASAPI endpoint`. Install a virtual sound device, make it the default playback device, and restart the server.

The microphone of a client needs a virtual cable, since Windows gives a program no way to make a microphone. The server finds VB-CABLE and Steam's by itself. With VB-CABLE, applications record the voice from **CABLE Output** while the server plays it into **CABLE Input**. Without a cable it plays on the default playback device, where only someone at the machine hears it. `--microphone-enabled` turns the microphone on.

The voice is never sent back to those who listen. From Windows build 20348 on, which every Windows 11 is, the server records all that is played except what it plays itself. On an earlier Windows, with `--audio-device-name`, and with surround sound it records one playback device, and never plays the microphone into that one: where no other is there, it turns the microphone off and says so in its log.

## Virtual monitors

A host without a monitor needs one to capture, and a virtual one can take the size of the browser window. The server drives the monitors of two drivers, and only captures those of others.

### SudoVDA

SudoVDA makes a monitor of any size for a program that asks, and any account may. With it installed, the first page to connect gets one of its own size, which is the primary display for as long as a client streams. Another size of the page is another monitor: the new one takes the primary display over before the old one goes, and the windows move with it, so the picture stops for a moment. A second display is one of the host's other monitors, as without the driver.

The driver removes the monitor by itself a few seconds after a server that crashed, unless its `watchdog` setting is 0 or another program keeps it awake; the server then removes it as it next starts. Monitors other programs made are left alone. Where the driver makes none, the log says why, and the displays are used as they are without it.

### Virtual Display Driver

The server knows its monitors by the hardware ID `Root\MttVDD`. Where both drivers are installed, SudoVDA's monitor is the primary display.

The driver reads its settings from `vdd_settings.xml` in the folder its registry value `VDDPATH` under `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver` names, `C:\VirtualDisplayDriver` without one, and Selkies reads and writes them there. **Manage displays** in the dashboard changes the number of monitors and the list of modes there. A version whose settings have an `<edid_integration>` section can take its modes from the EDID profile in `EDID\monitor_profile.xml` instead. Rewriting the settings and restarting the driver need a server that runs as administrator.

Such a server writes only in a folder that no account without administrator rights may change, since what another account puts there could lead its writes elsewhere. A folder made at the root of a drive lets every signed-in account change it, so **Manage displays** refuses to save until the folder is the administrators' alone. In a prompt started as administrator:

```
icacls C:\VirtualDisplayDriver /setowner "*S-1-5-32-544" /T
icacls C:\VirtualDisplayDriver /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-32-545:(OI)(CI)RX"
icacls C:\VirtualDisplayDriver\* /reset /T
```

The driver itself reads the folder as LocalService, which that leaves it; it writes no log there then.

`selkies-display-agent` makes a virtual monitor the primary display and puts the layout back afterwards. The server does this itself where it may. Where it may not, run `selkies-display-agent serve` as administrator in the same session, and the server asks it over a named pipe. The pipe takes commands from SYSTEM and one account alone, the agent's own unless `--user` names the server's, as it has to where another account is the administrator. `status`, `use-virtual`, and `restore` do each step by hand. The saved layout is in `%LOCALAPPDATA%\Selkies` of the account that saved it. One that a server left behind, because it crashed or Windows ended it, is put back when the next server starts.

## Printing

The server announces each PDF document that appears in the spool directory (`--print-spool-path`). Set up a printer that writes its documents there. No printer is created on Windows.
