---
title: Proxmox and TrueNAS
description: Use Selkies as the console of a virtual machine on Proxmox VE or TrueNAS, in the browser, with nothing of Selkies in the guest.
---

`selkies qemu` shows a virtual machine of Proxmox VE or TrueNAS in the browser,
from the firmware's screen to the desktop, with its keyboard, pointer, sound,
and clipboard, and files uploaded in the page. This page has what is particular
to the two. [The README of `selkies-qemu`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-qemu/README.md)
has the rest: every QEMU device, the webcam, Windows guests, and all options.

## How it fits together

Two processes run on the host for each virtual machine:

- **The relay** may talk to QEMU. It passes on the five commands Selkies needs
  and refuses every other.
- **Selkies** serves the page, as an ordinary user, and reaches QEMU through the
  relay alone.

They are apart because whoever holds QEMU's control socket (QMP) controls that
QEMU, which runs as root on Proxmox, and whoever holds libvirt's socket on
TrueNAS controls every virtual machine there. Both processes stay up while the
machine is off, and an open page returns by itself when it starts again.

Save the relay as `qmp-relay.py`:

<details>
<summary><code>qmp-relay.py</code></summary>

```python
"""qmp-relay.py SOCKET VM [USER]: answers `selkies qemu --qmp SOCKET --wait --reconnect` for VM.

VM is the UUID of a virtual machine of libvirt's, or qmp:PATH for QEMU's own QMP socket at PATH.
Selkies asks for the display's connection as over QMP, and again after each start of the machine.
Only the commands it needs pass. SOCKET is made anew at each start and handed to USER.
"""
import json, os, shutil, socket, sys, threading

ALLOWED = {"query-chardev", "getfd", "add_client", "system_reset", "system_powerdown"}


def by_libvirt(uuid):
    import libvirt, libvirt_qemu
    libvirt.registerErrorHandler(lambda *_: None, None)
    uri = os.environ.get("LIBVIRT_URI", "qemu+unix:///system?socket=/run/truenas_libvirt/libvirt-sock")

    def ask(message, fds):
        connection = libvirt.open(uri)
        try:
            domain = connection.lookupByUUIDString(uuid)
            reply = libvirt_qemu.qemuMonitorCommandWithFiles(domain, message, fds, 0)
            return json.loads(reply[0] if isinstance(reply, tuple) else reply)
        finally:
            connection.close()
    return ask


def by_qmp(path):
    held = {}

    def ask(message, fds):
        try:
            if "s" not in held:
                s = socket.socket(socket.AF_UNIX); s.connect(path)
                held["s"], held["f"] = s, s.makefile("r")
                held["f"].readline(); s.sendall(b'{"execute":"qmp_capabilities"}\n'); held["f"].readline()
            socket.send_fds(held["s"], [message.encode() + b"\n"], fds)
            while True:
                line = held["f"].readline()
                if not line: raise OSError("QEMU is gone")
                if "event" not in (reply := json.loads(line)): return reply
        except OSError:
            held.clear(); raise
    return ask


def log(name, reply, last={}):
    """Prints an answer where it differs from the last one to the same command."""
    answer = reply["error"].get("desc", "error") if "error" in reply else "ok"
    if last.get(name) != answer: print(name, answer, flush=True)
    last[name] = answer


def serve(client, ask, lock):
    with client:
        client.sendall(b'{"QMP": {"version": {}, "capabilities": []}}\n')
        waiting, fds = b"", []
        while True:
            data, new, _, _ = socket.recv_fds(client, 65536, 4)
            if not data: break
            waiting += data; fds += new
            while b"\n" in waiting:
                line, waiting = waiting.split(b"\n", 1)
                name = json.loads(line).get("execute")
                try:
                    if name == "qmp_capabilities": reply = {"return": {}}
                    elif name not in ALLOWED: raise PermissionError(f"{name} is not passed on")
                    else:
                        with lock: reply = ask(line.decode(), fds if name == "getfd" else [])
                except Exception as error:
                    reply = {"error": {"class": "GenericError", "desc": str(error)}}
                log(name, reply)
                if name == "getfd":
                    for fd in fds: os.close(fd)
                    fds = []
                client.sendall(json.dumps(reply).encode() + b"\n")


path, vm, *user = sys.argv[1:]
ask, lock = by_qmp(vm[4:]) if vm.startswith("qmp:") else by_libvirt(vm), threading.Lock()
if os.path.exists(path): os.unlink(path)
server = socket.socket(socket.AF_UNIX); os.umask(0o177); server.bind(path); server.listen()
if user: shutil.chown(path, user[0])
while True:
    threading.Thread(target=serve, args=(server.accept()[0], ask, lock), daemon=True).start()
```

