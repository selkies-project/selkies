[![Protected by Tracebit Community Edition](https://raw.githubusercontent.com/tracebit-com/tracebit-community-action/main/assets/badges/tracebit-badge.svg)](https://community.tracebit.com/supplychainattacks)

<p align="center">
  <img src="https://raw.githubusercontent.com/selkies-project/selkies/main/docs/assets/logo/horizontal.svg" alt="Selkies" width="308">
</p>

<h1 align="center">Selkies</h1>

<p align="center">Part of <a href="https://www.linuxserver.io"><img src="https://raw.githubusercontent.com/selkies-project/selkies/main/docs/assets/linuxserver.svg" alt="LinuxServer.io" title="LinuxServer.io" width="182" align="middle"></a></p>

[![Build](https://github.com/selkies-project/selkies/actions/workflows/ci.yaml/badge.svg)](https://github.com/selkies-project/selkies/actions/workflows/ci.yaml) [![codecov](https://codecov.io/gh/selkies-project/selkies/graph/badge.svg?token=CI9M8OHPR7)](https://codecov.io/gh/selkies-project/selkies) [![Release](https://img.shields.io/github/v/release/selkies-project/selkies?display_name=tag)](https://github.com/selkies-project/selkies/releases/latest) [![PyPI](https://img.shields.io/pypi/v/selkies)](https://pypi.org/project/selkies/) [![License: MPL 2.0](https://img.shields.io/badge/License-MPL%202.0-brightgreen.svg)](https://opensource.org/licenses/MPL-2.0) [![Docs](https://img.shields.io/badge/docs-docs.selkies.io-blue)](https://docs.selkies.io/) [![Discord](https://img.shields.io/badge/dynamic/json?logo=discord&label=Discord%20Members&query=approximate_member_count&url=https%3A%2F%2Fdiscordapp.com%2Fapi%2Finvites%2FwDNGDeSW5F%3Fwith_counts%3Dtrue)](https://discord.gg/wDNGDeSW5F) [![Ask DeepWiki](https://img.shields.io/badge/Ask-DeepWiki-blue)](https://deepwiki.com/selkies-project/selkies)

**The smoothness of cloud gaming in a web page: your Linux X11 or Wayland desktop in any HTML5 web interface you wish to embed it in, with at least 60 frames per second on Full HD resolution.**

**We are in need of maintainers and community contributors. Please consider stepping up, as we can never have too much help!**

![Selkies streaming Blender, with its sidebar of settings and live statistics](https://raw.githubusercontent.com/selkies-project/selkies/main/docs/assets/screenshot.jpg)

Selkies is an open-source low-latency high-performance Linux-native GPU/CPU-accelerated HTML5 remote desktop streaming platform, for self-hosting, containers, Kubernetes, or Cloud/HPC platforms, [started out first by Google engineers](https://web.archive.org/web/20210310083658/https://cloud.google.com/solutions/gpu-accelerated-streaming-using-webrtc), then open-sourced and developed by academic researchers, [LinuxServer.io](https://www.linuxserver.io), and community contributors. It streams over plain WebSockets by default, with WebTransport (experimental) and WebRTC as opt-in transports.

**AI agents can work at the same desktop as you.** An agent with a model of its own connects over the [Model Context Protocol (MCP)](https://docs.selkies.io/main/usage#agents-over-mcp): it reads the windows as text, clicks, types, and takes screenshots. [Pelorus](https://docs.selkies.io/main/usage#pelorus), the assistant that comes with Selkies, does the same from a chat in the page, with a hosted or a local model of your choice. Models that work from pictures have a [Computer Use API](https://docs.selkies.io/main/usage#computer-use).

While designed for clustered or unprivileged containerized environments, Selkies can also be deployed in desktop computers, and any performance issue that would be problematic in cloud gaming platforms is also considered a bug.

The HTML5 client runs on Chromium, Firefox, and Safari, with two-way clipboard (text and images), low-latency zero-copy video rendering, automatic GPU selection, resilient keyboard, mouse, and gamepad input, and microphone, webcam, and MIDI device forwarding into the session. An experimental [native client](https://docs.selkies.io/main/client) opens the same server in a window of its own on Linux, Windows, and macOS.

## Quick Start

**Linux**, on the machine itself. One command finds the package for your distribution, checks it, installs it, and says how to start:

```bash
curl -fsSL https://docs.selkies.io/install.sh | sh
```

It gives you a desktop of your own at <https://localhost:8080>, for this machine alone until you open it to others. Running it again upgrades. The [packages, the AppImage, and `pip install selkies`](https://docs.selkies.io/native) can be had by hand too.

**Windows** 10 and 11 (experimental), in PowerShell:

```powershell
irm https://docs.selkies.io/install.ps1 | iex
```

It finds the newest installer, checks it, and opens it; follow it from there. The [Windows guide](https://docs.selkies.io/main/windows) has the rest.

**A container**, with nothing to install:

```bash
docker run --name selkies -it -d --rm --shm-size=2g -p 8080:8080 \
    ghcr.io/selkies-project/selkies/desktop:latest-ubuntu26.04
```

Open <https://localhost:8080>, or the machine's address in place of `localhost` from another one, accept the container's self-signed certificate, and log in as `ubuntu` with the password `mypasswd`; `-e PASSWD=` sets another, which it needs before anyone else can reach the session. [Getting Started](https://docs.selkies.io/start) has the commands for Intel, AMD, and NVIDIA GPUs and what each flag is for. `docker stop selkies` ends it and removes what was in it; `-v selkies-home:/home/ubuntu` keeps your files.

The image's path has two segments, `selkies/desktop`. Its tag is `latest` for the newest release, `main` for the newest commit, or a version, and then the distribution inside, `ubuntu26.04` or `debiantrixie`; pin `<version>-<distribution>` for what you build on. The images under `selkies-vdi` are those of the former project and are not maintained. [All the tags](https://docs.selkies.io/main/components#tags) are in the documentation.

**In a window of its own** in place of a browser tab (experimental): the native client opens any of these servers. Its files on the [releases](https://github.com/selkies-project/selkies/releases) page are those that begin with `selkies-client-`, of the newest release that has them or else of the newest pre-release; [its page](https://docs.selkies.io/main/client) has the steps. Those that begin with `selkies-` and a version are the server.

Other ways to run it:

- `pip install selkies` (any Python 3) brings the server, with pixelflux and pcmflux linked in, and its web client, and `selkies session` then runs the desktop the host has installed, bringing up what it lacks for a session (a display and a sound server), which is how [Jupyter, Coder, and Open OnDemand](https://docs.selkies.io/platforms) start it.
- [Native Install](https://docs.selkies.io/native) has the `.deb`, `.rpm`, `.apk`, and Arch packages, and the AppImage and the single file, which install nothing. Each runs a desktop of its own, or streams a display and sound server you already run.
- The [Base Container](https://docs.selkies.io/components/base-image) is the whole session without a desktop, the image to build your own `FROM`, and [`docker-selkies-egl-desktop`](https://github.com/selkies-project/docker-selkies-egl-desktop) and [`docker-selkies-glx-desktop`](https://github.com/selkies-project/docker-selkies-glx-desktop) are KDE Plasma desktops built on it.
- [`selkies qemu`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-qemu/README.md) streams a virtual machine of QEMU with nothing of Selkies in it, and [`--vnc-url`](https://docs.selkies.io/main/usage#another-machines-screen) the screen of a machine that has a VNC server.

**[Read the Documentation](https://docs.selkies.io/) for the rest.** The [Settings Reference](https://docs.selkies.io/settings) lists every current setting. [Licensing](https://docs.selkies.io/licensing) inventories the third-party components of an installation, with their licenses and where the GPL pieces come from.

**[Code signing policy](https://github.com/selkies-project/selkies/blob/main/docs/code-signing.md)**: releases use the SignPath Foundation for code signing, which has accepted the project. Signing is being set up, and no file is signed yet.

Security scanning is provided by Anthropic's [OSS Scanner](https://github.com/anthropics/oss-scanner) and [Snyk](https://snyk.io/?utm_source=open-source&utm_medium=pg-ptr&utm_campaign=ref-2501-osp&utm_content=pg-cta). This project is fuzz-tested by Google's [OSS-Fuzz](https://github.com/google/oss-fuzz). Free code signing is provided by [SignPath.io](https://about.signpath.io), with a certificate by the [SignPath Foundation](https://signpath.org). Automated reviews are provided by <a href="https://macroscope.com"><img alt="Sponsored by Macroscope" src="https://raw.githubusercontent.com/selkies-project/selkies/main/docs/assets/macroscope-sponsored.webp" width="100" align="middle"></a>, [Pullfrog](https://pullfrog.com), and [Qodo](https://www.qodo.ai). Continuous benchmarking is sponsored by <a href="https://codspeed.io/?utm_source=oss-sponsorship&utm_medium=selkies-project"><picture><source media="(prefers-color-scheme: dark)" srcset="https://codspeed.io/codspeed-logo-dark.svg"><source media="(prefers-color-scheme: light)" srcset="https://codspeed.io/codspeed-logo-light.svg"><img alt="CodSpeed logo" src="https://codspeed.io/codspeed-logo-light.svg" width="100" align="middle"></picture></a>. This project is tested with BrowserStack. Static analysis is provided by [SonarQube Cloud](https://www.sonarsource.com/products/sonarcloud/). Coverage and test analytics are provided by [Codecov](https://about.codecov.io). This project is <a href="https://leaflow.net/"><picture><source media="(prefers-color-scheme: dark)" srcset="https://leaflow.net/badges/sponsored-en-dark.svg"><source media="(prefers-color-scheme: light)" srcset="https://leaflow.net/badges/sponsored-en-light.svg"><img alt="Sponsored by Leaflow" src="https://leaflow.net/badges/sponsored-en-light.svg" width="124" align="middle"></picture></a>. Internal resources [Powered by DartNode](https://dartnode.com "Powered by DartNode - Free VPS for Open Source"). A managed VPS for testing and live demonstrations is sponsored by [Simafri](https://www.simafri.com/en/managed-vps/).
