---
title: Jupyter, Coder, and Open OnDemand
description: Offer a Selkies desktop from a Jupyter server, a Coder workspace, or an Open OnDemand portal, behind the platform's own login and proxy, on whatever desktop the host has installed.
---

Each platform below authenticates its users and proxies HTTP and WebSockets to
one port or socket of a process it starts, which is all Selkies needs: the
default WebSocket transport carries the whole session on that one port, and the
client derives its path prefix from the URL it was loaded from. None of this
involves WebRTC, STUN, or TURN.

## selkies session

What the platform starts is `selkies session`, a command of the `selkies`
executable, which the AppImage runs given `session` as its first argument, on a
host where nothing can be installed ([Native Install](native.md)). It brings up
what the host lacks and then Selkies, passing it every argument it does not take
itself, so the port, the socket, the login, and every other
[setting](settings.md) are Selkies' own, from the command line or `SELKIES_*`
variables alike. `selkies` run with no arguments at all is this command on
Selkies' own desktop shell, over HTTPS behind a login whose password you set
([Native Install](native.md#your-own-desktop-in-a-browser)):

- **Isolation**: the session is its own, sharing only the home directory with the
  host: its runtime directory, its buses, its sound server, and its display, so a
  desktop started on a machine that already has one neither plays through the
  host's speakers nor streams its audio, and the host's processes are never taken
  for the session's. `--host` instead shares the host's runtime directory, session
  and system buses, and sound server, for a desktop that is to run off the host's
  own services. `--runtime-dir DIR` runs the isolated session in `DIR` rather
  than a directory made for it and removed with it: a container names the one its
  shells are given, and the session empties it when it starts.
- **Configuration**: what the session writes for its desktop stays out of the
  configuration of a desktop the same home logs into, under
  `~/.local/state/selkies/quarantine` (`--quarantine-xdg`,
  `SELKIES_QUARANTINE_XDG`, `targeted` unless named; `HOME` stays the user's
  either way). `targeted` moves only Selkies' own writes, the GTK
  `settings.ini`, the file manager's desktop entries and folder handler, an
  openbox or labwc theme and `rc.xml`, and an X11 density, which the session
  reads beneath the user's own configuration through `XDG_CONFIG_DIRS` and
  `XDG_DATA_DIRS`, while the applications keep the user's XDG homes. On the
  session's own bus the settings daemons it activates, dconf and xfconfd,
  keep GSettings and XFCE's settings in the quarantine as well, read over
  the user's own, so a GNOME, MATE, or XFCE session takes the theme and the
  density there; under `--host`, whose bus is the host's, they are left
  alone, as are the `gtk.css` accent and `lxqt.conf` everywhere, an LXQt
  session taking a density through the X resources. `full` moves
  `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, and `XDG_CACHE_HOME`
  there, the applications' own configuration and GSettings included (under
  `--host` the GSettings writes still go through the host's session bus, to
  the host's own settings). `off` writes into the user's XDG homes, for a
  home that is the session's own: the container images set it.
- **Desktops**: how the UI scaling and cursor size reach a desktop, and which
  window managers restart for a new monitor layout, come from settings files a
  host or image can add to for a desktop Selkies has no file for
  ([Native Install](native.md#run-a-session)).
- **Buses**: a session bus at `$XDG_RUNTIME_DIR/bus`, where D-Bus clients look
  when no address is named, that Selkies, its window manager, and the desktop all
  join, and a system bus of the session's own (`DBUS_SYSTEM_BUS_ADDRESS`).
- **Audio**: PipeWire, else PulseAudio, of the session's own; PulseAudio loads
  only its socket, not the host's or the user's `default.pa`. ALSA's PulseAudio
  plugin, the host's where it has one and else the bundle's, becomes the default
  device of the session's ALSA applications, which would otherwise find no sound
  card (`ALSA_CONFIG_PATH`, read after the host's and the user's ALSA
  configuration); a PipeWire session keeps PipeWire's own ALSA plugin where the
  host has it. Under `--host`, the sound server the environment names or runs
  comes first, and ALSA keeps the host's configuration.
- **GPU**: what `selkies gpu-probe` finds decides the session's GL: GLX goes to
  the vendor library that renders on the X server's render node, Mesa reaches a
  GPU it has no driver for through Zink where the Vulkan driver can present
  (`SELKIES_DISABLE_ZINK=true` keeps it out), and a Wayland session whose compositor
  cannot reach a GPU that is here runs on X11 instead
  (`SELKIES_WAYLAND_X11_FALLBACK=false` keeps Wayland in software). Where a
  container runtime passes in the NVIDIA driver's libraries without the files that
  point EGL, Vulkan, OpenCL, and GBM at them, the session writes those into its
  runtime directory and points the loaders there, with no root.
- **Display**: on the X11 backend, an Xvfb that admits only the session's own
  cookie, whatever version the host ships, on the display `DISPLAY` names where
  that one is free and else on the first free one; it renders on the GPU
  where the server offers glamor, and comes up without GLX where its GLX cannot
  load. On the Wayland backend (`SELKIES_WAYLAND=true` or `--wayland`), Selkies'
  own compositor, and the `/tmp/.X11-unix` directory a host's boot would make,
  where the XWayland of a nested KDE session puts its socket.
- **Desktop**: a session the host has installed, found as a display manager
  finds one in the `xsessions` or `wayland-sessions` directories of the XDG data
  directories (`~/.local/share` first, so a user adds one without root).
  `--session` names it by file, desktop, or program name (`xfce`, `kde`, `lxqt`,
  `gnome`, `plasma`, `startxfce4`) or gives a command to run instead, and
  `--wayland-session` names the one the Wayland backend runs in its place, for a
  deployment with a desktop script per backend. Unset, the
  desktop `XDG_CURRENT_DESKTOP` names comes first, then the host's default: the
  user's last choice in `~/.dmrc`, LightDM's `user-session`, GDM's
  `FallbackSession`, the `x-session-manager` alternative, or
  `/etc/sysconfig/desktop`. Without either, a session named after its own
  desktop goes first (`gnome` before `gnome-xorg` or a kiosk session). A name
  only the other backend's sessions carry stands for their desktop, so a
  default recorded for X11 finds the same desktop's Wayland session; where the
  desktop has no session for the backend (KDE Plasma 6.8 and later ship none
  for X11), `selkies session` says which backend has it. On the Wayland backend
  the session is a compositor or a desktop that starts one, nested in Selkies'
  own; KDE Plasma 6.8 and later nest only on the compositor's GPU renderer,
  since KWin's Wayland backend composites with OpenGL alone. A desktop that exits
  is started again, at once after a run that lasted and after a growing wait after
  one that exited right after starting, until five such exits in a row show it
  cannot start. On X11 the applications stay on the display meanwhile; on
  Wayland they go with the desktop's compositor. What was detached from its
  terminal (`tmux`, `nohup`) goes on in either case, until the session stops.

```bash
selkies session --session=xfce --enable-basic-auth=false            # http://localhost:8080
SELKIES_WAYLAND=true selkies session --session=labwc --port=8081 --enable-basic-auth=false
```

SIGTERM, SIGINT, or
SIGHUP stops Selkies first and then everything the session started; started in
the background by a script that exits, the session keeps running. To stream a
display that already exists instead, run `selkies` itself.

## Jupyter

The Jupyter server proxy starts and proxies processes beside a notebook server,
and the `selkies` package registers a desktop with it:

```bash
pip install 'selkies[jupyter]'
```

Every Jupyter server in that environment then shows a **Selkies** item in the
launcher and serves the desktop at `<server>/selkies/`, in a tab of its own
since a notebook panel cannot hold the pointer or the keyboard. The proxy
starts `selkies session` on a Unix socket in a directory only the user reaches
and authenticates the route with Jupyter's token or login, so Selkies runs
without a login of its own; the session ends with the server, a killed one
included. The same holds under JupyterHub, where each user's server offers
their own desktop. The environment the server starts in chooses the rest:
`XDG_CURRENT_DESKTOP` the desktop, `SELKIES_WAYLAND` the backend. The host
brings what the wheel leaves to it, the desktop: the wheel is the release
bundle repackaged, so it carries its own X servers, `xkbcomp`, PulseAudio and
dbus-daemon, and the `selkies` executable needs only the host's C library and
`libgcc`, opening libgbm and the GPU's own libraries where the host has them.

## Coder

A [module](https://github.com/selkies-project/selkies/tree/main/addons/coder)
adds a desktop app to any workspace that has a desktop installed. Its variables
(`agent_id`, `desktop_environment`, `port`, `order`, `group`, `subdomain`, and
`share`) have the names they have in the VNC desktop module of Coder's registry,
so a template swaps one for the other or offers both:

```tf
module "selkies" {
  count               = data.coder_workspace.me.start_count
  source              = "git::https://github.com/selkies-project/selkies.git//addons/coder"
  agent_id            = coder_agent.main.id
  desktop_environment = "xfce"
}
```

Where the workspace has no `selkies session` or no Xvfb, the module installs
the release's native package, which carries its own Xvfb and PulseAudio and
takes `sudo` without a password; `selkies_version` picks the release. Selkies
listens on the workspace's loopback addresses without a login or TLS of its own,
and Coder authenticates and proxies the app, on a subdomain or a path
(`subdomain = false`). `wayland = true` streams the Wayland backend.
`coder port-forward <workspace> --tcp 8080:8080` reaches the same session at
`http://localhost:8080`, which browsers treat as a secure context for the
clipboard, gamepads, and the microphone.

## Open OnDemand

A [batch connect app](https://github.com/selkies-project/selkies/tree/main/addons/ondemand)
on the basic template runs `selkies session` on the compute node, on the port
the portal chose, and connects the browser through the portal's reverse proxy
at `/rnode/<host>/<port>/`, behind the portal's login:

```bash
sudo cp -r addons/ondemand /var/www/ood/apps/sys/selkies
```

Selkies listens on the node's addresses for the proxy, in
[secure mode](secure-mode.md): the job sets a master token, provisions one
session token once Selkies answers, and only then reports the session running,
and the view's link carries that token in its fragment, so no one else on the
cluster network reaches the session and the portal's access log never records
the token. `form.yml` offers the desktop and the backend, and holds
in `selkies_command` how the node finds Selkies: `selkies session` from a native
package or a module, `<AppImage> session`, or
`apptainer exec --nv <image> selkies session` with the flags
[Getting Started](start.md#apptainer) gives an image, a home of its own
among them, so the session keeps its settings and downloads apart from the
host's home.
`submit.yml.erb` takes what the site's scheduler needs beyond the hours and the
queue, and the portal's `host_regex` has to admit the nodes, as for every
interactive app.