</details>

The guest needs the SPICE agent for the clipboard and uploads: `spice-vdagent`
on Linux, and on Windows `virtio-win-guest-tools.exe` of the
[virtio-win](https://github.com/virtio-win/virtio-win-pkg-scripts/blob/master/README.md)
project, which also has the display driver. Sound needs nothing in it.

## Proxmox

Every command runs as root on the Proxmox host, here for the virtual machine
`100`.

**1. Give the machine a D-Bus display.** Stop and start it afterwards, since a
restart from inside the guest keeps the old QEMU:

```bash
VMID=100
qm set "$VMID" --vga virtio,clipboard=vnc --args "-audiodev dbus,id=selkies_snd \
-display dbus,p2p=yes,audiodev=selkies_snd \
-device ich9-intel-hda,id=selkies_hda,bus=pci.0,addr=0x1d \
-device hda-duplex,bus=selkies_hda.0,audiodev=selkies_snd \
-qmp unix:/run/qemu-server/$VMID-selkies.qmp,server=on,wait=off \
-set chardev.vdagent.backend=dbus -set chardev.vdagent.name=com.redhat.spice.0"
qm shutdown "$VMID" && qm start "$VMID"
```

- `--args` replaces the `args` the machine already has: `qm config 100` shows
  them, to be added to these.
- `clipboard=vnc` makes Proxmox add the guest agent's port, and the two `-set`
  options give that port to Selkies, with pictures and uploads. The clipboard of
  noVNC stops working; its picture and keyboard stay.
- The QMP socket is one of its own, beside the one Proxmox uses, and only root
  can open it.

**2. Install Selkies** with [its package](native.md#packages), and PulseAudio
for the sound:

```bash
apt-get install -y --no-install-recommends pulseaudio pulseaudio-utils
```

**3. Add the user, the relay, and a password:**

```bash
useradd --system --user-group --no-create-home --shell /usr/sbin/nologin selkies-vm
install -m 644 qmp-relay.py /usr/local/lib/qmp-relay.py
install -d -m 700 /etc/selkies-vm
(umask 077; tr -dc A-Za-z0-9 < /dev/urandom | head -c 40 > /etc/selkies-vm/password)
```

**4. Add the two services**, which serve any number of machines. The relay, as
`/etc/systemd/system/selkies-relay@.service`:

```ini
[Unit]
Description=QMP relay for the Selkies console of VM %i

[Service]
ExecStart=/usr/bin/python3 -I /usr/local/lib/qmp-relay.py /run/selkies-relay-%i/vm.sock qmp:/run/qemu-server/%i-selkies.qmp selkies-vm
RuntimeDirectory=selkies-relay-%i
Restart=always
RestartSec=2
CapabilityBoundingSet=CAP_CHOWN
NoNewPrivileges=yes
PrivateNetwork=yes
PrivateDevices=yes
PrivateTmp=yes
ProtectHome=yes
ProtectSystem=strict
RestrictAddressFamilies=AF_UNIX

[Install]
WantedBy=multi-user.target
```

Selkies, as `/etc/systemd/system/selkies-vm@.service`:

```ini
[Unit]
Description=Selkies console of VM %i
Wants=selkies-relay@%i.service
After=selkies-relay@%i.service

[Service]
User=selkies-vm
StateDirectory=selkies-vm/%i
RuntimeDirectory=selkies-vm-%i
RuntimeDirectoryMode=0700
LoadCredential=password:/etc/selkies-vm/password
Environment=HOME=%S/selkies-vm/%i XDG_RUNTIME_DIR=%t/selkies-vm-%i
Environment=SELKIES_PUBLIC=true SELKIES_HTTPS_PORT=8443
Environment=SELKIES_HTTPS_CERT=%S/selkies-vm/%i/tls.pem SELKIES_HTTPS_KEY=%S/selkies-vm/%i/tls.key
Environment=SELKIES_BASIC_AUTH_USER=admin SELKIES_BASIC_AUTH_PASSWORD_FILE=%d/password
EnvironmentFile=-/etc/selkies-vm/%i.env
ExecStartPre=/bin/sh -c 'until [ -S /run/selkies-relay-%i/vm.sock ]; do sleep 0.1; done'
ExecStart=/bin/sh -c 'pulseaudio -n --daemonize=yes --exit-idle-time=-1 -L module-native-protocol-unix -L "module-null-sink sink_name=output rate=48000 channels=2"; exec selkies qemu --qmp /run/selkies-relay-%i/vm.sock --wait --reconnect --audio-sink output'
Restart=always
RestartSec=5
NoNewPrivileges=yes
PrivateDevices=yes
PrivateTmp=yes
ProtectHome=yes
ProtectSystem=strict

[Install]
WantedBy=multi-user.target
```

**5. Start them**, now and with the host:

```bash
systemctl daemon-reload
systemctl enable --now selkies-relay@100 selkies-vm@100
```

The console is at `https://HOST:8443`, for the user `admin` with the password in
`/etc/selkies-vm/password`. Each further machine needs a port of its own, in
`/etc/selkies-vm/VMID.env`:

```ini
SELKIES_HTTPS_PORT=8444
```

`journalctl -u selkies-relay@100 -u selkies-vm@100` shows what both say.

## TrueNAS

TrueNAS runs its virtual machines through libvirt, whose AppArmor profile keeps
QEMU from opening a QMP socket of its own, so the relay asks libvirt instead.
Nothing in TrueNAS is changed: the relay and Selkies are containers, for which a
pool has to be chosen under **Apps**. The commands run in a shell of TrueNAS, as
root, here for the virtual machine `myvm`.

**1. Give the machine a D-Bus display.** Shut it down first. This removes its
SPICE display, sets its video card, and adds the devices:

```bash
VM=$(midclt call vm.query '[["name","=","myvm"]]' | jq '.[0].id')
for DISPLAY_ID in $(midclt call vm.device.query "[[\"vm\",\"=\",$VM],[\"attributes.dtype\",\"=\",\"DISPLAY\"]]" | jq '.[].id'); do
  midclt call vm.device.delete "$DISPLAY_ID"
done
midclt call vm.update "$VM" '{"video_model": "VIRTIO", "command_line_args": "-audiodev dbus,id=selkies_snd -display dbus,p2p=yes,audiodev=selkies_snd -device ich9-intel-hda,id=selkies_hda,addr=0x1d -device hda-duplex,bus=selkies_hda.0,audiodev=selkies_snd -device virtio-serial-pci,id=selkies_ser,addr=0x1c -chardev dbus,id=selkies_agent,name=com.redhat.spice.0 -device virtserialport,bus=selkies_ser.0,chardev=selkies_agent,name=com.redhat.spice.0 -device qemu-xhci,id=selkies_usb,addr=0x1b -device usb-tablet,bus=selkies_usb.0"}' | jq '{name, uuid}'
midclt call vm.start "$VM"
```

It prints the machine's UUID, which step 3 needs. `command_line_args` replaces
what the machine already has there. The devices name their PCI slots, since one
without takes the slot libvirt gives to the video card, and the machine does not
start.

**2. Make a folder on a pool**, `/mnt/POOL/selkies`, with `qmp-relay.py`, a
password, and this `Dockerfile`:

```dockerfile
FROM debian:trixie-slim
ARG SELKIES_VERSION
ADD https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-amd64.deb /tmp/selkies.deb
RUN apt-get update \
 && apt-get install -y --no-install-recommends /tmp/selkies.deb pulseaudio pulseaudio-utils python3 python3-libvirt xkb-data \
 && rm -rf /var/lib/apt/lists/* /tmp/selkies.deb \
 && useradd --system --uid 64802 --user-group --create-home selkies-vm
COPY qmp-relay.py /
```

```bash
(umask 077; tr -dc A-Za-z0-9 < /dev/urandom | head -c 40 > password; chown 64802 password)
```

**3. Add `compose.yaml`** beside them, with the [version of Selkies](https://github.com/selkies-project/selkies/releases)
and the machine's UUID filled in:

```yaml
services:
  relay:
    image: selkies-vm
    build:
      context: .
      args:
        SELKIES_VERSION: "VERSION"
    command: python3 -I /qmp-relay.py /run/relay/vm.sock VM-UUID selkies-vm
    restart: unless-stopped
    network_mode: none
    cap_drop: [ALL]
    cap_add: [CHOWN]
    security_opt: ["no-new-privileges:true"]
    volumes:
      - /run/truenas_libvirt:/run/truenas_libvirt
      - relay:/run/relay
  selkies:
    image: selkies-vm
    pull_policy: never
    depends_on: [relay]
    command:
      - sh
      - -c
      - |
        mkdir -p -m 700 "$$XDG_RUNTIME_DIR"
        pulseaudio -n --daemonize=yes --exit-idle-time=-1 -L module-native-protocol-unix -L "module-null-sink sink_name=output rate=48000 channels=2"
        exec selkies qemu --qmp /run/relay/vm.sock --wait --reconnect --audio-sink output
    environment:
      XDG_RUNTIME_DIR: /tmp/selkies-vm
      SELKIES_PUBLIC: "true"
      SELKIES_HTTPS_PORT: "8443"
      SELKIES_BASIC_AUTH_USER: admin
      SELKIES_BASIC_AUTH_PASSWORD_FILE: /run/secrets/password
    user: selkies-vm
    pid: host
    ports: ["8443:8443"]
    restart: unless-stopped
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    volumes:
      - relay:/run/relay:ro
      - ./password:/run/secrets/password:ro
volumes:
  relay:
```

**4. Start both:**

```bash
docker compose up -d --build
```

The console is at `https://TRUENAS:8443`, for the user `admin` with the password
in the file. Docker starts both again with TrueNAS.

- `pid: host` lets QEMU see who connects to its display. Without it the sign-in
  to the display fails.
- For another machine, use a folder, UUID, and port of its own.

## Good to know

- **Restarts:** when the guest restarts itself, the connection stays and the
  page shows the shutdown, the firmware, and the boot. When the host stops and
  starts the machine, the page waits and returns by itself.
- **New devices:** what the page offers (sound, uploads, the webcam) is what the
  machine had when Selkies first connected. After adding devices to it, restart
  Selkies once: `systemctl restart selkies-vm@100`, or
  `docker compose restart selkies`.
- **Webcam on TrueNAS:** add this to the machine's arguments, and restart Selkies
  once:

  ```text
  -chardev dbus,id=selkies_cam,name=org.qemu.usbredir.webcam -device usb-redir,chardev=selkies_cam,bus=selkies_usb.0
  ```

- **First start:** `--reconnect` alone does not cover a machine that is still off
  when Selkies starts; `--wait` does.
- **No clipboard in Windows:** its SPICE agent can end when Windows signs in while
  Selkies is not running. `Restart-Service spice-agent`, in a PowerShell of an
  administrator, brings it back.
- **Text alone:** without the two `-set` options on Proxmox, or with a
  `qemu-vdagent` device on TrueNAS, QEMU itself speaks to the guest's agent, and
  the clipboard carries text and nothing else, and XFCE does not follow the
  window. For a Linux guest, then also set
  `SELKIES_CLIPBOARD_CRLF=false`, or text copied on Windows keeps its line ends.

## The size of the desktop

The guest is offered the size of the browser's window. A desktop takes it as it
starts, and with two pages open the first to connect decides. When the window
changes later, most desktops follow by themselves, and for XFCE on X11 the
[SPICE agent](https://github.com/selkies-project/selkies/tree/main/crates/selkies-qemu/README.md#guest-agent)
sets the size, the first time after about ten seconds.

**Windows** follows with a service from the virtio-win ISO. In a PowerShell of an
administrator, with the ISO as drive `D:` (`w11` is the folder for Windows 11):

```powershell
mkdir "C:\Program Files\viogpu"
copy D:\viogpudo\w11\amd64\vgpusrv.exe, D:\viogpudo\w11\amd64\viogpuap.exe "C:\Program Files\viogpu"
& "C:\Program Files\viogpu\vgpusrv.exe" -i
```

### A set size while nobody is connected

A Linux desktop on X11 can go back to a size of its own when the last page closes, so that
whatever else looks at it finds a normal screen and not the shape of a phone.
`SELKIES_RUN_AFTER_CONNECT` and `SELKIES_RUN_AFTER_DISCONNECT` run beside
Selkies, not in the guest, and Selkies may not reach the guest's system. So a
third process does, through the QEMU guest agent (`qemu-guest-agent` in the
guest, and on Proxmox `qm set 100 --agent 1`), and Selkies only tells it whether
somebody is there. Both commands are needed: a window that returns with its old
size is no change to the guest.

Save it as `guest-size.py`:

<details>
<summary><code>guest-size.py</code></summary>

```python
"""guest-size.py FIFO VM DESKTOP-USER SIZE OWNER: sizes a Linux guest's X11 desktop by its agent.

VM is a number of Proxmox's or a UUID of libvirt's. "connected", written to FIFO by OWNER, gives
the desktop the browser's size, and any other word gives it SIZE.
"""
import json, os, shutil, subprocess, sys

fifo, vm, user, size, owner = sys.argv[1:]


def in_guest(*command):
    if vm.isdigit():
        subprocess.run(["qm", "guest", "exec", vm, "--", *command], check=True, stdout=subprocess.DEVNULL)
        return
    import libvirt, libvirt_qemu
    uri = os.environ.get("LIBVIRT_URI", "qemu+unix:///system?socket=/run/truenas_libvirt/libvirt-sock")
    connection = libvirt.open(uri)
    try:
        call = {"execute": "guest-exec", "arguments": {"path": command[0], "arg": command[1:]}}
        libvirt_qemu.qemuAgentCommand(connection.lookupByUUIDString(vm), json.dumps(call), 10, 0)
    finally:
        connection.close()


if os.path.exists(fifo): os.unlink(fifo)
os.mkfifo(fifo, 0o600)
words = open(os.open(fifo, os.O_RDWR))  # open for both, so that no writer leaving ends it
shutil.chown(fifo, owner)
for word in words:
    mode = "--auto" if word.strip() == "connected" else f"--mode {size}"
    try: in_guest("/bin/su", "-", user, "-c", f"DISPLAY=:0 xrandr --output Virtual-1 {mode}")
    except Exception as error: print(error, flush=True)
```

</details>

**On Proxmox**, put it in `/usr/local/lib`, and add
`/etc/systemd/system/selkies-size@.service`, with the name of the guest's user
in place of `demo`:

```ini
[Unit]
Description=Desktop size of VM %i for Selkies

[Service]
ExecStart=/usr/bin/python3 -I /usr/local/lib/guest-size.py /run/selkies-size-%i/fifo %i demo 1920x1200 selkies-vm
RuntimeDirectory=selkies-size-%i
Restart=always

[Install]
WantedBy=multi-user.target
```

Then in `/etc/selkies-vm/100.env`:

```ini
SELKIES_RUN_AFTER_CONNECT="timeout 5 sh -c 'echo connected > /run/selkies-size-100/fifo'"
SELKIES_RUN_AFTER_DISCONNECT="timeout 5 sh -c 'echo alone > /run/selkies-size-100/fifo'"
```

```bash
systemctl daemon-reload
systemctl enable --now selkies-size@100
systemctl restart selkies-vm@100
```

**On TrueNAS**, put it beside `compose.yaml`, add `COPY guest-size.py /` to the
`Dockerfile`, and add this service:

```yaml
  size:
    image: selkies-vm
    pull_policy: never
    command: python3 -I /guest-size.py /run/relay/fifo VM-UUID demo 1920x1200 selkies-vm
    restart: unless-stopped
    network_mode: none
    cap_drop: [ALL]
    cap_add: [CHOWN]
    security_opt: ["no-new-privileges:true"]
    volumes:
      - /run/truenas_libvirt:/run/truenas_libvirt
      - relay:/run/relay
```

Then add these to the `environment` of `selkies`, and run
`docker compose up -d --build` again:

```yaml
      SELKIES_RUN_AFTER_CONNECT: "timeout 5 sh -c 'echo connected > /run/relay/fifo'"
      SELKIES_RUN_AFTER_DISCONNECT: "timeout 5 sh -c 'echo alone > /run/relay/fifo'"
```

## Behind a reverse proxy

The certificate Selkies makes for itself brings a browser's warning. A reverse
proxy gives the console a name with a certificate of its own, and can put another
sign-in before it. This is Caddy with
[oauth2-proxy](https://oauth2-proxy.github.io/oauth2-proxy/) in front, which
lets in the accounts it is set up for, and adds Selkies' own password, so nobody
types it:

```text
vm.example.com {
	forward_auth oauth2-proxy:4180 {
		uri /oauth2/auth
		@error status 401
		handle_response @error {
			redir * https://oauth.example.com/oauth2/start?rd={scheme}://{host}{uri} 302
		}
	}
	reverse_proxy https://HOST:8443 {
		header_up Host {hostport}
		header_up Authorization "Basic {file./etc/caddy/selkies-auth}"
		transport http {
			tls_insecure_skip_verify
		}
	}
}
```

`selkies-auth` holds the login in Base64, without a line end:

```bash
printf 'admin:%s' "$(cat password)" | base64 -w0 > selkies-auth
```

Selkies refuses a connection whose origin is not the name it was asked for, and
the `Host` line gives it that name. Without oauth2-proxy, leave out `forward_auth` and the `Authorization` line, and
the page asks for Selkies' own login. Whoever reaches `HOST:8443` directly is
asked for it either way.

## The short way on Proxmox

To try it on Proxmox without the relay and the services, do steps 1 and 2 and
run Selkies as root on QEMU's own socket:

```bash
selkies qemu --qmp /run/qemu-server/100-selkies.qmp --wait --reconnect \
  --public --https-port 8443 --basic-auth-user=admin --basic-auth-password=mypasswd
```

Selkies then controls all of that QEMU and is root on the host, so keep this to a
trial on a network you trust. It has no sound, which needs a sound server beside
it.
