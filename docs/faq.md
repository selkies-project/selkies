---
title: Troubleshooting and FAQs
description: Fixes for connection, performance, clipboard, gamepad, and display problems.
---

## I cannot open the page, or not from another computer.

<details>
  <summary>Open Answer</summary>

**From the machine itself**, check that the server runs. It refuses to start with a login and no password, and says so: set one ([Run a session](native.md#run-a-session)). It also has to be the scheme the server serves: `https://` for the container images and for `selkies` run without arguments, `http://` for a server started with arguments, unless `--enable-https=true` is among them.

**From another computer**, the server has to listen for it. Outside the container images it listens on the machine's loopback addresses alone until it is started with `--public` (`SELKIES_PUBLIC=true`), and the port, `8080` by default, has to be open in the machine's firewall. Where you cannot open it, forward it over SSH, `ssh -L 8080:localhost:8080 <machine>`, and open `localhost:8080`.

**Use HTTPS from another computer.** On plain HTTP a page streams nothing over the default transport and has no gamepads, microphone, or webcam, since browsers keep these to HTTPS and `localhost`. The certificate Selkies makes itself brings up a warning, which is expected: accept it, or name one from an authority with `--https-cert` and `--https-key`.

</details>

## Behind a reverse proxy the page loads and no picture comes.

<details>
  <summary>Open Answer</summary>

The page says *WebSocket disconnected* and loads again every few seconds. The proxy has to carry two things:

- **The browser's `Host` header.** Selkies refuses a WebSocket whose origin is not the name it was asked for, and its log then says `Rejected WebSocket upgrade from disallowed Origin`. In nginx it is `proxy_set_header Host $http_host;`. Caddy passes the header on by itself to an `http://` address, and from version 2.11 on puts the server's address there for an `https://` one, as the container images serve: add `header_up Host {hostport}` to its `reverse_proxy`. Where the proxy cannot be changed, name the page's origin in `--allowed-origins`, as `https://desk.example.com`.
- **The WebSocket upgrade.** Caddy does it by itself. nginx needs `proxy_http_version 1.1;`, `proxy_set_header Upgrade $http_upgrade;`, and `proxy_set_header Connection "upgrade";`, for everything under `/api/`.

nginx also refuses a posted file over 1 MB until `client_max_body_size 0;` is set.

</details>

## The HTML5 web interface loads and the signaling connection works, but the WebRTC connection fails or the remote desktop does not start.

<details>
  <summary>Open Answer</summary>

This section applies to the opt-in WebRTC transport (`--mode=webrtc`). The default WebSocket transport streams over a single TCP port and does not use STUN/TURN or UDP hole-punching, so it is unaffected by most of the firewall issues below.

**When attaching to an existing display, check whether it runs on X.Org or on Wayland (the default in many distributions): a Wayland desktop is captured only where its compositor is named, as [Run a session](native.md#run-a-session) shows. The headless Wayland mode (`--wayland=true` / `SELKIES_WAYLAND=true`) runs its own compositor session and is not affected by this check.**

**If you are using WebRTC mode, please read [WebRTC and Firewall Issues](firewall.md).**

In WebRTC mode, the browser's own RTP receiver decodes: H.264 and VP8 are taken by every major browser, VP9 and AV1 by Chromium and Firefox, H.265 by Safari and by Chromium where the platform decodes it; a browser that declines the codec gets the next one it decodes. Firefox before 157 (ESR 153 included) paints WebRTC AV1 with the BT.601 matrix whatever the stream declares, which shifts saturated colors by about twenty levels (red 255 shows as 232); Firefox 157 and later paint it exactly.

Moreover, if using HTTP but not HTTPS on a remote host that is not `localhost`, use port forwarding to `localhost` as much as possible. Many browsers do not support WebRTC or relevant features including pointer and keyboard lock in HTTP outside localhost.

If you created the TURN server or the desktop container inside a VPN-enabled environment or virtual machine and the WebRTC connection fails, then you may need to add the `SELKIES_TURN_HOST` environment variable to the private VPN IP of the TURN server host, such as `192.168.0.2` (IPv4) or `[fd00::2]` (IPv6, including the square brackets).

Make sure to also check that you enabled automatic login with your display manager, as the remote desktop cannot access the initial login screen after boot without login.

</details>

## The HTML5 web interface is slow, lagging, or stuttering.

<details>
  <summary>Open Answer</summary>

**First, check if the TURN server is shown as `staticauth.openrelay.metered.ca` with a `relay` connection, and if so, please read [WebRTC and Firewall Issues](firewall.md).**

**Usually, if the host-client distance is not too far physically, the issue arises from using a Wi-Fi router with bufferbloat issues, especially if you observe stuttering. Try using the [Bufferbloat Test](https://www.waveform.com/tools/bufferbloat) to identify the issue first before moving on.**

If this is the case, make sure `--congestion-control` was not turned off: it is on by default and backs the bitrate off to what such a link carries, in coordination with the web browser. In CRF mode it caps the bitrate there, the CRF keeping its picture wherever the link carries it, on the encoders that take a cap (software H.264, VP8, VP9, and NVENC; the others' CRF runs uncapped, so on a slow link pick CBR for them).

Moreover, always make sure that there are minimal background network processes, as live interactive streaming is much less tolerant to network fluctuation compared with other forms of video that may load the stream in advance. Using wired ethernet or a good 5GHz Wi-Fi connection is important (wired ethernet will eliminate all remaining issues of a good but slightly stuttering Wi-Fi connection).

Ensure the latency to your TURN server from the server and the client is ideally under 50-75 ms. If the latency is too high, your connection might be too laggy for most interactive 3D applications.

A **Poor connection** mark in the bottom left corner of the stream means the server is losing frames on the way to this browser: over WebRTC, frames lost past repair and frames the link could not carry; over WebSockets, frames held back because they stood queued on the link. It shows once three seconds of a moving screen miss 30% of their frames, or 15% twice in a row, and goes once three seconds miss 5% or less. A still screen is never judged, nor is a page that stopped answering, such as a hidden tab. A page that keeps the mark while the screen moves is on a path that cannot carry the stream at its bitrate: lower the bitrate or the frame rate, or keep `--congestion-control` on.

Next, open the stats in the side panel and read its first four rows before anything else: they say whether the server encodes on a GPU, whether the capture reaches that encoder without a copy, whether this browser decodes in hardware, and what path the connection took, each with the reason where it fell short. [What the stats rows mean](#how-do-i-tell-whether-the-gpu-is-being-used) covers them. The figures and graphs below those rows are gathered and sent only while the stats are on screen, so keep them closed when comparing latency or client CPU usage.

Also note that a higher framerate will improve performance if you have sufficient bandwidth. This is because one screen refresh from a 60 fps screen takes 16.67 ms at a time, while one screen refresh from a 15 fps screen inevitably takes 66.67 ms, and therefore inherently causes a visible lag. Also try to keep the total bitrate reasonable, keeping around your service level agreement (SLA) bandwidth (which might be different from your maximum bandwidth contract).

If the latency becomes higher while the screen is idle or the tab is not focused for a long time, the internal efficiency control mechanism of the web browser may activate, which will be resolved automatically after a few seconds if there is new activity.

If it does not, disable all power saving or efficiency features available in the web browser. In Windows 10 or 11, try `Start > Settings > System > Power & battery > Power mode > Best performance`. Also, note that if you saturate your CPU or GPU with an application on the host, the remote desktop interface will also substantially slow down as it cannot use the CPU or GPU enough to decode the screen. Also, check for GPU driver/firmware updates in the client computer.

A client whose hardware video decoder accepts the stream and then fails on it — a driver-level fault that the browser reports only once decoding has started — is switched to software decoding instead of being reloaded onto a lower-quality encoder. That costs client CPU, so the choice is remembered only for the browser build it was made on and is re-probed after a browser update; clearing the site's browser storage also resets it.

However, it might be that the parameters for the transport, the video encoder (`pixelflux`), or the audio encoder (`pcmflux`) are not optimized enough. If you find that it is the case, we always welcome [contributions](development.md). If your changes show noticeably better results in the same conditions, please make a [Pull Request](https://github.com/selkies-project/selkies/pulls), or tell us about the parameters in any channel that we can reach so that we could also test.

</details>

## How do I tell whether the GPU is being used?

<details>
  <summary>Open Answer</summary>

Open the stats (the sidebar's Stats section, or the toolbar's gauge button). Nothing in the container log is needed; the first four rows are what the capture library and the browser report about this session, and a row that fell short of what the session asked for carries a warning mark and the reason underneath.

- **Encoder** names what encodes the stream: `NVENC` or `VAAPI` with the GPU, its render node, and kernel driver, or a software library (`x264`, `openh264`, `libvpx`, ...). Software encoding that was selected (`--use-cpu`, JPEG) is shown without a warning, and so is a server that is exposed no GPU at all (no `/dev/dri/renderD*` and no `/dev/nvidiactl`), which the row states: a container that was never given the machine's GPU is an ordinary deployment, and giving it one (`--gpus`, `--device /dev/dri`) is what changes the row. Software encoding on a server that does have a GPU, in a session that asked for hardware, warns and says why the hardware session did not open. The usual causes are a render node the session user cannot open, a missing NVIDIA `video` driver capability, or a codec the GPU has no engine for. Such a session warns as well where the node named with `--encode-dri` (`DRI_NODE`) does not exist, whatever encodes in its place.
- **Capture** names the display backend and whether frames reach a hardware encoder without a copy: NvFBC or DRI3 on X11, the compositor's own buffers on Wayland. A readback in front of a software encoder is simply how software encoding works and carries no warning. A readback in front of a hardware encoder warns where the display server offered it a zero-copy path that was not taken, and lists what each path was declined for; on a server that offers none, such as an Xvfb with neither DRI3 nor NvFBC or an X server drawing on another GPU, the readback is how that host is built and carries no warning. On Wayland the second line says whether the compositor renders with GL on a render node or in software.
- **Decoder** says whether this browser decodes in hardware, and on what evidence. Browsers do not always say: over WebSockets the verdict comes from the frames the decoder hands out and from asking the browser whether a hardware decoder exists for the stream, over WebRTC from the decoder the browser names, which some browsers name only to a page holding a camera or microphone permission, else from a frame read off the received video the same way. Software decoding warns only where the browser had a hardware decoder for the stream and did not use it, by one rule on both transports: the browser says it decodes this stream, with its codec, profile, and size, power-efficiently, or this client left a hardware decoder after it failed; a browser with no hardware decoder for the stream is as ordinary as a server with no GPU. `N/A` means the browser gave nothing to go on, not that decoding is slow; the decode time under the graphs is what shows a decoder falling behind.
- **Connection** names the transport, and over WebRTC the path: `Host UDP` is direct (`Srflx` and `Prflx` through a NAT), `Relay` is a TURN server in the path, and `TCP` costs latency under loss. A direct UDP path is marked good and the others are how the network connects this client, which marks nothing either way; the row warns only while the server is holding frames back because this client is not keeping up.

The client line of the FPS graph counts the frames this browser handed to the screen, so a gap to the server's line is frames that never got there. Arrival to screen is how long a frame took from reaching this browser to being handed to the screen, decoding included; it shows only where the browser reports that moment. The figures under the graphs count from the moment the stats open: the data received, the packet loss, and every drop and repair (lost frames, frames not shown, key frame requests, NACKs), so a count that grows while you watch is happening now. A frame not shown was decoded but never reached the screen: a newer one replaced it before the display refreshed, which a stream faster than the display does by design, or before a canvas drawing slower than the decoder got to it, or a video element that fell behind refused it.

The copy button beside the rows puts all of it on the clipboard as text, which is what to paste into an issue.

</details>

## The clipboard does not work.

<details>
  <summary>Open Answer</summary>

This is very likely a web browser constraint that is applied because you are using HTTP for an address to the web interface that is not localhost. The clipboard only works when you use HTTPS (with a valid or self-signed certificate), or when accessing localhost (some browsers do not support this as well). You could use port forwarding to access through localhost or obtain an HTTPS certificate.

Copy (`Control/Command + C`) and paste (`Control/Command + V`) work on Chromium, Firefox, and Safari over a secure context. On browsers that block the asynchronous clipboard API, copy-from-session falls back to a synchronous copy automatically, so no browser configuration is needed.

</details>

## There is a picture and no sound.

<details>
  <summary>Open Answer</summary>

Browsers may play no sound before the first click or key on a page, so click into the stream first, and check that the audio toggle in the side menu is on.

Selkies records the sound from a PulseAudio or PipeWire-Pulse server. The container images, `selkies session`, and `selkies` without arguments start one. A server you start yourself with arguments uses the one that `PULSE_SERVER` or `PULSE_RUNTIME_PATH` names, which has to run, and the applications need the same variables ([Run a session](native.md#run-a-session)). The server's log says when it cannot record.

</details>

## How do I lower the audio latency, to play an instrument or use a DAW?

<details>
  <summary>Open Answer</summary>

In the order of what they gain:

- **Let the application play through native PipeWire or JACK**, not the PulseAudio interface, which adds about 20 ms. The two are equally fast. The container images carry `pipewire-jack`: start the application with `pw-jack`, and select JACK in its audio settings.
- **Turn on Low Latency Hint** under Audio Settings in the menu. The page then asks the browser for its smallest output buffer, which Chromium-based browsers grant on Linux, on macOS, and on Windows where the audio driver has a shorter one; Firefox and Safari ignore that request. It is off by default, since the sound drops out sooner on a busy client. It applies to that browser alone.
- **Set Audio Codec to PCM** there, over WebSockets and on a fast wired network. The sound is then sent uncompressed, which needs about 3 Mbit/s for stereo for every connected page. It gains a few milliseconds. PCM is a deliberate choice: it stays PCM where the network cannot carry it, and the sound drops out.
- **Lower Target Buffer to 5 ms** there, or to 2.5 ms with Firefox and JACK, for less delay than the default of 10 ms: the packets and the sound the browser holds in reserve both get shorter. The cost is less room for a packet that is late, more packets and, with Opus, a little less quality at the same bitrate.
- **Let Target Buffer shorten PipeWire's blocks too**, about 2 ms less at 2.5 ms. Give PipeWire realtime priority first, as below, or the applications' own sound may break up. Start Selkies with `PULSE_PROP=pulse.min.quantum=128/48000` in its environment, and put `jack.properties = { node.lock-quantum = false }` in `~/.config/pipewire/jack.conf.d/selkies.conf` in the session, so that JACK applications already playing follow. The blocks are then 128 frames at 2.5 and 5 ms and 256 at 10 ms, for every application. One that forces a block size of its own, as some DAWs can, overrides this.
- **Give PipeWire realtime priority on the server.** In a container it has none by default: start Docker with `--ulimit rtprio=95` and `--ulimit nice=40`. PipeWire needs both. Without it the sound is the first to suffer when the CPU is busy.
- **Use a wired network and wired headphones.** The playback buffer grows on an uneven connection such as Wi-Fi, and Bluetooth often adds 100 ms or more.

**If the sound crackles or drops out, turn Low Latency Hint off if it is on, then raise Target Buffer.** The browser aims to hold that much sound in reserve. Where packets arrive late it holds more, and it goes back to that size, no lower, after half a minute to two minutes without a gap. From 20 ms up, it rides out interruptions a little shorter than the size, at the price of that much delay. Start with 20 or 40 ms; 160 ms suits music on an unreliable connection. It takes effect at once and changes nothing for other viewers, while Audio Codec and the sizes up to 10 ms apply to everyone connected.

Heavy background jobs, such as backups or builds, on the server or the client may also cause crackles while they run. Run them at another time or at a low priority.

Use the WebSockets mode, the default, or WebTransport, where the sound is always Opus and the menu shows the other two settings alone. Over WebRTC it shows none of the three, and the browser buffers the audio itself, about 30 ms more.

To change what users start with, set `--audio-codec` (`SELKIES_AUDIO_CODEC`), `--audio-target-buffer-ms` (`SELKIES_AUDIO_TARGET_BUFFER_MS`), and `--audio-low-latency-hint` (`SELKIES_AUDIO_LOW_LATENCY_HINT`) on the server. For the first two a list, such as `pcm,opus` or `40,10,20`, sets the default and the choices, while a single value fixes it and hides the control. For the hint, `true` turns it on and `true|locked` or `false|locked` also hides the switch.

`--audio-bitrate` has no effect worth counting on latency. Much of what is left is the browser and the client's audio server: see the next answer.

</details>

## Which browser has the lowest audio latency on a Linux client?

<details>
  <summary>Open Answer</summary>

Firefox where it plays through JACK, about 25 ms less than Chromium. Without JACK it is Chromium with Low Latency Hint on, by up to 10 ms; with it off, there is little between them. Chromium has no JACK output, and its ALSA output asks for a buffer of at least 40 ms.

Firefox needs `pipewire-jack` or JACK on the client and a build with JACK in it, which Arch Linux's package is and Mozilla's own builds are not by default. In a profile of its own, add `media.cubeb.backend` in `about:config` as a string with the value `jack`, and set `media.cubeb.sandbox` to `false`. That takes away a layer of protection around Firefox's audio, so keep the profile for Selkies alone. Then start it with the buffer of your sound card:

```bash
PIPEWIRE_LATENCY=128/48000 pw-jack firefox -P <profile>
```

`about:support` names the **Audio Backend** in use under **Media**. If there is no sound, connect Firefox's output to the sound card in a patchbay such as `qpwgraph`.

</details>

## The audio log repeats `spa.audioconvert ... out of buffers on port 0`.

<details>
  <summary>Open Answer</summary>

PipeWire prints this when its converter has no free buffer to hand the next
period to, which happens when the graph's quantum is short relative to what the
session's clients ask of it. It is a warning about scheduling headroom, not an
error: audio that plays cleanly through it is being delivered correctly, and
PipeWire suppresses repeats.

The lever is the quantum, which Selkies sets through `PIPEWIRE_LATENCY` (the
container and the AppImage both default it to `256/48000`, about 5.3 ms).
Raising it, for example to `512/48000`, gives the converter more room at the
cost of a little more audio latency. A Target Buffer below 10 ms can bring the
quantum down again, so leave that at 10 ms or more:

```bash
export PIPEWIRE_LATENCY="512/48000"
```

The container's audio services take the value from the environment, so setting
it on `docker run` reaches PipeWire, PipeWire-Pulse, and WirePlumber as well as
the Selkies process.

</details>

## The gamepad shows as connected in Selkies, but Steam or a browser inside the remote desktop does not see it.

<details>
  <summary>Open Answer</summary>

Applications reach a Selkies gamepad in one of two ways, and only one of them is a device the kernel knows about.

Where `/dev/uinput` is writable, Selkies registers a real kernel controller ([Kernel Gamepads](components/input-interposer.md#kernel-gamepads)) that every application enumerates normally. If nothing appears, check that the `uinput` module is loaded, that the account running Selkies can write `/dev/uinput`, and that your desktop user can read the `/dev/input/event*` node it creates — the server log names the node and warns when it is unreadable. Steam picks up the controller as a hot-plug, but a Steam that was already running when the pad first appeared may need a restart.

In a container without `/dev/uinput` the [Input Interposer](components/input-interposer.md) is used instead. It presents the pad only to applications started with it preloaded, which is why Steam and in-desktop browsers cannot find it there. With `publish_input_devices` on, off by default, a copy of the session's keyboard and pointer is published the same way, for applications that read evdev rather than the display server; not under host capture, where the session's own compositor already has them, and on an X server that reads kernel devices itself, a desktop host's Xorg, they stay on the interposer sockets, since a kernel device there would reach the session a second time.

Also note that the browser Gamepad API only reports controllers in a [secure context](https://developer.mozilla.org/en-US/docs/Web/API/Gamepad_API), so open Selkies over HTTPS or `localhost` and press a button before the pad appears at all.

</details>

## The webcam shows as streaming in Selkies, but an application inside the remote desktop does not list it.

<details>
  <summary>Open Answer</summary>

First check that the webcam is on at all: it is off until the page's webcam button turns it on, which is not there where the server holds `--webcam-enabled="false|locked"`, and the browser only hands over a camera in a [secure context](https://developer.mozilla.org/en-US/docs/Web/API/MediaDevices/getUserMedia), so open Selkies over HTTPS or `localhost`.

With the uplink running, how an application finds the camera depends on which sink serves it, exactly as it does for gamepads. The [V4L2 Interposer](components/v4l2-interposer.md) socket is always served, but only to applications started with the library preloaded — which is why an application launched from outside the session's environment does not see the device. Where the `v4l2loopback` module is loaded and an output device is writable, `--webcam-device` mirrors the same frames into a real `/dev/video*` node that every application enumerates normally, and where a PipeWire daemon is reachable, the camera is also published as a `Video/Source` node for PipeWire-native applications and the `pipewire-v4l2` wrapper.

An application that opened the device before the first client connected keeps working: the camera is process-wide and outlives browser reconnects and transport switches.

</details>

## The web interface refuses to start up in the terminal after rebooting my computer or restarting my desktop in a standalone instance.

<details>
  <summary>Open Answer</summary>

This is because the desktop session starts as `root` when the user is not logged in. Next time, set up automatic login in the settings with the user you want to use.

In order to use the web interface when this is not possible (or when you are using SSH or other forms of remote access), check `sudo systemctl status sddm`, `sudo systemctl status lightdm`, or `sudo systemctl status gdm3` (use your display session manager) and find the path next to the `-auth` argument. Set the environment variable `XAUTHORITY` to the path you found while running Selkies as `root` or `sudo`.

</details>

## The video goes black, dims, or shows a lock screen when the session idles, blanks, or locks.

<details>
  <summary>Open Answer</summary>

Selkies never inhibits idle for you: on either backend it makes no `xset`/`XResetScreenSaver` call and holds no Wayland idle inhibitor, so whatever screen saver, power management, or screen locker the captured session runs takes its normal course. Input sent through the stream does count as activity — X11 input arrives through XTEST, Wayland input reaches the session compositor as ordinary seat input, and both reset the idle timers — so a timer only runs down while nobody is interacting with the desktop. What happens then depends on which layer it belongs to:

- **The capture layer Selkies owns never blanks or locks.** The [Desktop Container](components/desktop-image.md) and the AppImage start their `Xvfb` with `-s 0 -dpms` (screen saver and DPMS off at the server) and ship no locker, and the headless Wayland capture compositor has no screen saver, DPMS, idle notifier, or locker at all. A session Selkies brings up goes dark only if something running *inside* it does so.
- **An existing X11 desktop** brings the X server's own screen saver and DPMS plus the desktop's locker, and the locker decides whether you can recover from the stream. One that hands over to the display manager's greeter — `light-locker` under LightDM, which starts the greeter on a second X server, `:1` — takes the desktop off the captured display entirely: the stream goes black or freezes, nothing typed through Selkies reaches a greeter on another X server (running Selkies as root or changing `DISPLAY` does not help), and only unlocking at the console brings it back. One that draws on the captured display itself (`xscreensaver`, `xfce4-screensaver`, `xsecurelock`, GNOME Shell's lock screen under GDM) stays in the stream, so the password can be typed through Selkies, but the desktop is hidden until then. Whether the screen saver or DPMS also takes the picture with it depends on the driver; turning both off costs nothing. To tell them apart, lock the session by hand: black at once is the locker, black only after the idle timeout with nothing locked is the screen saver or DPMS.
- **A session compositor on the Wayland backend** — a compositor nested in a desktop container (whatever `SELKIES_WAYLAND_COMPOSITOR` names there) and an external compositor captured through `SELKIES_WAYLAND_HOST_DISPLAY` — keeps its own idle machinery while the capture underneath keeps running. wlroots compositors such as labwc and sway do nothing on idle unless an idle daemon (`swayidle`, `hypridle`) tells them to; KDE's `powerdevil` dims and switches off the screen and `kscreenlocker` locks; GNOME blanks and locks after its `idle-delay`. A locked nested session shows its lock screen in the stream and is unlocked by typing into it; a dimmed or switched-off output keeps the stream connected but dark. The desktop container installs no idle daemon and no locker on either backend, so this arises only in a session you assemble yourself.

The remedy is to stop the captured session from idling or locking. The GNOME settings normally persist across logins and affect the user account whose settings are changed. Save their current values before changing them so you can restore those effective values later:

```bash
idle_delay=$(gsettings get org.gnome.desktop.session idle-delay)
lock_enabled=$(gsettings get org.gnome.desktop.screensaver lock-enabled)
```

Each of these applies where it is meaningful:

```bash
xset s off -dpms                                        # X11 server-wide; or start Xvfb with -s 0 -dpms
gsettings set org.gnome.desktop.session idle-delay 0    # GNOME, X11 or Wayland
gsettings set org.gnome.desktop.screensaver lock-enabled false
```

To restore the previous effective values, use the saved values in the same shell (or record them and substitute them in a later shell):

```bash
gsettings set org.gnome.desktop.session idle-delay "$idle_delay"
gsettings set org.gnome.desktop.screensaver lock-enabled "$lock_enabled"
```

Setting a saved value creates an explicit user override. If a key had no user override before, use `gsettings reset` on that key to follow the default again.

Other desktops keep the same switches elsewhere: KDE under *Power Management* (*Energy Saving* on Plasma 5; screen dimming and switch-off) and *Screen Locking* (*Lock screen automatically*; `Autolock=false` in the `[Daemon]` section of `~/.config/kscreenlockerrc` scripts it), XFCE under *Power Manager* and *Screensaver*, LXQt in `lxqt-powermanagement`'s idle watcher, and labwc, sway, or Hyprland by not running `swayidle`/`hypridle` (or by dropping the `timeout` actions that run `swaylock` or switch the output off).

The `xset` change lasts only for the running X server. Also stop the desktop from autostarting a locker or idle daemon (`light-locker`, `xscreensaver`, `xfce4-screensaver`, `gnome-screensaver`, `xss-lock`, `swayidle`) from `/etc/xdg/autostart`, `~/.config/autostart`, or the compositor's own autostart file, or it returns at the next login; in a container image, leave the package out. With NVIDIA GPUs, DPMS blanking may additionally need `Option "HardDPMS" "False"` under the `Device` or `Screen` section of `/etc/X11/xorg.conf`. When the locker cannot be disabled at all, run the desktop in a container session such as the desktop container instead, which has no display manager or locker to begin with.

</details>

## My touchpad does not move while pressing a key with the keyboard.

<details>
  <summary>Open Answer</summary>

This is a setting from the client operating system and will show the same behavior with any other application. In Windows, go to `Settings > Bluetooth & devices > Touchpad > Taps` to increase your touchpad sensitivity. In Linux or Mac, turn off the setting `Touchpad > Disable while typing`.

</details>

## I want to use multiple screens from one server in the HTML5 web interface.

<details>
  <summary>Open Answer</summary>

Selkies streams several displays of one session on every transport: the **Add Screen** button under the side menu's screen settings opens a companion browser window that joins the session as another screen (the window carries a `#display2-<position>` URL fragment, `#display3-<position>` for the third, naming which side of the primary it extends), and closing it removes the screen again. Screens on the same side stand in a row in the order of their numbers. A session has up to four displays, the primary counted; `--max-displays` (`SELKIES_MAX_DISPLAYS`) sets that between 1 and 8. Each one is captured, encoded, and sent by itself, so each adds its own load on the processor or GPU and its own bandwidth. On X11 all of them must fit the largest screen the X server allows: the images' `Xvfb` grows as needed, while a stock one stays within the size it was started with. On a Windows host the displays are its monitors, which [Windows streaming](windows.md#displays) describes. Place each window on one of your physical monitors for a multi-screen remote desktop. The `--second-screen` option (`SELKIES_SECOND_SCREEN`) turns the capability off. The headless Wayland backend creates capture outputs on demand, so it needs no preparation (the [Desktop Container](components/desktop-image.md) describes how its nested desktop session follows them); only when capturing an external Wayland compositor must that compositor itself expose an output for each display.

To stream more screens than that, or separate X11 displays, start one Selkies instance per display by changing the `DISPLAY` environment variable and the web interface port in different terminals. Reverse proxy servers/web servers supporting WebSocket such as `nginx` can expose the instances to multiple users under different paths.

</details>

## I want to test a shared secret TURN server by manually generating a TURN credential from a shared secret.

<details>
  <summary>Open Answer</summary>

Try the [TURN-REST Container](components/turn.md#turn-rest) or its underlying `selkies-turn-rest` service ([`crates/selkies-turn-rest`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-turn-rest)). This will output TURN credentials automatically when the Docker®/Podman options `-e TURN_SHARED_SECRET=`, `-e TURN_HOST=`, `-e TURN_PORT=`, `-e TURN_PROTOCOL=`, `-e TURN_TLS=`, or environment variables `export TURN_SHARED_SECRET=`, `export TURN_HOST=`, `export TURN_PORT=`, `export TURN_PROTOCOL=`, `export TURN_TLS=` are set.

The below steps can be used when you want to test your TURN server configured with a shared secret instead of the legacy username/password authentication:

**1. Run the [Desktop Container](components/desktop-image.md) in WebRTC mode with the TURN server and its shared secret (set `DISTRIB_FLAVOR` to an image flavor, `ubuntu26.04` or `debiantrixie`):**

```bash
docker run --name selkies -it -d --rm -p 8080:8080 -p 3478:3478 \
  -e SELKIES_MODE=webrtc \
  -e SELKIES_TURN_HOST="YOUR_TURN_HOST" \
  -e SELKIES_TURN_PORT="YOUR_TURN_PORT" \
  -e SELKIES_TURN_SHARED_SECRET="YOUR_SHARED_SECRET" \
  -e SELKIES_TURN_REST_USERNAME="user" \
  ghcr.io/selkies-project/selkies/desktop:main-${DISTRIB_FLAVOR}
```

> **The default login is `ubuntu` / `mypasswd`.** Change it with `-e PASSWD=...` before putting a session anywhere others can reach it.

Add `--gpus 1 --runtime nvidia` to `docker run` when using NVIDIA GPUs, with the NVIDIA Container Toolkit v1.20.1 or higher on the host.

**2. Ask the server for the RTC configuration it generated from the shared secret.**

```bash
curl -sk -u ubuntu:mypasswd https://localhost:8080/api/turn
```

The `turn:` server in `iceServers` carries the short-term credential: the `username` `<expiry>:user` and, as its `credential`, the base64 HMAC-SHA1 of that username under the shared secret.

Using both methods, you can then test your TURN server configuration from the [Trickle ICE](https://webrtc.github.io/samples/src/content/peerconnection/trickle-ice/) website.

</details>
