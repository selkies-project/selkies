---
title: Proxmox, TrueNAS, and Unraid
description: Use Selkies as the console of a virtual machine on Proxmox VE, TrueNAS, or Unraid, in the browser, with nothing of Selkies in the guest.
---

`selkies qemu` shows a virtual machine of Proxmox VE, TrueNAS, or Unraid in the browser,
from the firmware's screen to the desktop, with its keyboard, pointer, sound,
and clipboard, and files uploaded in the page. This page has what is particular
to the three. [The README of `selkies-qemu`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-qemu/README.md)
has the rest: every QEMU device, the webcam, Windows guests, and all options.

## How it fits together

Two processes run on the host for each virtual machine, and on [Unraid](#unraid)
the second alone:

- **The relay** may talk to QEMU. It builds the few commands Selkies needs by
  itself, for the machine's display and its buttons, and refuses every other.
- **Selkies** serves the page, as an ordinary user, and reaches QEMU through the
  relay alone.

They are apart because whoever holds QEMU's control socket (QMP) controls that
QEMU, which runs as root on Proxmox, and whoever holds libvirt's socket on
TrueNAS controls every virtual machine there. For the same reason each machine
has a user and a password of its own here: processes of one user reach each
other. Both processes stay up while the machine is off, and an open page returns
by itself when it starts again. On Unraid, Selkies runs as root and connects to the
machine's bus itself; it ends with the machine, and a loop starts it again.

The relay is a guard for the host and its other machines, not for the machine
itself. Whoever takes over Selkies' process has what the page gives its user: the
screen, the keyboard, the pointer, the sound, and the clipboard of that machine,
files into it, and its reset and power buttons.

It is a short Python script,
[`qmp-relay.py`](https://github.com/selkies-project/selkies/blob/main/infra/qemu/qmp-relay.py),
which the steps below fetch in the version of Selkies that is installed.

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

**2. Install Selkies** with [its package](native.md#packages), which brings all
it takes for the sound.

**3. Add the user, the relay, and a password:**

```bash
useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "selkies-vm-$VMID"
VERSION=$(selkies --version | awk 'NR == 1 {print $2}')
curl -fsSL -o /usr/local/lib/qmp-relay.py \
  "https://raw.githubusercontent.com/selkies-project/selkies/$VERSION/infra/qemu/qmp-relay.py"
install -d -m 700 /etc/selkies-vm
(umask 077; tr -dc A-Za-z0-9 < /dev/urandom | head -c 40 > "/etc/selkies-vm/$VMID.password")
```

**4. Add the two services**, which serve any number of machines. The relay, as
`/etc/systemd/system/selkies-relay@.service`:

```ini
[Unit]
Description=QMP relay for the Selkies console of VM %i

[Service]
ExecStart=/usr/bin/python3 -I /usr/local/lib/qmp-relay.py /run/selkies-relay-%i/vm.sock qmp:/run/qemu-server/%i-selkies.qmp selkies-vm-%i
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
User=selkies-vm-%i
StateDirectory=selkies-vm/%i
RuntimeDirectory=selkies-vm-%i
RuntimeDirectoryMode=0700
LoadCredential=password:/etc/selkies-vm/%i.password
Environment=HOME=%S/selkies-vm/%i XDG_RUNTIME_DIR=%t/selkies-vm-%i
Environment=SELKIES_PUBLIC=true SELKIES_HTTPS_PORT=8443
Environment=SELKIES_HTTPS_CERT=%S/selkies-vm/%i/tls.pem SELKIES_HTTPS_KEY=%S/selkies-vm/%i/tls.key
Environment=SELKIES_BASIC_AUTH_USER=admin SELKIES_BASIC_AUTH_PASSWORD_FILE=%d/password
EnvironmentFile=-/etc/selkies-vm/%i.env
ExecStart=/usr/bin/selkies qemu --qmp /run/selkies-relay-%i/vm.sock --wait --reconnect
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
`/etc/selkies-vm/100.password`. For each further machine, repeat steps 1, 3, and 5
with its number, and give it a port of its own, in `/etc/selkies-vm/VMID.env`:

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

**2. Make a folder on a pool**, `/mnt/POOL/selkies`, with a password and this
`Dockerfile`:

```dockerfile
FROM debian:trixie-slim
ARG SELKIES_VERSION
ADD https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-amd64.deb /tmp/
ADD https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/SHA256SUMS /tmp/
RUN cd /tmp && sha256sum --check --ignore-missing SHA256SUMS \
 && apt-get update \
 && apt-get install -y --no-install-recommends /tmp/selkies-*.deb python3 python3-libvirt xkb-data \
 && rm -rf /var/lib/apt/lists/* /tmp/selkies-*.deb /tmp/SHA256SUMS \
 && useradd --system --uid 64802 --user-group --create-home selkies-vm
ADD https://raw.githubusercontent.com/selkies-project/selkies/${SELKIES_VERSION}/infra/qemu/qmp-relay.py /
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
    command: selkies qemu --runtime-dir /tmp/selkies-vm --qmp /run/relay/vm.sock --wait --reconnect
    environment:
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
      - state:/home/selkies-vm
volumes:
  relay:
  state:
```

**4. Start both:**

```bash
docker compose up -d --build
```

The console is at `https://TRUENAS:8443`, for the user `admin` with the password
in the file. Docker starts both again with TrueNAS.

- `pid: host` lets QEMU see who connects to its display. Without it the sign-in
  to the display fails.
- For another machine, use a folder, UUID, password, and port of its own. Also
  write another number in place of `64802`, and another name in the `image`
  lines: with the same number, whoever takes over the Selkies of one machine
  reaches the other through `pid: host`.

## Unraid

Unraid runs its virtual machines through libvirt, which gives each one with a
D-Bus display a message bus of its own. Selkies connects to that bus and can reach
neither libvirt nor QMP, so no relay is needed. The bus lets in only root, so
Selkies runs as root in its container, without any capability. The container sees
the bus of every machine set up this way, so whoever takes over one Selkies
reaches all of their displays. The commands run in Unraid's terminal, as root,
here for the virtual machine `myvm`.

**1. Check the machine's name.** Use only the letters A to Z, large or small, digits,
`-`, and `_`: libvirt puts the name into the address of the bus as it is, and with a
space in it, as in `Windows 11`, the machine would not start. Its first 20 characters
have to differ from those of your other machines' names. If need be, shut the machine
down, choose **Edit**, and rename it in the form view.

**2. Give the machine a D-Bus display.** Shut it down, choose **Edit**, and switch
to **XML View**. Inside `<devices>`, remove `<video>`, `<audio>`, `<sound>`, and
the `<channel>` whose target is `com.redhat.spice.0`, as far as they are there, and
add these in their place:

```xml
<video><model type='virtio'/></video>
<graphics type='dbus'><audio id='1'/></graphics>
<audio id='1' type='dbus'/>
<sound model='ich9'/>
<channel type='dbus'>
  <source channel='com.redhat.spice.0'/>
  <target type='virtio' name='com.redhat.spice.0'/>
</channel>
```

- The VNC display can stay. The clipboard of Unraid's own console stops working;
  its picture and keyboard stay.
- Saving in the form view undoes parts of this, so make later changes in the XML
  view too.

**3. Make a folder**, `/mnt/user/appdata/selkies-myvm`, with this `Dockerfile`:

```dockerfile
FROM debian:trixie-slim
ARG SELKIES_VERSION
ADD https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/selkies-${SELKIES_VERSION}-amd64.deb /tmp/
ADD https://github.com/selkies-project/selkies/releases/download/${SELKIES_VERSION}/SHA256SUMS /tmp/
RUN cd /tmp && sha256sum --check --ignore-missing SHA256SUMS \
 && apt-get update \
 && apt-get install -y --no-install-recommends /tmp/selkies-*.deb xkb-data \
 && rm -rf /var/lib/apt/lists/* /tmp/selkies-*.deb /tmp/SHA256SUMS
COPY console.sh /
CMD ["bash", "/console.sh"]
```

In the same folder, make a password:

```bash
(umask 077; tr -dc A-Za-z0-9 < /dev/urandom | head -c 40 > password)
```

**4. Add `console.sh`** beside them. The bus is named after a number that changes
each time the machine starts, and the first 20 characters of the machine's name.
This looks it up again after every start:

```bash
while sleep 2; do
  bus=$(ls /run/libvirt/qemu/dbus | grep -x "[0-9]*-${VM:0:20}-dbus.sock") &&
    selkies qemu --runtime-dir /run/selkies-vm --dbus-addr "unix:path=/run/libvirt/qemu/dbus/$bus"
done
```

**5. Build and start it**, in that folder, with the
[version of Selkies](https://github.com/selkies-project/selkies/releases) in place
of `VERSION`, and the full name of the machine as `VM`:

```bash
docker build -t selkies-vm --build-arg SELKIES_VERSION=VERSION .
docker run -d --name selkies-myvm --restart unless-stopped \
  --cap-drop ALL --security-opt no-new-privileges -p 8443:8443 \
  -v /run/libvirt/qemu/dbus:/run/libvirt/qemu/dbus:ro \
  -v "$PWD/password":/run/secrets/password:ro \
  -v "$PWD/state":/root/.local/state/selkies \
  -e VM=myvm -e SELKIES_PUBLIC=true -e SELKIES_HTTPS_PORT=8443 \
  -e SELKIES_BASIC_AUTH_USER=admin \
  -e SELKIES_BASIC_AUTH_PASSWORD_FILE=/run/secrets/password \
  selkies-vm
```

Start the machine. While it runs, the console is at `https://UNRAID:8443`, for the
user `admin` with the password in the file. An open page waits while the machine is
off, and returns by itself. It has no reset or power button here; use Unraid's
**VMs** tab. For another machine, repeat steps 1 and 2, make a folder with a password of
its own, and there run the same image with another container name, another `VM`,
and another port, such as `-p 8444:8443`.

## Good to know

- **Restarts:** when the guest restarts itself, the connection stays and the
  page shows the shutdown, the firmware, and the boot. When the host stops and
  starts the machine, the page waits and returns by itself.
- **New devices:** what the page offers (sound, uploads, the webcam) is what the
  machine had when Selkies first connected. After adding devices to it, first
  stop and start the machine from the host, since a restart from inside the guest
  keeps the old QEMU. Then restart Selkies once:
  `systemctl restart selkies-vm@100`, or `docker compose restart selkies`. On Unraid,
  Selkies restarts by itself with the machine.
- **Encoding on a GPU on Unraid:** for an Intel GPU of the 11th generation or newer,
  add `intel-media-va-driver` and `libva-drm2` behind `xkb-data` in the `Dockerfile`,
  and `--device /dev/dri/renderD128` to the `docker run`. Older ones need
  [another driver](native.md#packages), which is in Debian's `non-free`. Build the
  image again, remove the container with `docker rm -f selkies-myvm`, and run it again.
  With more than one GPU the number can be another; `ls -l /dev/dri/by-path` tells them
  apart.
  `docker logs selkies-myvm` says `Encoder: VAAPI` once a page is open.
- **Webcam on TrueNAS:** add this to the machine's arguments, stop and start the
  machine, and then restart Selkies once:

  ```text
  -chardev dbus,id=selkies_cam,name=org.qemu.usbredir.webcam -device usb-redir,chardev=selkies_cam,bus=selkies_usb.0
  ```

- **Microphone:** add `--microphone` to the `selkies qemu` command. On Proxmox it is
  in `selkies-vm@.service`; then run `systemctl daemon-reload` and
  `systemctl restart selkies-vm@100`. On TrueNAS it is in `compose.yaml`; then run
  `docker compose up -d`. On Unraid it is in `console.sh`; then build the image again,
  remove the container with `docker rm -f selkies-myvm`, and run it again. The
  microphone is turned on in the page's side menu.
- **A microphone that crackles:** this depends on the host, and not every one has it.
  QEMU's sound timer is due every 10 ms and takes at most 11 ms of sound each
  time, so where it comes late, as it can on a host that is a virtual machine
  itself, some of the sound is lost after the first seconds. There, have it run
  twice as often: in the machine's arguments, change `-audiodev dbus,id=selkies_snd`
  to `-audiodev dbus,id=selkies_snd,timer-period=5000`, and stop and start the
  machine.
- **First start:** `--reconnect` alone does not cover a machine that is still off
  when Selkies starts; `--wait` does.
- **No clipboard in Windows:** its SPICE agent ends while nobody answers it on
  the host, and its service gives up after ten tries, about half a minute. So
  have Selkies run before Windows starts. `Restart-Service spice-agent`, in a
  PowerShell of an administrator, brings the agent back.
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
guest, and on Proxmox `qm set 100 --agent 1`, which takes effect when the machine
is next stopped and started), and Selkies only tells it whether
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
ExecStart=/usr/bin/python3 -I /usr/local/lib/guest-size.py /run/selkies-size-%i/fifo %i demo 1920x1200 selkies-vm-%i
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
			tls_trust_pool file /etc/caddy/selkies.pem
			tls_server_name localhost
		}
	}
}
```

`selkies.pem` is the certificate Selkies made for itself, which is issued for
`localhost` and lasts ten years. Caddy gives the login to nobody else with it,
whoever answers at `HOST`. Each machine has its own. On Proxmox it is
`/var/lib/selkies-vm/100/tls.pem`, on Unraid it is `state/selkies.pem` in the
machine's folder, and on TrueNAS this copies it out:

```bash
docker compose cp selkies:/home/selkies-vm/.local/state/selkies/selkies.pem .
```

`selkies-auth` holds the login in Base64, without a line end, made from the file
with the machine's password:

```bash
printf 'admin:%s' "$(cat PASSWORD-FILE)" | base64 -w0 > selkies-auth
```

`tls_trust_pool` needs Caddy 2.8 or later.

Selkies refuses a connection whose origin is not the name it was asked for, and
the `Host` line gives it that name. Without oauth2-proxy, leave out
`forward_auth` and the `Authorization` line, and the page asks for Selkies' own
login. Whoever reaches `HOST:8443` directly is asked for it either way.

## The short way on Proxmox

To try it on Proxmox without the relay and the services, do steps 1 and 2 and
run Selkies as root on QEMU's own socket:

```bash
selkies qemu --qmp /run/qemu-server/100-selkies.qmp --wait --reconnect \
  --public --https-port 8443 --basic-auth-user=admin --basic-auth-password=mypasswd
```

Selkies then controls all of that QEMU and is root on the host, so keep this to a
trial on a network you trust.
