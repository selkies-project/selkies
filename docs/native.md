---
title: Native Install
description: Install Selkies as a wheel, a package, an AppImage, a single file, or the bundle, and run its own desktop or attach it to a display you already run.
---

## One command

```bash
curl -fsSL https://docs.selkies.io/install.sh | sh
```

It takes the newest release's package for the machine's package manager (apt, dnf, yum, rpm on openSUSE, apk, or pacman), checks it against the release's `SHA256SUMS`, installs it with `sudo` or `doas`, writes a password of its own to `~/.config/selkies/password` where there is none (not when run as root), and prints the command that starts [your own desktop in a browser](#your-own-desktop-in-a-browser). Where `/usr` is read-only, as on an ostree system or SteamOS, or there is no such package manager, it puts [the AppImage](#the-appimage) at `~/.local/bin/selkies`, which needs no root. Where an AppImage is there already, it replaces that one and installs no package. NixOS runs neither; take the [container](start.md) there. It adds no repository and opens no port. Run it again to upgrade. To read it first, open [the script](https://docs.selkies.io/install.sh).

`SELKIES_VERSION` names another release than the newest by its tag, an older one from 2.3.0 on or a [pre-release](#install-an-unreleased-build), which then replaces what is installed, and `SELKIES_FORMAT` another format (`deb`, `rpm`, `apk`, `arch`, or `appimage`):

```bash
curl -fsSL https://docs.selkies.io/install.sh | SELKIES_FORMAT=appimage sh
```

To remove it, use the package manager (`sudo apt-get remove selkies`, `sudo dnf remove selkies`, `sudo zypper remove selkies`, `sudo apk del selkies`, `sudo pacman -R selkies`), or delete `~/.local/bin/selkies`. What you and the session wrote stays, for the next install: the password in `~/.config/selkies`, the certificate and the session's own files in `~/.local/state/selkies`, and the desktop's settings in `~/.config/selkies-desktop` and `~/.local/state/selkies-desktop`. Delete those four to leave nothing of it.

## What it brings

Selkies also ships outside a container: the bundle, a directory you unpack anywhere, and the same bundle repackaged as the wheel (`pip install selkies`), native packages, an AppImage, and a single executable file. Each brings the whole session with it: the server and its desktop shell, XLibre's Xvfb with Selkies' patches, Xwayland, `xkbcomp` and the xkb data, PulseAudio, `dbus-daemon`, the CUPS scheduler the print queue runs, the GPU front end (libglvnd, on glibc), a UI font, and the interposers. A host provides its C library (glibc 2.17 or newer on x86_64 and 2.28 or newer on aarch64, or musl 1.2), the kernel, and, for the GPU, its driver: the driver's own libraries, `libgbm` among them, which a desktop machine already has. The blocks that download a file use the release's version, so paste this line first, which needs `curl` and `jq` (or set `SELKIES_VERSION` to the tag of another release):

```bash
export SELKIES_VERSION="$(curl -fsSL "https://api.github.com/repos/selkies-project/selkies/releases/latest" | jq -r '.tag_name')"
```

## Your own desktop in a browser

Run `selkies` with no arguments and it brings up a desktop of its own on this machine: an isolated session, with its own runtime directory, buses, sound server, and display, on Selkies' own desktop shell and window manager over the Wayland backend, which shares only your home directory with you.

It serves HTTPS on a self-signed certificate it writes under `~/.local/state/selkies` (browsers warn once until it is trusted) and listens on the loopback addresses alone. It still asks for a login, since every account on the machine reaches those and the session is your desktop and your home, and it carries no password of its own: until you set one it refuses to start, and says how. The way to set one is a file only you can read, which keeps it out of the environment other processes see:

```bash
python3 -m venv ~/selkies && . ~/selkies/bin/activate
pip install selkies
install -D -m 600 /dev/null ~/.config/selkies/password
printf '%s\n' 'a password of your own' > ~/.config/selkies/password
SELKIES_BASIC_AUTH_PASSWORD_FILE=~/.config/selkies/password selkies
# Selkies: your desktop is at https://localhost:8080, signing in as <you> with the password in /home/<you>/.config/selkies/password.
```

The first line makes an environment of its own for `pip`, since the Python of most distributions refuses to install into the system (on Debian and Ubuntu it needs the package `python3-venv`); a new terminal needs its second half again before `selkies`. With one of the [packages](#packages), leave both `python3` and `pip` out.

The login's name is yours (`USER`), as for the server below.

The session is your home, but it keeps out of the configuration of the desktop you log into on this machine (`SELKIES_QUARANTINE_XDG`, `targeted` by default here and for `selkies session`). What it writes for its own desktop goes to `~/.local/state/selkies/quarantine` and is read from there by the session alone, beneath your own configuration, which still wins: the GTK theme and its light or dark preference (`config/gtk-3.0/settings.ini`, `config/gtk-4.0/settings.ini`), the file manager's desktop entries (`data/applications`) and its place as the folder handler (`config/mimeapps.list`), an openbox or labwc theme and `rc.xml`, and an X11 display density (`home/.Xresources`, `home/.xsettingsd`). The session runs its own session bus, and the settings daemons on it, dconf (GSettings) and xfconfd (XFCE's settings), keep their settings in the quarantine too (`settings`): they start from yours, dconf reading your database beneath its own and xfconfd your channels beneath its own, those a session script writes as it starts included, and keep the session's theme and display density for GNOME, MATE, and XFCE sessions without changing yours. What would still land in your own configuration is not written in this mode: the accent GTK reads from `gtk.css`, and `lxqt.conf`, where LXQt keeps its font size, so an LXQt session takes a density through the X resources alone; under `selkies session --host`, whose bus is your desktop's, GSettings and xfconf are left alone as well. The scheme and the accent still reach libadwaita, Qt 6, Chromium, and Electron through the Settings portal. Your applications keep your XDG directories, profiles, and settings. `HOME` stays yours either way.

`SELKIES_QUARANTINE_XDG=full` moves the session's XDG directories entirely, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, and `XDG_CACHE_HOME` under `~/.local/state/selkies/quarantine` (`config`, `data`, `state`, and `cache`), so whatever the applications started in it change in their own configuration, GSettings included, stays there too, and GTK takes the accent and GSettings the theme again. The session still reads your own `~/.config` and `~/.local/share` beneath its own, and your XDG user directories (`user-dirs.dirs`: Desktop, Downloads, and the rest) are copied in at every start, but applications that keep their profile under `~/.config` (Chromium-based browsers among them), GSettings, and the window manager's key binds and window positions start fresh. `off` runs it in your own XDG directories, as a container's session does. Delete the directory to start the session's desktop over.

Every default is a setting you override from the environment the same way, and the rest stay as they are: `SELKIES_BASIC_AUTH_USER` for the login's name, `SELKIES_WAYLAND=false` for X11, `SELKIES_PORT`, `SELKIES_PUBLIC=true` to listen on every interface. Any argument runs the server alone, attached to the display and sound server you point it at ([Run a session](#run-a-session)); `selkies session` runs a whole session with the desktop you choose ([Jupyter, Coder, and Open OnDemand](platforms.md)).

## Packages

Installs the bundle at `/opt/selkies`, with `selkies` and `selkies-desktop` on `/usr/bin` and the interposers under the library directories `/usr/$LIB` names. Every package of a format is one package for every distribution that takes the format, since it carries what Selkies runs rather than linking each distribution's libraries, and it depends on the C library and the compiler's runtime (`libgcc`) alone, with the graphics stack recommended. Every file is `selkies-<version>-<architecture>.<format>` with the version exactly as the tag spells it, pre-release or final (`selkies-2.0.0rc0-amd64.deb`, `selkies-2.0.0-x86_64.rpm`); inside, the package carries the version the way its packager orders it (`2.0.0~rc0-1` for dpkg and rpm, `2.0.0_rc0-r0` for apk), so the final release upgrades over a pre-release:

```bash
# Debian and Ubuntu
PKG="selkies-${SELKIES_VERSION}-$(dpkg --print-architecture).deb"
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${PKG}"
sudo apt-get install -y "./${PKG}"
```

```bash
# Fedora and Enterprise Linux 8 and later (Enterprise Linux 7 on x86_64: yum in place of dnf)
PKG="selkies-${SELKIES_VERSION}-$(uname -m).rpm"
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${PKG}"
sudo dnf install -y "./${PKG}"
```

```bash
# Alpine
PKG="selkies-${SELKIES_VERSION}-$(uname -m).apk"
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${PKG}"
sudo apk add --allow-untrusted "./${PKG}"
```

```bash
# Arch Linux, which Arch publishes for x86_64 alone
PKG="selkies-${SELKIES_VERSION}-$(uname -m).pkg.tar.zst"
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${PKG}"
sudo pacman -U "./${PKG}"
```

Then start [your own desktop](#your-own-desktop-in-a-browser) with the two password lines and the last line of its block.

Every release lists its files' SHA-256 sums in `SHA256SUMS` beside them and attests each file's build provenance on GitHub, so a download can be checked against the release run that built it: `sha256sum --check --ignore-missing SHA256SUMS` in the download's directory, or `gh attestation verify "./${PKG}" --repo selkies-project/selkies` with the GitHub CLI. The packages themselves are not signed with a package key.

For hardware-accelerated encoding, add your GPU's driver: NVENC comes with the NVIDIA driver (`libnvidia-encode`), and Intel and AMD encode through VA-API (`libva2` plus your vendor's driver — `intel-media-va-driver-non-free` for Intel, or `i965-va-driver-shaders` for older generations, and the AMDGPU driver's own for AMD). `vainfo`, `intel-gpu-tools`, `radeontop`, and `nvtop` are optional monitors.

## The AppImage

Runs from wherever you put it, on any distribution with glibc 2.17 or newer on x86_64 (Enterprise Linux 7, Debian 8, Ubuntu 14.04, and later) or 2.28 or newer on aarch64 (Enterprise Linux 8, Debian 10, Ubuntu 18.10, and later), without touching the system. It is the glibc bundle behind AppImage's runtime, so run with no arguments it is [your own desktop in a browser](#your-own-desktop-in-a-browser), which asks for the password file its block writes:

```bash
APP="selkies-${SELKIES_VERSION}-$(uname -m).AppImage"
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${APP}"
chmod +x "./${APP}"
SELKIES_BASIC_AUTH_PASSWORD_FILE=~/.config/selkies/password "./${APP}"
```

Where there is no FUSE, as in most containers, it says that it cannot be mounted: set `APPIMAGE_EXTRACT_AND_RUN=1` in front, and it unpacks itself at each start instead.

Given `session` as its first argument, it runs a whole session with the desktop you choose, as [Jupyter, Coder, and Open OnDemand](platforms.md) describes: `"./${APP}" session --port=8080 --enable-basic-auth=false`. Given another of the commands `--help` lists, such as [`qemu`](#a-virtual-machine), `resize`, or `gpu-probe`, it runs that command alone. Given any other arguments, they are the server's: it streams the display it is pointed at, starting the bundle's `Xvfb` when that display is not up and its PulseAudio when none is listening:

```bash
"./${APP}" --public --port=8080 --enable-https=true --basic-auth-user=user --basic-auth-password=mypasswd
```

`--public` accepts connections on every interface, IPv4 and IPv6; without it, Selkies listens on the loopback addresses only (`127.0.0.1,::1`), for a session reached through SSH port forwarding or a reverse proxy on the same machine. `--addr=` names particular addresses to listen on instead, and is not given together with `--public`.

## The single file

`selkies-<version>-<architecture>` is the glibc bundle as one executable, for glibc 2.17 or newer on x86_64 and 2.28 or newer on aarch64, and `selkies-<version>-<architecture>-musl` is the musl one, for musl 1.2 (Alpine). It needs nothing but the C library to start, and takes the same arguments as `selkies` in the bundle, so run with no arguments it is [your own desktop in a browser](#your-own-desktop-in-a-browser), which asks for the password file its block writes:

```bash
EXE="selkies-${SELKIES_VERSION}-$(uname -m)"   # add -musl on Alpine
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/${EXE}"
chmod +x "./${EXE}"
SELKIES_BASIC_AUTH_PASSWORD_FILE=~/.config/selkies/password "./${EXE}"
```

The first command it runs other than `--version` and `--help` unpacks the bundle, about 135 MB, to `~/.local/state/selkies/bundle` (under `XDG_STATE_HOME` where that is set), in a directory only you can write to that every later start of the same release uses, and it goes on as the `selkies` unpacked there. Anything that records which `selkies` it runs, such as Jupyter's configuration, therefore names the unpacked one. Where programs cannot run from there, because it is mounted `noexec` for example, it goes to `selkies-bundle-<uid>` in `TMPDIR` (or `/tmp`). Where neither can hold it, `selkies` says so and goes on with the host's programs and libraries alone. Each release has a directory of its own, and none is removed on its own, since a session may still run from it: delete those of releases you no longer run.

## The bundle

`selkies-<version>-<architecture>-linux-<gnu|musl>.tar.gz` is the bundle itself, one directory unpacked anywhere: the build every other channel repackages, for glibc 2.17 or newer on x86_64, 2.28 or newer on aarch64, or musl 1.2 (Alpine). `selkies` from its `bin/` takes each program it runs from the bundle, so a host needs no X server, sound server, bus, or CUPS of its own (the bundled queue takes the PDF browsers and desktop applications print; a host whose CUPS has cups-filters converts other formats too):

```bash
curl -O -fsSL "https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-$(uname -m)-linux-gnu.tar.gz"   # -linux-musl on Alpine
tar -xzf "selkies-${SELKIES_VERSION}-$(uname -m)-linux-gnu.tar.gz"
SELKIES_BASIC_AUTH_PASSWORD_FILE=~/.config/selkies/password "./selkies-${SELKIES_VERSION}-$(uname -m)-linux-gnu/bin/selkies"
```

The X servers and `xkbcomp` link the C library alone and find their xkb data beside themselves. On glibc, the bundle's libglvnd is the EGL and GL front end its programs open, which hands every call to the driver the host's vendor files name; `libgbm` and the driver's libraries are opened at run time where the host has them, and a host without them runs the session in software. The libraries the bundled programs link that a host may lack are under `lib/selkies`, each found through a run path relative to the program, so none of them is offered to the applications the session runs, which keep their own system's libraries.

## Run a session

Given arguments, `selkies` runs the server alone, attached to a display and an audio server you provide. The standalone desktop, `selkies session`, the container, and the AppImage run with no arguments all bring their own, so skip this if you took one of those.

**1. Point Selkies at your display and audio server.**

**Selkies attaches to a display that is there and an already-running PulseAudio (or PipeWire-Pulse) server.** [Run a full session](#run-a-full-session-on-a-standalone-machine-cloud-instance-or-virtual-machine) has a script that starts both for you.

**`DISPLAY` names an X.Org desktop. For a desktop that runs on Wayland, the default in many distributions, name the socket of its compositor instead, with `--wayland=true --wayland-host-display="$WAYLAND_DISPLAY"`.** GNOME gives its screen out through the desktop portal and asks once, on the machine's own screen, whether Selkies may have it. `--wayland=true` alone captures no desktop that is there: it starts a headless compositor of Selkies' own. Either way you have to be logged in at the machine, or automatic login has to be on.

```bash
export DISPLAY="${DISPLAY:-:0}"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}"
export PULSE_RUNTIME_PATH="${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}"
export PULSE_SERVER="${PULSE_SERVER:-unix:${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}/native}"
```

**The same variables have to be set for the desktop session and its applications**, or they will have no audio.

**2. Run Selkies:**

```bash
selkies --public --port=8080 --enable-https=true --basic-auth-user=user --basic-auth-password=mypasswd --encoder=h264enc --enable-resize=false
```

In the default WebSocket mode, and in WebTransport mode (`--mode=webtransport`, experimental), `--encoder=` accepts `h264enc` (default), `h265enc`, `vp8enc`, `vp9enc`, and `av1enc` (each hardware NVENC or VA-API where the GPU carries the codec, otherwise the software encoder `pixelflux` was built with — `x264` (or OpenH264 in a GPL-free build), `x265` (or kvazaar in a GPL-free build), libvpx, SVT-AV1), or `jpeg`. Add `--use-cpu=true` to force software encoding. To use the opt-in WebRTC transport instead, add `--mode=webrtc`; the same `--encoder=` knob applies to the full-frame encoders (`h264enc`, `h265enc`, `vp8enc`, `vp9enc`, `av1enc`), a browser that declines the codec gets the next one it decodes ([Encoders](components/index.md#encoders)), and the striped `jpeg` falls back to the default with a logged warning.

`--public` above accepts connections on every interface, IPv4 and IPv6; without it, Selkies listens on the loopback addresses only (`127.0.0.1,::1`), and `--addr=` names particular addresses instead. `--enable-https=true` serves HTTPS, which is off by default. A page from any other machine needs it: over plain HTTP, which browsers accept as a secure context only on `localhost`, the default transport streams nothing, and the clipboard, gamepads, and the microphone and webcam are not there. Leave it off where a reverse proxy in front terminates TLS. The switch is all there is to set: `--https-cert=` and `--https-key=` name a certificate of your own, by default the `ssl-cert-snakeoil` pair Debian and Ubuntu install, and where there is none that the server can read, Selkies writes a self-signed pair itself, under `~/.local/state/selkies` or at the paths you named. The log says the SHA-256 fingerprint of the certificate it serves, to compare with the one a browser or the [native client](client.md) shows. Browsers warn once on a self-signed certificate; a certificate from an authority at those paths, or a reverse proxy terminating TLS in front, avoids the warning.

`--https-port=` opens a port that always serves HTTPS on that certificate, on the same addresses, routes, and login. Beside `--port`, a reverse proxy talks plain HTTP to `--port` while a browser that reaches the machine directly gets a secure context on the other one, with no web server in between: `selkies --public --port=3000 --https-port=3001` serves `http://` on 3000 and `https://` on 3001, and `--enable-https=true` beside it makes `--port` HTTPS as well. Without `--port`, it is the only port: `selkies --public --https-port=3001` serves HTTPS on 3001 and no plain HTTP. `--unix-socket=` serves a Unix socket in place of the default port, for a proxy on the same machine; `--port` and `--https-port` are served beside it when set, so `selkies --unix-socket=/run/selkies.sock --port=3000 --https-port=3001` answers on all three.

The default username (set with `--basic-auth-user=` or `SELKIES_BASIC_AUTH_USER`), when not specified, is taken from the `CUSTOM_USER`, then `USERNAME`, then `USER` environment variable, and is `ubuntu` when none of them is set. The password has no default: set it with `--basic-auth-password=`, `SELKIES_BASIC_AUTH_PASSWORD`, `PASSWORD`, or `PASSWD`, or name a file holding it with `--basic-auth-password-file=` (`SELKIES_BASIC_AUTH_PASSWORD_FILE`), which keeps it off the command line and out of the environment; or pass `--enable-basic-auth=false` to serve without a login. Selkies refuses to start with basic authentication enabled and no password, so a login is never served that nobody chose a password for.

Dynamic resizing (`--enable-resize`, **on by default**) fits the remote resolution to the client window; the command above turns it off because it **must NOT** be enabled when streaming a physical monitor. Leave it on when streaming a virtual display (`Xvfb` or the Wayland backend) and skip the next step.

**3. Resize to your intended resolution (DO NOT resize when streaming a physical monitor):**

```bash
selkies resize 1920x1080
```

**UI scaling reaches the desktop through the X resources and its settings file.** On X11 the dashboard's UI scaling becomes `Xft.dpi` in the resource database and `~/.Xresources`, `Xft/DPI` in `~/.xsettingsd` (xsettingsd is told to reload), and the cursor size `Xcursor.size`. What a desktop needs besides comes from a YAML file in `selkies/desktops`, read from your `XDG_CONFIG_HOME` (`~/.config/selkies/desktops`), then each of `XDG_CONFIG_DIRS` (`/etc/xdg/selkies/desktops`) and `XDG_DATA_DIRS` (`/usr/share/selkies/desktops`), then the ones built in: XFCE (`20-xfce.yaml`, through `xfconf-query` and not the X resources), MATE (`30-mate.yaml`), GNOME's cursor size (`40-gnome.yaml`), LXQt's font (`50-lxqt.yaml`), and Openbox (`60-openbox.yaml`). The first valid file of a name wins, so a file of the same name replaces a built-in one (`{}` turns it off), and the files act in name order. A file that is not valid, is owned by another user, or is writable by its group or others is logged with the field at fault and skipped, and the next file of its name stands. Commands run without a shell, in the environment of the desktop's session process on this display so they reach its own bus, and only where the session's settings are its own (not under a targeted quarantine whose settings daemons are your desktop's). The fields, all optional:

| Field | Meaning |
|---|---|
| `desktop` | Names the session declares in `XDG_CURRENT_DESKTOP` (else `DESKTOP_SESSION`) when it runs this desktop, matched case-insensitively within it; a session that declares nothing runs it when `process` is installed. The first such file with `dpi` commands, or `x_resources: false`, takes the density. |
| `process` | The session process (its `comm`, as `pgrep -x` matches) whose environment the commands run in; required by `dpi`, `cursor`, and `qt_font`. A file without `desktop` acts wherever this process runs on the display. |
| `x_resources` | `false` keeps the density out of the X resources where the desktop's own store would scale it a second time (XFCE). |
| `dpi` | Commands, each a list of program and arguments, that give the desktop a density: `{dpi}`, `{scale}` (the whole scale where the density is one, else 1), `{ratio}` (the density over 96), `{cursor}` (32 at 96 DPI, scaled). They run in order and the first failure ends them, except a program written with a leading `-`, whose failure is passed over; they succeed when one did and none of the others failed. |
| `cursor` | Commands that give it a cursor size, `{size}`. The first file whose commands succeed ends the search. |
| `qt_font` | A Qt configuration under the session's configuration home whose `[Qt]` `font` is resolved to pixels at each density, so the platform theme repolishes running applications (`lxqt/lxqt.conf`); never written under a targeted quarantine. |
| `dpi_file` | `path` under the session's configuration home and a `pattern` whose first group is the density the desktop persists, read at startup. |
| `restart_for_monitors` | Window managers, by the name they advertise, that read the monitor set only as they start and are restarted once when a second display arrives on a server without outputs of its own. |

Cinnamon, for example, has no file built in and takes this one as `/etc/xdg/selkies/desktops/70-cinnamon.yaml`:

```yaml
desktop: [Cinnamon]
process: cinnamon-session
dpi:
  - [gsettings, set, org.cinnamon.desktop.interface, text-scaling-factor, "{ratio}"]
cursor:
  - [gsettings, set, org.cinnamon.desktop.interface, cursor-size, "{size}"]
```

**4. Check the [**Input Interposer**](components/input-interposer.md) section if you need to use joystick/gamepad devices from your web browser client, and the [**V4L2 Interposer**](components/v4l2-interposer.md) section for the webcam.**

You can install `selkies_input_interposer.so` and `selkies_v4l2_interposer.so` to any non-root path of your choice and point `SELKIES_INTERPOSER` and `SELKIES_WEBCAM_INTERPOSER` at them.

**5. (WebRTC mode only) If you switched to `--mode=webrtc` and the HTML5 web interface loads and the signaling connection works, but the WebRTC connection fails or the remote desktop does not start:**

**This step is only relevant to the opt-in WebRTC transport. The default WebSocket transport uses a single TCP port and needs no STUN/TURN server. In WebRTC mode, when there is very high latency or stutter and the TURN server is shown as `staticauth.openrelay.metered.ca` with a `relay` connection, this section is very important.**

Please read [**WebRTC and Firewall Issues**](firewall.md).

**6. Read [**Troubleshooting and FAQs**](faq.md) if something is not as intended and [**Usage**](usage.md) for more information on customizing.**

## A virtual machine

`selkies qemu` streams the screen of a virtual machine in place of a desktop, with nothing of Selkies in the guest. It carries the keyboard, the pointer, the sound, and the browser's webcam, and through the SPICE agent of the guest text and pictures on the clipboard and the files uploaded in the page. QEMU is started with its D-Bus display and a control socket:

```bash
qemu-system-x86_64 -enable-kvm -machine q35 -m 4G -device virtio-vga-gl \
    -audiodev dbus,id=guest-audio -device intel-hda -device hda-duplex,audiodev=guest-audio \
    -display dbus,p2p=yes,gl=on,audiodev=guest-audio \
    -qmp unix:/run/user/$UID/qemu-qmp.sock,server=on,wait=off \
    -device qemu-xhci -device usb-tablet -device usb-kbd disk.qcow2 &
selkies qemu --qmp /run/user/$UID/qemu-qmp.sock --wait --basic-auth-password=mypasswd
```

On a host without a GPU, write `-device virtio-vga` and leave out `gl=on`. The clipboard and uploads also need the device of the guest's agent, which the README has.

[Its README](https://github.com/selkies-project/selkies/tree/main/crates/selkies-qemu/README.md) has the devices for the agent and the webcam, libvirt, containers, and Windows guests, and [Proxmox, TrueNAS, and Unraid](proxmox-truenas.md) has the steps for a machine of each. A machine that offers its screen over VNC alone, such as the console of a hosted one, is streamed with [`--vnc-url`](usage.md#another-machines-screen).

## Advanced Install

**Choose between [Run a session](#run-a-session) and this section.**

[Run a session](#run-a-session) gets a session up. This section is what is inside one, and a full run script that starts the display and audio servers itself rather than attaching to yours. It matches the reference `Dockerfile` build procedure.

### Backgrounds

Selkies has a modularized architecture, but at runtime it is a **single executable**, `selkies`, the one every package and image carries, that:

- serves the HTML5 web client, which is compiled into it, from the same single port;
- captures and encodes the screen through the `pixelflux` library it links (H.264, H.265, VP8, VP9, and AV1, through NVENC or VA-API where the GPU carries the codec and in software elsewhere, or JPEG);
- captures and encodes audio through the `pcmflux` library it links (Opus, or uncompressed PCM over WebSockets);
- injects keyboard and mouse input through XTEST/XFixes on X11 and through the compositor on Wayland, and gamepad input through the Input Interposer's sockets or uinput;
- and, only for the opt-in WebRTC transport, uses its own WebRTC stack, the `selkies-rtc` crate.

`pixelflux`, `pcmflux`, and the web client all travel inside whichever medium you installed. There is **no separate multimedia-framework build or web-interface package to install**.

For more information, check the [Components](components/index.md) section.

The [All-In-One Desktop Containers](start.md#desktop-container) support unprivileged self-hosted Kubernetes clusters and Docker®/Podman.

### Run a full session on a standalone machine, cloud instance, or virtual machine

**NOTE: STUN/TURN is only relevant to the opt-in WebRTC transport (`--mode=webrtc`). The default WebSocket transport uses a single TCP port. If you use WebRTC mode and both your server and client have closed ports or a restrictive firewall, you will need an external STUN/TURN server capable of `srflx` or `relay` type ICE connections; either open the server's [UDP port or ports](firewall.md#self-hosted-instances), or follow the rest of [WebRTC and Firewall Issues](firewall.md).**

`selkies session` does all of this from one command, isolated from any desktop already on the screen: it starts its own buses and sound server (`--host` shares the host's instead), an Xvfb of its own (or, with `SELKIES_WAYLAND=true`, Selkies' compositor), the machine's default desktop, and Selkies with every argument it is given, and it preloads the libraries `SELKIES_INTERPOSER`, `FAKE_UDEV_LIB`, and `SELKIES_WEBCAM_INTERPOSER` name into that desktop. [Jupyter, Coder, and Open OnDemand](platforms.md) describes it in full:

```bash
selkies session --session=xfce --public --port=8080 --enable-https=true --basic-auth-password=mypasswd
```

The steps below do the same by hand, for a machine whose display, sound server, or desktop is set up on its own or has to outlive Selkies.

While this instruction assumes that you are installing this project systemwide, it is possible to install and run all components completely within the userspace.

**1. Install Selkies** in any of the ways above; a native package is what this script assumes, since it puts `selkies` on `PATH`.

**2. Build the Input Interposer to process gamepad input**, if you need to use joystick/gamepad devices from your web browser client in an environment without `/dev/uinput` — typically an unprivileged container. Where `/dev/uinput` is writable, Selkies registers gamepads as [kernel devices](components/input-interposer.md#kernel-gamepads) instead and this step, along with the `LD_PRELOAD` exports below, is unnecessary. Otherwise applications receive gamepad input only when they are started with the interposer preloaded, and `fake-udev` is additionally required for applications that discover devices through `libudev`. The packages, the bundle, and the container images carry both, built. Build them from source only where Selkies came without them (they are small `LD_PRELOAD` libraries needing only libc; `fake-udev` passes everything but the pads through to the system `libudev` it finds at runtime):

```bash
git clone https://github.com/selkies-project/selkies.git && cd selkies
apt-get update && apt-get install --no-install-recommends -y build-essential
make -C addons/input-interposer && PREFIX=/usr make -C addons/input-interposer install
make -C addons/fake-udev && install -Dm755 addons/fake-udev/libudev.so.1.0.0-fake /opt/lib/libudev.so.1.0.0-fake
```

Keep the fake `libudev` out of the system's library directories: under the name `libudev.so.1` there it would take the place of the system's own for every program of the machine.

On `x86_64`, add `apt-get install -y gcc-multilib && make -C addons/input-interposer install32` (and `make all32` in `addons/fake-udev`) for 32-bit applications such as most of the Steam and Wine catalog, since `/usr/$LIB` resolves per process bitness. Container images built on the `.deb`, `.rpm`, `.apk` or `.pkg.tar.zst` package need neither step: each of them already carries the interposer, and on `x86_64` the `.deb`, `.rpm`, and `.pkg.tar.zst` carry the 32-bit variant too.

More information can be found in [Input Interposer](components/input-interposer.md).

You can install `selkies_input_interposer.so` to any non-root path of your choice and point `SELKIES_INTERPOSER` at it. The webcam uplink has a matching library built the same way, `make -C addons/v4l2-interposer && PREFIX=/usr make -C addons/v4l2-interposer install`; see [V4L2 Interposer](components/v4l2-interposer.md).

SDL2 applications discover the four pads through `fake-udev`. Where discovery through `libudev` is unavailable — `SDL_JOYSTICK_DISABLE_UDEV=1`, an SDL sandbox build, or an SDL built without udev — export `SDL_JOYSTICK_DEVICE=/dev/input/event1000:/dev/input/event1001:/dev/input/event1002:/dev/input/event1003` instead, which needs no placeholder files. Never name the joydev nodes there: with `fake-udev` active, a `/dev/input/js0` hint is a second, different node for the slot SDL already enumerated as `event1000`, so the pad shows up twice.

**3. Run Selkies after changing the below script appropriately** (install `xvfb` and uncomment relevant sections if there is no real display, **DO NOT resize when streaming a physical monitor**)**:**

**For a desktop that runs on Wayland, leave `DISPLAY` out and give `selkies` the options of [Run a session](#run-a-session) step 1. You have to be logged in at the machine, or automatic login has to be on.**

```bash
export DISPLAY="${DISPLAY:-:0}"
# Configure the interposers: gamepads for the session's applications, and the
# webcam if the client's camera is forwarded into it
export SELKIES_INTERPOSER='/usr/$LIB/selkies_input_interposer.so'
export SELKIES_WEBCAM_INTERPOSER='/usr/$LIB/selkies_v4l2_interposer.so'
export FAKE_UDEV_LIB=/opt/selkies/lib/selkies/preload/libudev.so.1.0.0-fake  # /opt/lib/libudev.so.1.0.0-fake where step 2 built it
export LD_PRELOAD="${SELKIES_INTERPOSER}:${FAKE_UDEV_LIB}:${SELKIES_WEBCAM_INTERPOSER}${LD_PRELOAD:+:${LD_PRELOAD}}"
sudo mkdir -pm1777 /dev/input

# Commented sections are optional but may be mandatory based on setup

# Start a virtual X11 server if not already running, skip this line if an X server already exists or you are already using a display
# (-s 0 -dpms keeps the server's own screen saver and DPMS from ever blanking the framebuffer, as the desktop container and the AppImage do; see the FAQ on screen locking)
# Xvfb "${DISPLAY}" -screen 0 8192x4096x24 -s 0 -dpms +extension "COMPOSITE" +extension "DAMAGE" +extension "GLX" +extension "RANDR" +extension "RENDER" +extension "MIT-SHM" +extension "XFIXES" +extension "XTEST" +iglx +render -nolisten "tcp" -ac -noreset >/tmp/Xvfb_selkies.log 2>&1 &

# Wait for X server to start
# echo 'Waiting for X Socket' && until [ -S "/tmp/.X11-unix/X${DISPLAY#*:}" ]; do sleep 0.5; done && echo 'X Server is ready'

# Start its screen at the size it streams until a client resizes it, as the desktop container does (8192x4096 above is only the largest a resize can reach; a desktop or a capture started at it would take all of it)
# selkies resize 1920x1080

# Choose one between PulseAudio and PipeWire if not already running, either one must be installed

# Initialize PulseAudio (set PULSE_SERVER to unix:/run/pulse/native if your user is in the pulse-access group and pulseaudio is triggered with sudo/root), omit the below lines if a PulseAudio server is already running
# export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}"
# export PULSE_RUNTIME_PATH="${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}"
# export PULSE_SERVER="${PULSE_SERVER:-unix:${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}/native}"
# /usr/bin/pulseaudio -k >/dev/null 2>&1 || true
# /usr/bin/pulseaudio --verbose --log-target=file:/tmp/pulseaudio_selkies.log --disallow-exit &

# Initialize PipeWire
# export PIPEWIRE_LATENCY="256/48000"
# export DISABLE_RTKIT="y"
# export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}"
# export PIPEWIRE_RUNTIME_DIR="${PIPEWIRE_RUNTIME_DIR:-${XDG_RUNTIME_DIR:-/tmp}}"
# export PULSE_RUNTIME_PATH="${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}"
# export PULSE_SERVER="${PULSE_SERVER:-unix:${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/tmp}/pulse}/native}"
# pipewire &
# wireplumber &
# pipewire-pulse &

# Replace this line with your desktop environment session or skip this line if already running; on an NVIDIA GPU, export `MESA_LOADER_DRIVER_OVERRIDE=zink GALLIUM_DRIVER=zink LIBGL_KOPPER_DRI2=1` beforehand to run OpenGL through the NVIDIA Vulkan driver
# lxqt-session &

# Replace with your wanted resolution if using without resize, DO NOT USE if there is a physical display
# selkies resize 1920x1080

# Starts the remote desktop process with the interposers unloaded: they answer
# for /dev/input and /dev/video0 in the session's applications, which the
# gamepad and capture sides must keep seeing as the kernel reports them, and
# their process-wide hooks would sit under the server's own reads and polls.
# The two variables stay set, which is what tells Selkies applications reach
# the devices through the preload.
# In the default WebSocket mode, change `--encoder=` to `h265enc`, `vp8enc`, `vp9enc`, `av1enc` or `jpeg` for a different encoder; add `--use-cpu=true` to force software encoding
# For the WebRTC transport instead, add `--mode=webrtc` (the full-frame encoders stream over WebRTC; `jpeg` streams in the other modes alone)
# DO NOT set `--enable-resize=true` if there is a physical display
env -u LD_PRELOAD selkies --public --port=8080 --enable-https=true --basic-auth-user=user --basic-auth-password=mypasswd --encoder=h264enc --enable-resize=false &
```

The login, the encoder choice, and the HTTPS options behave as in [Run a session](#run-a-session) step 2.

**4. (WebRTC mode only) If you switched to `--mode=webrtc` and the HTML5 web interface loads and the signaling connection works, but the WebRTC connection fails or the remote desktop does not start:**

**This step is only relevant to the opt-in WebRTC transport. In WebRTC mode, when there is very high latency or stutter and the TURN server is shown as `staticauth.openrelay.metered.ca` with a `relay` connection, this section is very important.**

Please read [**WebRTC and Firewall Issues**](firewall.md).

**5. Read [**Troubleshooting and FAQs**](faq.md) if something is not as intended and [**Usage**](usage.md) for more information on customizing.**

### Install an unreleased build

Every commit to `main` that passes its suites is published as a pre-release named after its short commit hash on the [Releases](https://github.com/selkies-project/selkies/releases) page, carrying the same media a release does, so an unreleased commit installs like a release: give its hash to the installer. **Nothing here needs Docker®.**

```bash
curl -fsSL https://docs.selkies.io/install.sh | SELKIES_VERSION=<hash> sh
```

By hand, take the wheel, the `.deb`, `.rpm`, `.apk`, `.pkg.tar.zst`, the AppImage, or the single file from that pre-release and check it against its `SHA256SUMS`. Its files carry the version `0.0.0.dev0` and not the hash (`selkies-0.0.0.dev0-amd64.deb`), so the blocks above do not find them; [`gh release download`](https://cli.github.com/manual/gh_release_download) fetches them from a shell instead (`gh release download <hash> -R selkies-project/selkies -p "selkies-0*-$(uname -m).AppImage"`). A pre-release is never marked as the latest release, so the steps above keep installing the newest tagged one.

The container images are published to `ghcr.io` rather than attached to the pre-release, as `ghcr.io/selkies-project/selkies/base:main-ubuntu26.04` and `desktop:main-ubuntu26.04` (and the `debiantrixie` flavor of each), which every push moves onto the new build. Run one as the [Desktop Container](components/desktop-image.md) shows, or name it in a `FROM` line to build your own desktop on it — [Container Customization](development.md#container-customization) covers that. Replace `main` with `latest` in any of these tags for the newest release instead of the newest commit.
