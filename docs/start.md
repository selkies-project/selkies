---
title: Getting Started
description: Run the Selkies desktop container, with or without a GPU, and open it in a browser.
---

## Quick Start

The container carries a desktop, a browser, and an audio stack, so there is nothing to install and nothing to prepare. Selkies streams over plain WebSockets on a **single port (default `8080`)**; WebTransport (`--mode=webtransport`, experimental) and WebRTC (`--mode=webrtc`) are opt-in transports. Open <https://localhost:8080> when it is up, or `https://<its address>:8080` from another machine, and accept the container's self-signed certificate. The experimental [native client](client.md#open-a-desktop) opens the same address in a window of its own.

> **The default login is `ubuntu` / `mypasswd`.** Change it with `-e PASSWD=...` (or `-e SELKIES_BASIC_AUTH_PASSWORD=`), and do that before putting a session anywhere others can reach it; the container's log warns while the placeholder is in use.

Pick the block for the GPU the session should render on, and copy it whole. Not using containers? [Native Install](native.md) has the packages and the AppImage.

### Without a GPU

Everything renders in software, and this is the whole command:

```bash
docker run --name selkies -it -d --rm --shm-size=2g -p 8080:8080 \
    ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

### Intel or AMD

Pass the DRM render node in. `--group-add` covers a host that keeps that node to a group the container's user is not in:

```bash
docker run --name selkies -it -d --rm --shm-size=2g -p 8080:8080 \
    --device /dev/dri --group-add "$(stat -c %g /dev/dri/renderD128)" \
    ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

On Kubernetes, `securityContext.supplementalGroups` does what `--group-add` does: list the render node's group ID on the host (`stat -c %g /dev/dri/renderD128` there).

### NVIDIA

