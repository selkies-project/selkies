---
title: Development and Contributions
description: Build Selkies locally, customize a container, follow the style guides, and run the tests.
---

**Go to [Knowledge Base](#knowledge-base) for information on customization.**

**We are in need of maintainers and community contributors. Please consider stepping up, as we can never have too much help!**

This project was meant to be built upon community contributions from people without any prior media networking experience.

The server is built in Rust, with the performance-critical media paths isolated in small, self-contained libraries it links (`pixelflux` and `pcmflux`). This keeps the orchestration code approachable even without prior experience in multimedia application development, making this project a perfect starting point for anyone who wants to get started.

Please return your developments with a [Pull Request](https://github.com/selkies-project/selkies/pulls) if you made modifications to the code or added new features, especially if you use this project commercially (as per MPL-2.0 license obligations). We will be happy to help or consult if you are stuck.

**NOTE: this project is licensed under the [Mozilla Public License, version 2.0](https://www.mozilla.org/en-US/MPL/2.0/FAQ/), which obliges to share modified code files licensed by MPL-2.0 when distributed externally, but does not apply for any larger work outside this project, which might be open-source or proprietary under any license of choice. Externally originated components outside this project may contain works licensed over more restrictive copyleft/proprietary licenses, as well as other terms of intellectual property, including but not limited to patents, which users or developers are obliged to adhere to.**

Our license prevents proprietary entities from engulfing our code without providing anything back, unlike the Apache License, but does not impede any larger proprietary work embedding our code, unlike the GNU GPL/LGPL/AGPL. Either way, we strongly encourage proprietary entities to provide back your developments in terms of pull requests directly into our code repository.

As the relatively permissive license compared to similar projects is for the benefit of the community, non-profit or profit, please do not take advantage of it. If improvements are not merged into this code repository, it will ultimately lead to the project becoming unsustainable. We need your help to continue maintaining performance and quality, as well as staying competent compared to proprietary applications. We want commercial research and development to thrive together with Selkies.

## Contributions

Please join our [Discord](https://discord.gg/wDNGDeSW5F) server, then start out with the [Issues](https://github.com/selkies-project/selkies/issues) to see if new enhancements that you can make or things that you want solved have been already raised.

**No programming experience:** You can still be a tester or a community helper/moderator at [Discord](https://discord.gg/wDNGDeSW5F)! Do you see anything that feels uncomfortable compared to other projects? Raise an issue and suggest various improvements including to the documentation. Have you used OBS, FFmpeg, or any other live streaming/video editing software before? You can suggest optimized parameters for the video encoders from your experiences. You can experiment with various encoder and streaming parameters, which are exposed in a very accessible way in [`settings/table.rs`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/settings/table.rs) (the command-line and environment settings listed in the [Settings Reference](settings.md)) and applied in [`display/capture.rs`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/display/capture.rs), improving streaming performance.

**Some Rust or HTML/JavaScript frontend experience:** Our codebase and web interface always has room for improvement. Consider helping out on various issues or cleaning up the code otherwise.

**Linux X11/Wayland/Container/Conda experience:** Please report issues with the capture interface and provide improvements for our reference containers, the bundle, and the wheels, native packages, and AppImage every release repackages from it ([`infra/bundle`](https://github.com/selkies-project/selkies/tree/main/infra/bundle)). A protocol and interface can never be great without a great environment it runs in. If you want to bring the server to macOS, or to help with the one for [Windows](windows.md), check our issues!

**C/Rust experience:** Selkies delegates its media encoding to the [`pixelflux`](https://github.com/selkies-project/selkies/tree/main/crates/pixelflux) (screen capture and video encoding) and [`pcmflux`](https://github.com/selkies-project/selkies/tree/main/crates/pcmflux) (audio capture and Opus encoding) Rust libraries, whose crate APIs are published in the [pixelflux](/rustdoc/pixelflux/index.html) and [pcmflux](/rustdoc/pcmflux/index.html) references, and builds its opt-in WebRTC transport over the `rtc-*` crates of [webrtc-rs](https://github.com/webrtc-rs/rtc). We need you to fix bugs and implement new capabilities in these components or any other upstream dependencies. This will not only benefit Selkies but also help the broader communities around those projects.

**Any type of multimedia networking experience:** While relevant experience is not necessary to contribute, we still feel great to have you as our companions. Please consider stepping up as a maintainer in addition to contributing! Development for commercial purposes are always fine as well as (our weak copyleft) license terms are complied with. Shape Selkies so that it fits your project as a first-class citizen, while keeping it accessible to many other people.

**WebSocket/WebRTC developers or Chromium/Firefox/Safari multimedia contributors:** We always need you, but you are generally very busy people. Even so, you can always provide directions on topics, ideas, specifications, or technologies that we have missed, so that other people including us can implement them. In many occasions, a single paragraph from experts are equal to hundreds of hours of work.

**Funding to improve this project:** If you want new features or improvements but if you are not a developer or lack enough time, please consider offering bounties by contacting us. If you want new features that require upstream work in our dependencies (such as `pixelflux`, `pcmflux`, or the `rtc-*` crates), we may need to fund developers capable of implementing them so they can be brought into Selkies as well. Such issues are tagged as requiring upstream development. Even for features or improvements that are ready to be implemented, crowdfunding bounties motivate developers to solve them faster.

Regardless of your experience level, there is always something that you could help. Our code structure enables you to focus on parts of the code that you know best without necessarily understanding the rest.

When contributing, please follow the overall style of the code, and the names of all variables, classes, or functions should be unambiguous and as less generic/confusing as possible.

## Influenced Projects

Currently in collaboration and received influences from: <https://github.com/Xpra-org/xpra>, <https://github.com/m1k1o/neko>

Provided heavy influences to other projects: <https://github.com/nestriness/nestri>, <https://github.com/Steam-Headless/docker-steam-headless>, <https://github.com/ai-dock>

## Contributors

Contact information for contributors currently available for paid consulting tasks is available by request in [Discord](https://discord.gg/wDNGDeSW5F).

### Maintainers

These people make structural decisions for this project and press the `Merge Pull Request` button.

[Seungmin Kim](https://github.com/ehfd): Co-Owner, Head Maintainer (Apr 2022 -), Academia Representative (Yonsei University College of Medicine, San Diego Supercomputer Center)

[Ryan Kuba](https://github.com/thelamer): Co-Owner, Head Maintainer (Jun 2025 -), [LinuxServer.io](https://www.linuxserver.io) Representative.

[Dan Isla](https://github.com/danisla): Project Founder, Co-Owner, Industry Representative (ex-Google, ex-NASA, ex-itopia)

### Code Contributors

[PMohanJ](https://github.com/PMohanJ): Contributed new features for the X11 input protocol as well as providing various fixes for the project overall and providing various means of analysis, **currently available for paid consulting tasks in tandem with senior maintainers**

[Sam Williams](https://github.com/ayunami2000): Provided various fixes for the WebRTC HTML5 web interface, as well as providing various means of analysis, **currently available for paid consulting tasks in tandem with senior maintainers**

[Kristian Ollikainen](https://github.com/DatCaptainHorse): Professional WebRTC and JavaScript frontend engineer, contributed various insights to the WebRTC and web components

### Past Maintainers

[Jan Van Bruggen](https://github.com/kili-ilo): Project Co-Founder, ex-Google, ex-NASA, ex-itopia, current Verily

[Carlos Ruiz](https://github.com/cruizba): [OpenVidu](https://openvidu.io) Team, provided various proposals for fixing the X11 input protocol

[Reisbel Machado](https://github.com/reisbel): itopia

# Knowledge Base

This section is a knowledge base for code contributions and development.

## Communities

- Selkies Discord: <https://discord.gg/wDNGDeSW5F>

- Selkies Matrix Space (Connect with United States HPC Academics, needs Matrix Account from <https://app.element.io>): <https://matrix.to/#/#ue4research:matrix.nrp-nautilus.io>

- Real-Time Streaming Discord (General WebRTC Advice): <https://discord.gg/KFS32mYXPr>


## Resources

- **Our [Documentation](README.md) and [Issues](https://github.com/selkies-project/selkies/issues)/[Pull Requests](https://github.com/selkies-project/selkies/pulls)** (including closed Issues/Pull Requests) and <https://github.com/m1k1o/neko/issues/371>

- Projects behind the current media stack, including the native crates in this workspace: the `rtc-*` crates of [webrtc-rs](https://github.com/webrtc-rs/rtc) (the sans-IO crates the WebRTC stack is built over, `rtc-dtls`, `rtc-ice`, `rtc-sctp`, `rtc-srtp`, and `rtc-turn` vendored under `crates/selkies-rtc/vendor`), [`pixelflux`](https://github.com/selkies-project/selkies/tree/main/crates/pixelflux) (screen capture and video encoding), and [`pcmflux`](https://github.com/selkies-project/selkies/tree/main/crates/pcmflux) (audio capture and Opus encoding)

- The Rust references those two generate: [pixelflux](/rustdoc/pixelflux/index.html) and [pcmflux](/rustdoc/pcmflux/index.html)

- WebRTC for the Curious: <https://webrtcforthecurious.com>

- WebRTC Official Google Groups: <https://groups.google.com/g/discuss-webrtc>

- Mozilla MDN: <https://developer.mozilla.org/en-US/docs/Web/API/WebRTC_API>

- WebRTC Hacks: <https://webrtchacks.com>

## Local Builds

[`docker-compose.yml`](https://github.com/selkies-project/selkies/tree/main/docker-compose.yml) builds and runs everything this repository produces, with Compose V2:

```bash
docker compose build dist                    # the wheel, web client included
docker compose build base desktop            # the session, then the desktop on top of it
docker compose up desktop                    # the Desktop Container on http://localhost:8080
docker compose --profile gpu up desktop-gpu  # the same container with a GPU attached
```

Each service names the `Dockerfile` that builds it, and those files are also the reference build procedure for a host without Docker®: the commands run in a shell as they stand.

The base image compiles nothing of its own: it installs the glibc bundle of this tree for its architecture. Built as above, it builds that bundle in a stage of its own, inside the toolchain image main last published for the architecture (`ghcr.io/selkies-project/selkies/bundle-toolchain:glibc-<arch>`), so only the server, the shell, and the interposers compile, and a tree that changed what the toolchain is built from builds those parts too. A bundle already built with [`infra/bundle/build.sh`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/build.sh) is taken instead of building one, which is what CI does:

```bash
infra/bundle/build.sh out glibc                                       # the bundle, into out/
docker build -f addons/base/Dockerfile --build-context bundle=out --build-arg BUNDLE=bundle .   # the base image, from it
```

`build.sh` runs in the toolchain image [`infra/bundle/toolchain.sh`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/toolchain.sh) names for the files it is built from: the one on this machine, else the one main published, else one it builds from [`infra/bundle/Dockerfile`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/Dockerfile), whose stages Docker's layer cache rebuilds only where their files changed. It keeps its build directory under `build/bundle`, so a rebuild of the bundle compiles only what changed in the server.

The images take the distribution's packages as its repositories serve them on the day of the build, and install the glibc bundle of the same commit, whose X server, codecs, and NVIDIA's EGL platform library are built from releases pinned by tag and checksum under [`infra/bundle`](https://github.com/selkies-project/selkies/tree/main/infra/bundle), in builder images [`infra/bundle/Dockerfile`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/Dockerfile) pins by digest. The run that builds each release records, per flavor and architecture, the digests of the images and of the distribution image they started from and the list of packages each holds as an artifact of that run, which GitHub deletes 90 days after the run (see [Core Components](components/index.md#core-components)). Rebuilding an older commit bit for bit would need those repositories as they were that day, which is a downstream qualification build's job: pin the published image by digest, or build against a retained package mirror; the upstream images promise the manifest, not the rebuild.

`desktop` bind-mounts the checkout at `/opt/selkies-src` and sets `SELKIES_DEV_SOURCE` to it, so the server runs from the tree and a change to it takes effect on a restart rather than a rebuild. `SELKIES_DEV_SOURCE` works on any image, including a published one:

```bash
docker run --rm -it --shm-size=2g -p 8080:8080 \
  -v "$PWD:/opt/selkies-src" -e SELKIES_DEV_SOURCE=/opt/selkies-src \
  ghcr.io/selkies-project/selkies/desktop:main-ubuntu26.04
```

The web client is a build product and a fresh checkout has none: `scripts/ci/build-web.sh` builds it into the tree's `dist/web` with npm and, for the Rust interface's WebAssembly module, cargo (`scripts/ci/build-wasm.sh` adds the target `wasm32-unknown-unknown` to a rustup toolchain by itself), which a server built afterwards compiles in, and where `dist/web` exists the container serves it from there, so a rebuilt client takes effect on a reload. The base image, the streaming mode, the port, and the TURN credentials come from the environment (`DISTRIB_IMAGE`, `DISTRIB_RELEASE`, `SELKIES_MODE`, `SELKIES_PORT`, `SELKIES_TURN_*`); a `.env` file next to the Compose file is the usual place for them. The images build with BuildKit (`RUN --mount`); the legacy builder cannot build them. The base image builds the server from this checkout.

## Documentation

The pages under [`docs/`](https://github.com/selkies-project/selkies/tree/main/docs) are plain Markdown and are what <https://docs.selkies.io> publishes. Editing one through GitHub's web editor is enough to change the site: either the pencil icon in the repository, or the **Edit on GitHub** button beside every page, opens the file it was built from.

A page begins with front matter naming it:

```yaml
---
title: Getting Started
description: One sentence, shown under the title and in search results.
---
```

[`docs/meta.json`](https://github.com/selkies-project/selkies/tree/main/docs/meta.json) lists the pages in sidebar order, and a new page has to be added to it to appear there.

Links between pages are written the way GitHub resolves them (`start.md`, or `components/index.md#encoders`) and are rewritten to site URLs during the build. Images live in `docs/assets` and are referenced relative to the file.

### Logo Assets

Every image in the repository is the Selkies logo, and all of them are generated from two hand-authored sources: `docs/assets/logo/selkies.svg` (the mark) and `wordmark.svg` (the lettering). Everything else is composed from those — the two lockups that set the mark beside or above the wordmark, the favicons, the PWA and touch icons, the dashboards' copies of the mark, and the PNG lockups. Edit a source and regenerate; do not edit the outputs:

```bash
cargo xtask logo-assets           # rewrite every generated image
cargo xtask logo-assets --check   # report which ones are stale
```

It needs `rsvg-convert` (librsvg). Only layout lives in the task ([`crates/xtask`](https://github.com/selkies-project/selkies/tree/main/crates/xtask)): the canvas each lockup uses and the transform it places the mark and the wordmark at, so the mark can never end up embedded twice with two different gradients. The app icons are composed the same way — the mark on an opaque white disc, so a launcher that masks icons to a circle crops nothing.

Previewing the site needs nothing but [Node.js](https://nodejs.org):

```bash
cd website
npm install
npm run dev          # http://localhost:3000
```

`npm run build` writes the site to `website/out`, and `npm run check-links` fails on any link or anchor in that output that does not resolve.

The published site carries every version: `npm run build:versions`, which is what the `Docs` workflow uploads, builds one copy per release tag from the first that shipped the site and one for `main`. The newest release is built as `latest`, which its own version segment and the site root redirect to. The sidebar's version dropdown switches between them. Every version is rendered by the current `website/` over that version's own pages and source, so a fix to the site reaches every version the next time it is published. Each page is written as `<page>/index.html` (Next.js's `trailingSlash`), which GitHub Pages serves at `/page/` and redirects `/page` to.

### Developer Reference

The Developer Reference is generated from the docblocks in the code, never written by hand and never committed. The published site carries it as pages for `main` and the latest release, the server's half and the web client's. Rendered as pages it is nearly all of a version's size, so every other release publishes it as one file attached to its GitHub release instead, `selkies-<version>-reference.tar.gz`, which opens offline (extract it and open `index.html`), and that version's Developer Reference page links the file. `website/scripts/build-reference-archive.ts` builds it, run by the `build-reference.yaml` workflow. The archive holds each half in a form that opens from a file: rustdoc's own pages and search for the server's crates, TypeDoc's HTML theme and search for the web client, and for a release whose server is the Python package, its modules rendered to static pages (`website/scripts/python-reference-html.ts`).

A local `npm run dev` or `npm run build` renders the reference as pages too, to preview a docblock change: `docs/reference` is gitignored and generated fresh by those commands, and `npm run generate:api` regenerates it on its own, which is also how a change is picked up while the dev server is running.

The server's crates, `selkies`, `selkies-rtc`, `pixelflux`, and `pcmflux`, come from their rustdoc docblocks through `cargo doc`, private items included, as rustdoc renders them, with its own search and source view, under `/rustdoc/` beside the pages; `website/scripts/generate-rust-docs.ts` builds them and links them from the reference's index and sidebar. That half needs the Rust toolchain and the native libraries pixelflux and pcmflux build against, the packages [`scripts/ci/server-build-deps.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/server-build-deps.sh) installs; without them a build reuses the reference it generated before, and a first build fails. A release whose server is the Python package under `src/selkies` is rendered with the reference of its Python modules instead, from their docstrings and type hints through [fumadocs-python](https://www.fumadocs.dev/docs/integrations/content/python) (`generate-python-docs.ts`, which bootstraps a private venv in `website/.venv-docs` with `python3`).

The web client core and the dashboard come from their JSDoc blocks and type annotations through [TypeDoc](https://typedoc.org), which reads the TypeScript of `web/selkies-web-core` and `web/selkies-dashboard` natively, one section per addon. That half needs nothing beyond the site's own `npm install`: the addons' third-party types are not installed and render as `any`, and type errors never fail the build. Every function that carries a docblock appears, exported or not — the streaming cores keep their machinery as closures inside one exported function, and the dashboard keeps its handlers inside its components — so the reference covers what the docblocks cover, as it does for the server's crates. `website/scripts/generate-web-docs.ts` lists what is excluded (the translation table and the dashboard's vendored shadcn/ui primitives), and `_`-prefixed members are private and left out.

The comment conventions each language follows are in [`AGENTS.md`](https://github.com/selkies-project/selkies/tree/main/AGENTS.md).

### Settings Reference

[`docs/settings.md`](settings.md) is rendered from the setting table in `crates/selkies/src/settings/table.rs` by `cargo xtask settings-doc` ([`crates/xtask`](https://github.com/selkies-project/selkies/tree/main/crates/xtask)), which reads the table statically and needs no build of the server. Unlike the Developer Reference it is committed, so it reads on GitHub as well: after changing a setting, run `cargo xtask settings-doc` and commit the page with the change. The `settings-doc` pre-commit hook (and the CI lint gate, through it) runs it with `--check` and fails when the page is stale.

### Licensing inventory

The crate, native library, and npm tables of [`docs/licensing.md`](licensing.md) are generated by `cargo xtask licenses` from `cargo metadata` and the addons' lockfiles, and the `Licenses` workflow runs it beside cargo-deny (`deny.toml`) on every pull request. After a change to `Cargo.toml`, `Cargo.lock`, or an addon's `package-lock.json`, run `cargo xtask licenses --write` and commit the page with the change; the gate fails, naming what to add, when a new direct dependency, native binding, or vendored crate is not described in it. The same gate audits pixelflux's own graph, as its wheels build it, with `cargo xtask licenses --crate crates/pixelflux` against the inventory in [its `LICENSES.md`](https://github.com/selkies-project/selkies/blob/main/crates/pixelflux/LICENSES.md), which is written by hand.

## Container Customization

The reference images use the [s6 supervision suite](https://skarnet.org/software/s6/) as their service supervisor and a PID-agnostic entrypoint, and a desktop of your own is built on them by replacing the entrypoint or adding s6 services alone. [Base Container](components/base-image.md) describes how the images start, how they are laid out, how a checkout is run inside them, and the package-layer bracket their rootless build needs; [KDE Plasma Desktops](components/kde-images.md) describes the two desktop repositories built that way and what they share.

## The Native Client

The native client and the interface it shares with the browser are the crates [Unified Pure-Rust UI and Native Client Architecture](architecture/unified-client.md) describes, and [`infra/client/README.md`](https://github.com/selkies-project/selkies/tree/main/infra/client/README.md) says how its programs are built for each system.

## Style Guide

- Shell scripts and Dockerfiles should use POSIX `sh` syntax as much as possible. Despite the shell scripts being run in `bash`, avoid using syntax only available in `bash` (such as `[[ ]]`), `zsh`, or other types of shells, unless absolutely needed. If non-POSIX syntax is used, prefer using `bash` syntax, but only if there are no equivalent POSIX alternatives.

- For Rust, rustfmt and clippy with warnings denied, as the pre-commit hooks run them. For the Python of the test suites, [Ruff](https://github.com/astral-sh/ruff) with Black formatting or [Black](https://github.com/psf/black) formatting are recommended. For JavaScript, HTML, CSS, Markdown, YAML, and other files, [Prettier](https://github.com/prettier/prettier) formatting is recommended. For code that is not already formatted in these formats, use the formatters with your Pull Requests if possible.

- There should be no empty lines with whitespaces, or line endings with whitespaces. Moreover, there should be a line break at the end of each code file unless the specific code file format should not have one. If there is not, it is okay, but include the line break with your Pull Requests if possible.

- Try using [`codespell`](https://github.com/codespell-project/codespell) or any other code spelling checker including the Visual Studio Code [Code Spell Checker](https://marketplace.visualstudio.com/items?itemName=streetsidesoftware.code-spell-checker), that can check spelling errors in the codebase before finalizing your pull request. Note that some fixes may be false positives, so please check the fixes manually (most notable false positives include `/dev/dri/renderD`).

## Code Guide

- **You need to understand the whole codebase fully before contributing developments.** When editing certain parts of the codebase, they are very likely to interact with other components in a very different location, or the same content needs to be edited in multiple different locations. Therefore, Commits or Pull Requests are very likely to corrupt the repository **UNLESS** you use rigorous search capabilities across the whole codebase as often as possible. Check previous commits as a starting point for the files that tend to be edited together.

- Because of this, use the Visual Studio Code (or any other IDE of choice) **Search and Replace** capabilities rigorously (especially with fine-tuning through case-sensitive search and regular expressions). However, the replacement capability, without adequate care, may replace totally unrelated code. Take great care while using this capability, and reviewers must take special attention to detect potentially breaking typos which may arise from Search and Replace.

- **Write or edit code in relevant files and reference them so that the code style is kept consistent.** For instance, many handler methods that start with `on_` are initially unset, then set and referenced in other components or classes during initialization. If you are implementing a new capability on certain methods or handlers that use methods starting with `on_` frequently, you have to create new `on_` methods as well to handle your capability. This assists with keeping the code highly readable, and putting methods or functions in the wrong files will harm the consistency of the code style. **If you are starting to feel that the location you are writing code in does not blend properly into adjacent code, you are probably writing it in the wrong place!**

- For example, assume that we are writing a new component that receives WebRTC Metrics from the web interface and writes them into multiple CSV files in the host ([#141](https://github.com/selkies-project/selkies/pull/141)). Because a data-channel (WebRTC) or WebSocket message carries the metrics, receiving them is handled by the input dispatcher both transports feed, [`input/dispatch.rs`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/input/dispatch.rs). But this does not mean that everything should be implemented in this file. Instead, they should be implemented in the module that owns the session's statistics, [`stats`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/stats), and be started in [`webrtc`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/webrtc), where the transport that carries them starts. This way, relevant code stays in appropriate files and is initialized only when the capabilities are needed.


## Tests

[`tests/`](https://github.com/selkies-project/selkies/tree/main/tests) holds the suites, grouped into tiers by what they need to run. Each one is a standalone program printing a `PASS`/`FAIL` line per check, and `cargo xtask suites` runs them by tier, by an expression over their case names, and by shard:

```bash
cargo xtask suites --tier unit           # the source tree only
cargo xtask suites --tier integration    # a display, PulseAudio, an installed selkies
cargo xtask suites --tier e2e            # the above plus Playwright browsers
cargo xtask suites --match codecs-wr-x11 # or one suite's block
(cd tests && npx playwright test e2e/matrix.spec.ts -g wr-wl)  # or a Playwright suite on its own
```

The `integration` tier drives the server over a raw WebSocket or the kernel gamepad backend; the `e2e` tier drives real browsers over WebSockets, WebTransport, and WebRTC, on X11 and Wayland, which is where the transport and backend parity is actually held to account. The `perf` and `soak` tiers run on request. [`tests/README.md`](https://github.com/selkies-project/selkies/tree/main/tests/README.md) documents the environment variables, the `/dev/uinput` emulator that lets the kernel gamepad path run on a machine without one, and the packaging simulator that exercises `infra/packaging/*.sh` with no container runtime.

The per-frame and per-packet work of a stream has benchmarks on fixed inputs: the WebRTC transport's (packetizing, RTP and RTCP, FlexFEC, SRTP, SDP, STUN) in [`crates/selkies-rtc/benches`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-rtc/benches), a software encode of one frame through the capture pipeline (JPEG stripes, x264 at two motion search ranges, VP9, on scrolling text and full-screen video at 720p) in [`crates/pixelflux/benches`](https://github.com/selkies-project/selkies/tree/main/crates/pixelflux/benches), and the WebSockets send path of one video frame, from the encoder's buffer through the relay and the socket's writer to the WebSocket framing, in [`crates/selkies/benches`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/benches). `cargo bench -p <crate>` times them locally, and CodSpeed counts their instructions on every push to `main` and every pull request, which it reports against `main`.

## Agentic Development

Much of this tree is written and reviewed with coding agents, and the repository is laid out so an agent validates its own work rather than describes it. [`AGENTS.md`](https://github.com/selkies-project/selkies/tree/main/AGENTS.md) (`CLAUDE.md` imports it) is the instruction file every agent reads first: the comment and documentation conventions, the engineering priorities, and the cross-cutting invariants no single module reveals. It is the one file an agent cannot derive from the code, so keep it current as you change what it describes.

The root and both native crate directories carry guides that are written to be read together:

| Workspace guide | What its `AGENTS.md` holds |
| --- | --- |
| [selkies](https://github.com/selkies-project/selkies/tree/main/AGENTS.md) | The priority order a change is judged by (latency first, then resource usage and quality, then overall bandwidth efficiency, with the tolerances between them) and the engineering priorities under it (an unrestricted frame rate, zero-copy, CPU, async code and threads), the parity that has to hold between X11 and Wayland and between WebSockets, WebTransport, and WebRTC, the paired constants that move together (the codec ladder on the server and in the client, the settings and their documentation), the test tiers and the environment they need, and the commit and pull-request conventions |
| [pixelflux](https://github.com/selkies-project/selkies/tree/main/crates/pixelflux/AGENTS.md) | The same priority order, the capture backends and encoder engines, the probes a session is built from and the ladder it falls through, the Rust API Selkies links, the Python module wrapped over it, and what a change to them has to keep, and the GPU tests that need the hardware |
| [pcmflux](https://github.com/selkies-project/selkies/tree/main/crates/pcmflux/AGENTS.md) | The same priority order, the capture and Opus paths, the microphone and recording sockets, and the same conventions on its side |

A native change and its server callers land in the same checkout and commit: the workspace's path dependencies build `crates/pixelflux` and `crates/pcmflux` directly, and the suites drive wheels built from those same directories. No external checkout, Git revision advance, or Cargo `[patch]` is involved. Run the affected native crate's default tests and the server workspace tests together; also run its `--features python` tests and local wheel build whenever the optional bridge or package metadata changes. Root `Cargo.lock` governs workspace builds and `crates/{pixelflux,pcmflux}/Cargo.lock` governs standalone wheels, so dependency and release-version changes update every applicable lockfile.

Give the agent a container to work in rather than your own machine. An agent is at its most useful when it closes its own feedback loop, changing the code, running it, measuring what happened, and trying again, and that loop needs it to start servers and displays, install packages, and break things without stopping to ask. A container lets it do all of that freely while keeping the consequences inside: the processes it leaves running, the files it writes, the displays, audio devices, and ports it opens, and whatever credentials or personal files a host would otherwise expose all stay apart from your host and from the desktop session you watch it from.

An agent works in a sandbox it may break, never in the session it is shown on. The devcontainers under [`.devcontainer`](https://github.com/selkies-project/selkies/tree/main/.devcontainer) are that sandbox ready-made: `postcreate.sh` builds the web client and the server, with the toolchain and libraries [`scripts/ci/server-build-deps.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/server-build-deps.sh) installs, installs the suites' Node packages (`npm ci` in `tests`) and local wheels built from `crates/pixelflux` and `crates/pcmflux`, then the Playwright engines, the OpenH264 plugin Firefox negotiates H.264 with, and the C helpers under `tests/tools`. On any other host the same comes from `scripts/ci/build-web.sh`, `scripts/ci/server-build-deps.sh` on an apt-based one, `cargo build --release`, `npm ci` and `npx playwright install --with-deps chromium firefox webkit` in `tests`, `sh tests/tools/fetch-openh264.sh`, `make -C tests/tools`, and the packages the `suites` job of [`tests.yaml`](https://github.com/selkies-project/selkies/tree/main/.github/workflows/tests.yaml) installs; Miniforge serves a host whose package manager is closed, with the system `libgbm.so` kept for GBM on NVIDIA. [`scripts/ci/test-stack.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/test-stack.sh) then starts what the suites stream from, an `Xvfb` on `E2E_DISPLAY` (`:99` unless set) with the canvas the containers use and a PulseAudio null sink, leaving both alone when they are up already; CI starts its display with the same script. That display is never the one a desktop runs on, because the suites inject input and resize the root window, which is why `E2E_DISPLAY` is never taken from `DISPLAY`. The home is kept apart the same way: the servers take the suites' `HOME` and write every density a suite applies into its `~/.Xresources` and `~/.xsettingsd` (and an XFCE or LXQt session's settings), which a desktop of the same user reads, so beside one the suites run under a `HOME` of their own. The Wayland suites nest their own `labwc`, patched as [`scripts/ci/build-labwc.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/build-labwc.sh) builds it; a stock one makes them skip, and CI counts a skip as a failure (`cargo xtask suites`). GPU paths need the hardware: pixelflux's `cargo test gpu_ -- --ignored --nocapture --test-threads=1` on a machine with the NVIDIA driver, and a render node for its dmabuf checks. A change to pixelflux or pcmflux is linked by the next `cargo build --release`, and the suites that drive its Python bridge install a wheel built from that same crate directory (`python3 -m pip wheel --no-deps crates/pixelflux` or `crates/pcmflux`); the suites then drive it over both transports on X11 and Wayland.

The loop an agent runs is the one CI runs, from the cheap end: `pre-commit run --all-files` for the lint gate, `cargo xtask suites --tier unit` and `cargo test --workspace` on every change (with [`scripts/ci/test-vendored.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/test-vendored.sh) for a change under `crates/selkies-rtc/vendor`, whose crates are workspaces of their own), then the `integration` tier and the `e2e` blocks the change touches (`(cd tests && npx playwright test e2e/matrix.spec.ts -g wr-wl)` and its siblings, each runnable on its own), and a measurement wherever a claim is a number, since the suites hold behavior and the numbers are what the priority order in `AGENTS.md` is decided on: a latency, a frame rate, a bitrate, before and after. A parity change runs on both sides it claims to unify, X11 and Wayland, WebSockets, WebTransport, and WebRTC, the dashboard's three layouts. A failure the agent cannot reproduce is narrowed until it is fixed or precisely described, never waved through, and a pre-existing defect it finds is in scope.

What an agent hands back is what a reviewer can check: one commit per concern under a one-line `type: Sentence` subject, the contributor's own identity on it, no generated bundles or build artifacts, the translations updated with every user-facing string, docblocks describing the tree as it now is rather than the change, and the suites and measurements it ran named in the pull request.

## Continuous Integration

Every workflow lives under [`.github/workflows`](https://github.com/selkies-project/selkies/tree/main/.github/workflows):

- `ci.yaml` orchestrates pushes to `main` and every pull request. It lints (Ruff, codespell, actionlint, rustfmt and clippy over the workspace, ESLint over the dashboard, the web core, the touch gamepad, and the site's scripts, and TypeScript over the dashboard, the web core, and the site), byte-compiles the wheel's Python, its Jupyter entry point, on Python 3.9 through 3.15, then builds the wheel once for its smoke test and the suites. Its `toolchain` job publishes, from a push to `main` alone, each target's bundle toolchain image that no earlier run published: the build image of `infra/bundle/Dockerfile`, holding everything a bundle carries that this tree does not compile, named for the files it is built from (`infra/bundle/toolchain.sh`), so a bundle build pulls it and compiles the server, the shell, and the interposers alone, and a pull request whose changes name an unpublished one builds its own. On a push to `main` that passes its suites it publishes what the run built, the bundles, the wheels, the single-file executables, the native packages, and the AppImages with their `SHA256SUMS`, as a pre-release tagged with the commit's short hash, never marked as the latest release.
- `bundle.yaml` is one target's pipeline, for a C library and an architecture: [`infra/bundle/build.sh`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/build.sh) builds its bundle, `selkies-<version>-<arch>-linux-<gnu|musl>.tar.gz`, by running `build-in-image.sh` in the target's toolchain image, the builder image whose C library is the bundle's floor (manylinux2014, glibc 2.17, for glibc on x86_64; manylinux_2_28 on aarch64; musllinux_1_2 for musl; [`infra/bundle/toolchain.sh`](https://github.com/selkies-project/selkies/tree/main/infra/bundle/toolchain.sh) `platform` reads it from where the Dockerfile pins it), with everything this tree does not compile built into it: the tools `deps.sh` installs, the Rust toolchain, pixelflux's pinned and patched codecs (`codecs.sh`), the X servers and their static dependencies, libglvnd on glibc (`xservers.sh`), the CUPS scheduler (`cups.sh`), libxkbcommon, PipeWire's headers, dbus-daemon (`dbus.sh`), the ALSA PulseAudio plugin (`alsa-pulse.sh`), and on glibc NVIDIA's X11 EGL platform. It builds the server and the desktop shell from this tree with the web client [`scripts/ci/build-web.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/build-web.sh) builds once, and the interposers, carries PulseAudio and dbus-daemon, each built from its pinned release, with every library they link that is not the C library's or the graphics stack's, and starts a session from it on bare containers where none of it is installed: a current Debian and the oldest glibc of its platform, CentOS 7 on x86_64 and AlmaLinux 8 on aarch64, or Alpine for musl. The same build repackages the bundle as the wheel of its platform (`cargo xtask wheel`, [`crates/xtask/src/wheel.rs`](https://github.com/selkies-project/selkies/tree/main/crates/xtask/src/wheel.rs)): the bundle's `bin/` as the wheel's scripts and the rest as its data, which pip installs under the same prefix, beside the Jupyter entry point. It also makes the bundle one executable file (`cargo xtask executable`, [`crates/xtask/src/executable.rs`](https://github.com/selkies-project/selkies/tree/main/crates/xtask/src/executable.rs)): the server without its run path, then the bundle as an archive, which it unpacks and whose own server it then becomes ([`crates/selkies/src/commands/carried.rs`](https://github.com/selkies-project/selkies/tree/main/crates/selkies/src/commands/carried.rs)), which `scripts/ci/verify-executable.sh` and `verify-standalone.sh` run on the oldest host. Where its caller asks for packages, the target's native packages and AppImage follow from its bundle in jobs of their own: [`infra/packaging/package.sh`](https://github.com/selkies-project/selkies/tree/main/infra/packaging/package.sh) unpacks the bundle at `/opt/selkies` into a `.deb`, `.rpm`, `.apk`, or `.pkg.tar.zst` inside a container of the distribution whose tool builds the format, with its programs on `/usr/bin` and its interposers where `/usr/$LIB` finds them, depending on the C library and the compiler's runtime alone, so one package of a format serves every distribution that takes it, and each is installed into pristine containers of those distributions by [`scripts/ci/verify-package.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/verify-package.sh), where every program it carries has to resolve what it links and `selkies session` has to bring up the bundle's X server, buses, and sound server and serve its client; the AppImage is the glibc bundle behind AppImage's static runtime ([`infra/appimage/build.sh`](https://github.com/selkies-project/selkies/tree/main/infra/appimage/build.sh), its `AppRun` beside it), checked on a pristine host at the glibc floor, CentOS 7 on x86_64 and AlmaLinux 8 on aarch64, by [`scripts/ci/verify-appimage.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/verify-appimage.sh). Nothing past the bundle is compiled.
- `windows.yaml` builds the server for Windows on a Linux runner with mingw-w64 ([`infra/windows/build.sh`](https://github.com/selkies-project/selkies/tree/main/infra/windows/build.sh)): one program, `selkies-<version>-x86_64.exe`, with the codecs the bundles link and the C++ runtime in it, which fails the build where it would need a library Windows does not have. [`infra/windows/msi.sh`](https://github.com/selkies-project/selkies/tree/main/infra/windows/msi.sh) packs it with the display agent and the licenses into the installer `selkies-<version>-x86_64.msi`. A Windows runner then installs, upgrades, and removes it (`scripts/ci/verify-msi.ps1`). For `ci.yaml`, that runner holds sessions too (`scripts/ci/verify-windows-session.ps1`): an ordinary user, signed in over Remote Desktop, double-clicks the program and then connects to the installed service with the native client, whose picture, clicks, keys on an American and a German keyboard, and copies are checked. It has no camera, so a browser plays one to the page of the service, and another one looks at the camera Windows then has (`scripts/ci/windows-webcam.ts`). Where that one gets no answer, a second page and then a second browser ask again, and the log says what each waited in; what Windows asked of the camera meanwhile is in `camera-source.log`, which `windows_desk listen` writes. The client is the one the newest run that built it left in the Actions cache; the pictures and logs are the run's artifact `windows-session`, and a session that fails fails the check but costs a pre-release no files. `ci.yaml` calls `windows.yaml` a second time for the unit tests of `selkies` and `pixelflux`, apart from the installer, so that a failing test costs a pre-release no files: the same script builds them (`SELKIES_TESTS=1 infra/windows/build.sh <directory>`), and a Windows runner runs them (`scripts/ci/windows-tests.ps1`); a test that needs a GPU, a sound device, or a driver is ignored, and says so where it stands, and one that needs the desktop to itself is ignored where tests run side by side, and run there after the others. Nothing signs them yet; the workflow says where a signing job fits, which changes nothing in the build. `ci.yaml` and `release.yaml` call it beside what they publish: where it fails, a pull request's check fails, and a pre-release or a release goes out without the Windows files and says so in the run's summary.
- `client.yaml`, and `client-macos.yaml` for what takes a Mac, build the native client ([`crates/selkies-client`](https://github.com/selkies-project/selkies/tree/main/crates/selkies-client)), which is experimental, where a change touches something the client is built from ([`scripts/ci/client-changed.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/client-changed.sh)), which on `main` is any change since the last pre-release that carries the client. They lint and test the client's crates on Linux, Windows, and macOS, build the interface's WebAssembly module, and make the programs: the tarball and the AppImage for Linux in the bundle's builder image ([`infra/client/build.sh`](https://github.com/selkies-project/selkies/tree/main/infra/client/build.sh)), the program and the installer for Windows with mingw-w64 (`SELKIES_CLIENT=1 infra/windows/build.sh`, then `infra/windows/msi.sh`), the disk image for macOS ([`infra/client/macos.sh`](https://github.com/selkies-project/selkies/tree/main/infra/client/macos.sh)), the package for Android with the SDK's own tools ([`infra/client/android.sh`](https://github.com/selkies-project/selkies/tree/main/infra/client/android.sh)), and a bundle for the iOS simulator ([`infra/client/ios.sh`](https://github.com/selkies-project/selkies/tree/main/infra/client/ios.sh)). Each is started on a machine without the build's tools, an emulator, or a simulator, where it has to come up and stay, and stays with the run as an artifact named `client-<system>`. The pre-releases and the releases carry those for Linux, Windows, and macOS, and the one for Android once it has a permanent key. [`infra/client/README.md`](https://github.com/selkies-project/selkies/tree/main/infra/client/README.md) says what signing them takes. GitHub may have no Mac for a run: the CI gate lets a Mac's job through that did not run, with a warning in the run's summary, and never one that failed.
- `build-wheel.yaml` builds the web client once and calls `bundle.yaml` once for each target, glibc and musl on x86_64 and aarch64, as four jobs, so each target's wheel and packages follow its own bundle rather than the slowest one; only its last job, which collects the four wheels with the sdist into the artifact its callers name, waits for all four. `ci.yaml` asks it for the packages on a push to `main`, and `release.yaml` for every release. `smoke-wheel.yaml` installs them into clean virtualenvs with nothing else installed, on Python 3.12, on Python 3.9 inside the builder image at its glibc, and on Alpine, and runs the executable, the Jupyter entry point, and a bare `selkies`, whose standalone desktop has to refuse to start with no password set and, given a password file, serve HTTPS behind that login and keep its shell running (`scripts/ci/verify-standalone.sh`).
- `build-pixelflux-pcmflux-wheels.yaml` builds pixelflux and pcmflux from this checkout and puts their wheels into the run's artifacts, so the suites, which drive them through their Python modules beside the server, ride wheels the run holds rather than an index. Each project's planner reads its local `pyproject.toml` and job split; its native libraries build once per platform into an image handed to its wheel jobs as an artifact of the run, and its interpreters are dealt into parallel jobs. Everything that needs pixelflux and pcmflux reads those artifacts, so a run builds them once.
- `images.yaml` publishes the multi-architecture `base`, `desktop`, `coturn`, and `turn-rest` images to ghcr.io. The base image installs the glibc bundle its run built for the architecture and compiles nothing; its build runs the server, resolves every library it links, and checks for the ones pixelflux and pcmflux opens by name, so an image whose payload cannot start is never pushed; no suite here runs inside an image. Each architecture builds on its own native runner and pushes by digest; a merge job assembles the manifest, so no QEMU is involved. `base` and `desktop` are built in the same job, in that order, so the desktop layer names the base it was just given by digest rather than a tag that does not exist yet. A final job prunes the images no tag points at any more, which is what every push leaves behind when it moves the `main-*` tags onto new manifests. Beside each digest, the build job records what the images were built from and hold: the distribution image by digest, read from the provenance the push attached, and each image's package list, read out of the builder's cache; those files stay with the run as its artifacts for 90 days.
- `tests.yaml` runs the suites in [`tests/`](https://github.com/selkies-project/selkies/tree/main/tests) through `cargo xtask suites`, against the server the run's bundle carries, and the server's own `cargo test --workspace` with the vendored `rtc-*` crates' tests beside it (`scripts/ci/test-vendored.sh`). The suite of the devcontainer's wheel selector, the Python the tree ships outside the wheel, runs once more on Python 3.9 and on 3.15, the oldest interpreter `ruff.toml` targets and the newest. `ci.yaml` calls it for the `unit` and `integration` tiers on every push and pull request, and a second time for an end-to-end smoke selection in one job beside them: a browser cell for each transport and backend, and the cells that first caught regressions the integration tier cannot see. It runs the whole browser tier nightly and on demand. A dispatched run takes `tiers`, tier names joined by `or`, and a `suites` case expression (`cargo xtask suites --match`), so a few suites can be re-run on the runner without the two-hour matrix. It uploads the unit and suite results, the server's coverage (`cargo llvm-cov` over the workspace's tests, on pushes and pull requests) and the web client's bundle statistics to Codecov under [`codecov.yml`](https://github.com/selkies-project/selkies/blob/main/codecov.yml), with the organization's `CODECOV_TOKEN`.
- `codspeed.yaml` runs the `selkies-rtc`, `pixelflux`, and `selkies` benchmarks under CodSpeed's simulation instrument (`cargo codspeed`) on pushes to `main`, pull requests, and on request, uploading through OIDC, so a pull request's change in the per-frame cost of the transports and the software encoders is reported against `main`. It builds pixelflux's patched libx264, x265, libvpx, and SVT-AV1 (`infra/packaging/patched-codecs.sh`) and keeps them in the Actions cache.
- `build-reference.yaml` builds the Developer Reference archive of the commit its caller checked out, which `release.yaml` attaches to every release; run from the Actions tab with a release's tag and `attach`, it builds that tag with the current site tooling and attaches the file to the release, adding it to the release's `SHA256SUMS`, which is how a release cut before its reference was a download gets one.
- `release.yaml` is the maintainer entry point described below, and `release-published.yaml`, which it starts once the release is published, applies its `latest` choice to the badge and the images' `latest` tags and its `pypi` choice to the index, and rebuilds this site around the release; `docs.yaml` publishes this site; `devcontainer-feature.yaml` validates and publishes the devcontainer feature.

Ruff's rule selection lives in `ruff.toml`, codespell's exceptions in `.codespellrc`, the dashboard's ESLint rules in its `eslint.config.ts`, the web core's and the touch gamepad's in `web/eslint.config.mts`, and those of the tests and the site's scripts in `eslint.config.mts`, so `ruff check`, `codespell`, and [`scripts/ci/lint-web.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/lint-web.sh) from the repository root reproduce the CI lint exactly.

Shell is linted by `shellcheck`, which actionlint runs over every workflow `run:` block and the `unit` tier runs over every script the tree ships. Which findings it reports at that severity differs between releases, so both jobs install the pinned build with [`scripts/ci/install-shellcheck.sh`](https://github.com/selkies-project/selkies/tree/main/scripts/ci/install-shellcheck.sh); run it with a writable directory (`scripts/ci/install-shellcheck.sh ~/.local/bin`) to lint against the same one locally.

The same three run as a pre-commit hook, which is the easier way to stay ahead of the lint gate:

```bash
pip install pre-commit
pre-commit install          # once per clone
pre-commit run --all-files  # or check the whole tree on demand
```

# Maintainer Documentation

- Release notes live in the repository: `release-notes/<version>.md` is one file for Selkies, pixelflux, and pcmflux, which release together at one version, and the Release workflow publishes the release with it (a pre-release with its final release's), GitHub's generated list of changes following. Each change writes its own line there as it lands (AGENTS.md, *Landing a change*). The notes of the Selkies releases before 2.3.0 also carry those of the pixelflux and pcmflux releases each shipped.
- Releases are cut by running the [Release](https://github.com/selkies-project/selkies/actions/workflows/release.yaml) workflow from the Actions tab, **Run workflow** with **Use workflow from** on `main` and the tag, or by pushing the tag. A run releases the commit it started from: a new tag is created on it once the checks pass, and a tag that already exists has to be on it, so an earlier commit's tag is released by a run started from that tag. GitHub lets a run publish a commit only while its workflow files are those of `main`: where they differ, as for a fix to an older series, everything builds and publishing fails with a 403, and a maintainer publishes the release by hand with the run's files. The tag is a PEP 440 version without the leading `v`, either a release such as `1.2.3` or a pre-release such as `2.0.0rc0`; a pre-release is marked as one on the GitHub release. The tree versions every crate, pixelflux and pcmflux included, `0.0.0`, and a build of `main` makes its wheels at `0.0.0.dev0`; the run stamps the tag into all of them, so Selkies, pixelflux, and pcmflux always release at the same version. The `latest` input decides whether the release is designated as the latest everywhere, the floating `latest` image tags and the "Latest" badge of the published release together: `auto`, the default, designates a release that no published one is newer than, so neither a hotfix of an older series nor a pre-release, `never` holds both back, and `always` designates any version, a pre-release as well. GitHub gives the badge to no release marked as a pre-release, so a designated pre-release is marked as a release. The `pypi` input decides whether the wheel and the sdist go to PyPI once the release is published: `auto`, the default, publishes a release designated as the latest and no pre-release, `never` leaves the index as it is, and `always` publishes a pre-release or a hotfix of an older series as well. The upload is PyPI's trusted publishing, registered on the project for this repository's `release-published.yaml` workflow and its `pypi` environment, so no token lives in the repository; PyPI keeps the first upload of a version, so a version it holds cannot be released there again. As soon as the tag is there, the run has this site rebuilt, so that the release's own pages, which its notes link to, are up before it is. Once every build passes, the run publishes the release on the [Releases](https://github.com/selkies-project/selkies/releases) page with its files and notes, and starts the `release-published.yaml` workflow, which puts the badge and the images' `latest` tags where the run decided, which the first line of the notes carries unseen (leave that line first when you edit them), publishes the wheel and the sdist the release carries to PyPI when the run decided so, and rebuilds this site, which lists the release and points `latest` at the badge. A release a maintainer publishes by hand starts it as well, and it can be run from the Actions tab with a published release's tag. **If the same release is created multiple times because of certain issues, make sure to delete the previous release and the tag before running the [Release](https://github.com/selkies-project/selkies/actions/workflows/release.yaml) GitHub Action Workflow again.**