The [NVIDIA Container Toolkit](https://github.com/NVIDIA/nvidia-container-toolkit), v1.20.1 or higher, passes the driver, its Vulkan ICD, the DRM nodes, and the modeset node in, so the runtime flags are all it takes. Hardware OpenGL in the desktop requires NVIDIA driver 495 or newer.

```bash
docker run --name selkies -it -d --rm --shm-size=2g -p 8080:8080 \
    --gpus 1 --runtime nvidia \
    ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

### What the flags are for

`-it -d` runs it in the background under the `--name` `selkies`: `docker logs selkies` shows what it says, and `docker stop selkies` ends it. `--rm` then removes the container, **and with it every file and setting in it**, unless you [keep them](#keep-your-files).

`--shm-size=2g` matters because the browsers inside the desktop crash on Docker®'s 64 MB default, and `-p 8080:8080` is the one port the whole session is served on. The image tag names the distribution inside the image — `ubuntu26.04` or `debiantrixie`, a free choice unrelated to your host — and `main` is the newest commit, `latest` the newest release. Without a distribution, as in `desktop:latest`, it is the Ubuntu image.

The container serves HTTPS by default, on a certificate it makes for itself, so the browser warns once until you trust it or name a real certificate with `-e SELKIES_HTTPS_CERT=` and `-e SELKIES_HTTPS_KEY=`; `-e SELKIES_ENABLE_HTTPS=false` serves plain HTTP where something in front already terminates TLS.

`-e SELKIES_BASIC_AUTH_USER=` and `-e SELKIES_BASIC_AUTH_PASSWORD=` replace the default login, `-e SELKIES_MODE=webrtc` opts into the WebRTC transport, and `-e SELKIES_WAYLAND=true` runs the same desktop on the headless Wayland backend. On a machine with more than one GPU, `-e SELKIES_AUTO_GPU=` picks which one the session renders on. [Desktop Container](components/desktop-image.md) covers each of them, along with the second display, the apps panel, and the embedded TURN server.

### Keep your files

Everything the session keeps is in its home, `/home/ubuntu`. Put that on a volume, and the next container has it again, with the certificate your browser was told to trust:

```bash
docker run --name selkies -it -d --rm --shm-size=2g -p 8080:8080 \
    -v selkies-home:/home/ubuntu \
    ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

`docker volume rm selkies-home` deletes it. What you installed with `apt` is not in the home, and goes with the container.

## Desktop Container

The image above is the [Desktop Container](components/desktop-image.md): Selkies' own desktop shell and window manager on X11 or Wayland, with Firefox, Google Chrome, and the applications a desktop needs, and an embedded TURN server for WebRTC. Its page covers its settings, and [Container Customization](development.md#container-customization) how to build an image of your own on it.

[`docker-selkies-egl-desktop`](https://github.com/selkies-project/docker-selkies-egl-desktop) and [`docker-selkies-glx-desktop`](https://github.com/selkies-project/docker-selkies-glx-desktop) carry KDE Plasma instead, in repositories of their own, on the same [Base Container](components/base-image.md), with hardware acceleration on NVIDIA, AMD, and Intel GPUs: the first reaches the GPU through EGL on the base's own display servers (X11 or Wayland, sharing one GPU between containers), the second runs its own X.Org server on the GPU. [KDE Plasma Desktops](components/kde-images.md) compares them.

## Ports

**With the default WebSocket transport, a single exposed port is all you need.** WebTransport needs the same port number published for UDP as well (`-p 8080:8080/udp`). A TURN server only becomes relevant if you opt into the WebRTC transport (`--mode=webrtc`) inside a Docker® or Kubernetes container without `--network=host` or `hostNetwork: true`, or in other cases where the HTML5 web interface loads but the WebRTC connection fails. In that case, follow the instructions from [WebRTC and Firewall Issues](firewall.md) to make the container or self-hosted standalone instance use an external TURN server. This is required for all self-hosted WebRTC applications, unlike proprietary services which provide a TURN server for you.

## Apptainer

The same images run under [Apptainer](https://apptainer.org) as an ordinary user, which is how a job on a shared GPU node gets a desktop: no daemon, no root, the image pulled straight from the registry. A script that starts the desktop and keeps it for the job's lifetime, with a display number and a port that no other session on the node uses (a job id from the scheduler is a good seed for both):

```bash
#!/bin/bash
N=$((RANDOM % 900 + 100))
PORT=$((RANDOM % 10000 + 20000))
mkdir -p "$HOME/selkies/home" "$HOME/selkies/tmp"
apptainer run --nv --writable-tmpfs --contain --cleanenv \
    --home "$HOME/selkies/home:/home/ubuntu" -B "$HOME/selkies/tmp:/tmp" -B /dev/dri \
    --env "DISPLAY=:$N,SELKIES_PORT=$PORT,PASSWD=mypasswd" \
    docker://ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

Reach it with `ssh -L 8080:<node>:$PORT <login-node>` and open `https://localhost:8080`. What each flag is for, measured rather than assumed:

- **`apptainer run`**, not `apptainer instance start`: a Docker image has no start script, so an instance runs nothing. `run` executes the image's entrypoint, and the script keeps it in the foreground for the job's lifetime.
- **A display number and a private `/tmp` per session.** The container shares the node's network namespace, and an X server's abstract socket lives there: two sessions on one node with the default display `:20` collide, and the second one's X server never comes up. The base's display server honors `DISPLAY`. `-B <dir>:/tmp` with `--contain` gives the session its own runtime directory, sockets, and locks instead of the node's shared `/tmp`.
- **Ports are the node's ports.** There is no port mapping; `SELKIES_PORT` has to be free on the node, and is reached through whichever host can see it.
- **`--writable-tmpfs`**: the image is read-only under Apptainer and the service supervisor writes into its service directories at start. `--home <dir>:/home/ubuntu` keeps the session's settings and downloads across jobs.
- **`--nv`** binds the NVIDIA driver in. Whether it also binds the driver's GBM backend, which is what draws on the GPU behind both backends, depends on the Apptainer: one that does places it next to the driver's libraries, and the session needs nothing more:

  ```bash
  apptainer exec --nv docker://ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04 ls /.singularity.d/libs/nvidia-drm_gbm.so
  ```

  When that file is missing, the X11 backend's framebuffer server stays in software with OpenGL through Zink on the Vulkan driver, and the Wayland backend (`SELKIES_WAYLAND=true`) falls back to X11. Bind the two files the backend consists of from the host, under the names the container looks them up by:

  ```bash
  L=/usr/lib/x86_64-linux-gnu
  apptainer run --nv ... \
      -B "$L/gbm/nvidia-drm_gbm.so:$L/gbm/nvidia-drm_gbm.so" \
      -B "$L/libnvidia-allocator.so.<driver version>:$L/libnvidia-allocator.so.1" ...
  ```

  GLX and EGL then run on the driver's own libraries, through the framebuffer server's DRI3 on X11 and under the Wayland backend alike, and NVENC encodes. The image carries NVIDIA's EGL platform libraries for GBM, Wayland, and X11 itself, so nothing beyond the driver's own files is bound. The same Apptainer binds `/dev/dri` under `--contain` by itself, and the `-B /dev/dri` above is then redundant; an Apptainer that leaves the backend out leaves the DRM nodes out too, and the bind stays. Vulkan presents into windows only with `/dev/nvidia-modeset` in the container, which a node with the NVIDIA Container Toolkit v1.20.1 or higher installed has from boot, created by the toolkit's refresh service; an Apptainer that binds the backend also creates it when it is missing, as the driver's own libraries do.
- **`--nvccli`** (setup through the toolkit's nvidia-container-cli, v1.20.1 or higher) needs `NVIDIA_VISIBLE_DEVICES=all` and `NVIDIA_DRIVER_CAPABILITIES=all` in the host environment, not through `--env`, which is not where Apptainer reads them; an Apptainer that refuses `all` takes the spelled-out `compute,utility,graphics,display,video`. It stages the driver's libraries and device nodes, and whether it stages the GBM backend and the DRM nodes follows the same check as for `--nv`.
- **`--device nvidia.com/gpu=all`** (a CDI device from the toolkit's `nvidia-ctk cdi generate`, v1.20.1 or higher) mounts everything the specification lists, the X11 platform libraries and the modeset node included, but only an Apptainer that runs the specification's hooks makes the driver's libraries resolvable inside the container: without them GLX fails to create a DRI3 screen and the Wayland backend to create an EGL display. Check with `apptainer exec --device nvidia.com/gpu=all <image> ldconfig -p | grep -c nvidia`, which is zero when the hooks did not run.
- **Intel and AMD** need only `-B /dev/dri` and the render node's group, which a job normally has; `--rocm` for AMD.
- Device nodes for the gamepad slots are not made (the container cannot, and the interposer needs none), and the `sudo` fallbacks the entrypoint tries print errors and carry on: the session is unaffected.

The [docker-selkies-egl-desktop](https://github.com/selkies-project/docker-selkies-egl-desktop) image takes exactly the same command with its own image reference. The [docker-selkies-glx-desktop](https://github.com/selkies-project/docker-selkies-glx-desktop) image runs its own X.Org server on the GPU, which needs the host's NVIDIA X modules bound to the paths the server loads them from; its README has the command.

## Without a container

On Linux, one command installs the package for your distribution, writes a password for it, and says how to start:

```bash
curl -fsSL https://docs.selkies.io/install.sh | sh
```

[Native Install](native.md) covers the native packages, the AppImage, and the single file, how to attach Selkies to a display and audio server you already run, and the full session script for a standalone machine. `selkies qemu`, [there as well](native.md#a-virtual-machine), streams a virtual machine.

On Windows 10 and 11 (experimental), one line in PowerShell opens the installer, whose server streams the desktop of the signed-in user:

```powershell
irm https://docs.selkies.io/install.ps1 | iex
```

[Windows streaming](windows.md) has what it asks, and the rest.

## Next

- [Usage](usage.md): the shortcuts, the clipboard, files, printing, sharing a session, and the rest of what the page does.
- [Settings Reference](settings.md): every option of the server, on a container as `-e SELKIES_<NAME>=`.
- [Troubleshooting and FAQs](faq.md), where something does not work.
- [Native client](client.md) (experimental): the same session in a window of its own in place of a browser tab.
