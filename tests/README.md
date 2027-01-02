# Tests

Every suite here is a standalone program. It prints one `PASS`/`FAIL` line per
check, a count at the end, and exits non-zero if anything failed. A suite is
one of four kinds, each run on its own as:

```bash
(cd tests && npx playwright test e2e/codecs.spec.ts --grep "ws-x11$")   # a browser suite
node tests/tools/fit_frame_audit.ts                                      # a Node audit
cargo test -p selkies-suites --test protocol -- --include-ignored        # a Rust suite
python3 tests/soak/test_capture_api.py                                   # a soak suite
```

`cargo xtask suites` runs them by tier, by an expression over their case names,
and by shard, each case in a process group of its own under its budget, and
keeps each case's logs:

```bash
cargo xtask suites --tier unit                     # source tree only
cargo xtask suites --tier "integration or e2e"     # needs a display and browsers
cargo xtask suites --tier image                    # a published image, see Image tier
cargo xtask suites --match gamepad --list          # what would run
cargo xtask suites --tier e2e --shard 2/3 --junit report.xml
```

A case is `<tier>:test_<suite>-<selector>` (`e2e:test_codecs-ws-x11`); `--match`
takes words joined by `and`, `or`, `not` and parentheses, each a part of a case
name. The registry is `crates/xtask/src/suites/table.rs`: every suite, its
tier, its selectors, and its budget. Add a suite there and the driver runs it.
A case passes on a zero exit having made a check; one that skips as a whole
fails the run, since a dependency the runner was meant to provide went
missing, and a check that skips is listed.

The browser suites are Playwright Test specs, `tests/integration/*.spec.ts`,
`tests/e2e/*.spec.ts`, `tests/perf/*.spec.ts` and `tests/image/run.spec.ts`, on
the library in `tests/lib` and the tests package (`npm ci` in `tests/`), each
selector being one of a spec's tests. A spec's servers are started by
`suites-host`, a program of `crates/selkies-suites` the library drives over its
standard streams, so they run in the sandbox the Rust suites' do and leave
their logs the same way. A spec that prints no check fails.

The suites that need only the server, a socket, and the display are Rust test
targets of `crates/selkies-suites`, on the harness that crate's library is.
Every test there is `#[ignore]`d with what it needs, so `cargo test --workspace`
builds them and runs none, and a run that names a target fails, never skips,
where the server or the display is missing. They take `SELKIES_TEST_SERVER`,
`E2E_DISPLAY`, and `E2E_WORKDIR` as the browser suites do, start each server on
a free port under a `HOME` and an `XDG_RUNTIME_DIR` inside `E2E_WORKDIR`, and
leave each server's log there as `<suite>-<label>.log`.

The C code the server ships beside itself, the input and V4L2 interposers and
fake libudev, is tested from `crates/selkies-suites` too: built off the tree
with the C compiler and make, and run under `LD_PRELOAD` as a host process
meets it. Those tests need nothing a server build does not, so they are not
ignored and run with `cargo test --workspace`.

The web client's logic, and the repository's scripts and release checks, are
checked by Node audits, `tests/tools/*_audit.ts`, which import the TypeScript
modules they check and run with their types stripped. Each is a suite of the
unit tier in its own right, listed under the name of the case it holds. An
audit that exits without printing a check fails.

The soak suites are Python, because what they drive is: pixelflux's and
pcmflux's Python bindings. They share `tests/soak/soak_lib.py` and need the
pixelflux and pcmflux wheels the build pins, and nothing else beyond the
standard library.

The server under test is the `selkies` binary: `SELKIES_TEST_SERVER`, else
`target/release/selkies` in the tree (`cargo build --release -p selkies`), else
`selkies` on `PATH`. The browsers come from `npx playwright install chromium
firefox webkit` in `tests/`. Python is needed only by the soak tier and by the
Jupyter suite, whose Jupyter server is Python's (`jupyter-server` and
`jupyter-server-proxy` beside the `python3` on `PATH`).

The authenticated-proxy cells of the matrix, `ws-x11-proxy` and `wr-x11-proxy`, run natively with no
container: the server is forced onto CPU encoding and put behind a reverse proxy the test starts on
loopback only, which terminates TLS and requires Basic auth. The certificate is an ephemeral one `openssl`
makes and the test holds in memory, so there is no auth file, certificate, or `.pem` to set up. A
WebRTC cell sends its signaling through the proxy as WSS; its RTP media still travels over ICE, not the
proxy. They need the ordinary native harness (a built web client and server, a dedicated `E2E_DISPLAY`,
PulseAudio, and the browsers) plus `openssl`, and nothing from `jailoc`. `E2E_ENGINE` picks the
browser as it does for the rest of the matrix. Forced CPU encoding does not show that a host has no GPU,
and these cells cover no other architecture, no real Safari, and no long session.

```bash
node tests/tools/auth_proxy_audit.ts                                  # the proxy fixture, no display
cargo xtask suites --match 'matrix and proxy'                       # both transports
(cd tests && npx playwright test e2e/matrix.spec.ts --grep "ws-x11-proxy$")   # one cell
```

## Tiers

| Tier | Needs |
| --- | --- |
| `unit` | The source tree, `node`, `openssl` for the proxy audit, and `gcc` for `tests/tools`. The example session scripts are parsed with `bash -n` (their Python helpers byte-compiled), and every shell script the tree ships is linted at `shellcheck`'s lowest severity where it is installed. Which findings that severity reports differs between `shellcheck` releases, so CI pins the version rather than taking the runner image's; a distro build may disagree with it in either direction. |
| `integration` | An X display named by `E2E_DISPLAY` or the Wayland backend, PulseAudio, a built `selkies` server, and the `pixelflux`/`pcmflux` wheels. Suites needing an X server of their own start a throwaway `Xvfb` on a free display number instead, and need nothing set. The output-layout suite wants the Xvfb the images ship, XLibre's patched to offer pluggable outputs, which the bundle carries at `libexec/selkies/Xvfb` (the CI job puts the run's bundle's on the path); on a stock one it skips. The Wayland seam suite wants a labwc patched with the control socket and the seam cursor path, which `scripts/ci/build-labwc.sh` builds (the CI job does exactly that); on a stock labwc it skips its held-grab checks. The lone-display suite builds its GDK client (`tools/crtc_probe.c`) against GTK3 and Xrandr through `pkg-config` (`libgtk-3-dev`, `libxrandr-dev`). The gamepad and Unix-socket suites drive Chromium on Playwright Test, from the tests package (`npm ci` in `tests/`). |
| `e2e` | The above plus Playwright browsers (WebKit on Linux also needs GStreamer's `opengl` plugin, `gstreamer1.0-gl`, which `npx playwright install --with-deps webkit` brings; without it WebKit paints every `<video>` through a software fallback sink, so the harness refuses to launch it), the built web client (`scripts/ci/build-web.sh`), `wl-clipboard` for the Wayland clipboard checks, `xterm` for the agents' suites, `wmctrl` for the two-display desktop-window check (skipped with a notice when absent), and both for the windows of several displays (skipped likewise), `tests/tools/fetch-openh264.sh` for the Firefox WebRTC blocks, and a coturn `turnserver` on `PATH` (or named by `E2E_TURNSERVER`) for the TURN relay suite, which skips with the install command when there is none. The pointer-motion suite drives the *installed* Chrome and Firefox on the test display with XTEST, and skips when neither is on `PATH`. The pointer-lock suite's game-view block needs `libsdl2-2.0-0` (skipped without it), and its desktop selectors need `openbox`, `kwin-x11`, and `kwin-wayland` plus `dbus-run-session`, and the `labwc` the Wayland suites already use (each skipped with the missing binary named). The host-portal suite runs a KDE stack on a private bus: `kwin-wayland` (with KWin 6 also `kwin-common`, where Debian and Ubuntu ship its screencast plugin), PipeWire, WirePlumber, `xdg-desktop-portal` and its KDE backend with the Qt Wayland plugins it is built on (`qtwayland5` for Plasma 5, `qt6-wayland` for 6), and `gdbus`; KWin 6 casts the screen only on a render node, which a host without a GPU gets from the `vgem` module (`sudo modprobe vgem`, the node readable and writable by the user), and the suite skips with what is missing named. Its `gnome` blocks run headless `mutter` instead, with the crate's `mutter-portal` program as the portal's backend, and skip the same way. The MIDI suite reads a PipeWire daemon of its own with `pw-link` and `pw-mididump` (`pipewire-bin`), and without them checks only that the switch goes off where nothing can be published. The gaming-mode suite drives the installed Chrome, windowed under `openbox` on a private X server, and skips without either. The text-caret suite builds its GTK client (`tools/gtk_entry_probe.c`) against GTK3 through `pkg-config` (`libgtk-3-dev`), and its X11 tests run the AT-SPI bus launcher (`at-spi2-core`), `dbus-send` and `xdotool`, one of them with a Chromium window as the application. The pen suite's XWayland and X11 blocks read XInput events with `xinput`; the X11 ones skip the strokes on an X server without the images' pen devices. |
| `perf` | A long constrained-link pacer benchmark, whose client is the crate's headless WebRTC client (`webrtc-peer`) behind shaped relays, plus `xterm` and `xdotool` for the screen-damage load generator; and the file-transfer saturation suite behind the crate's `bwrelay`, with `glxgears` (`mesa-utils`) as its screen load. Run on request. |
| `image` | A published desktop image and somewhere to run it (Kubernetes, Docker, or a session already up), installed Chrome, release Firefox, Playwright's WebKit, `xdotool` and `xclip` on the client display, and the in-session helper built static for the image's architecture (`rustup target add x86_64-unknown-linux-musl`). Run on request; see [Image tier](#image-tier). |
| `soak` | The whole `pixelflux`/`pcmflux` API surface, including recording and Wayland, through their Python bindings: Python and both wheels. Run on request. |

## Environment

| Variable | Default | Meaning |
| --- | --- | --- |
| `E2E_DISPLAY` | none; required | X display the server streams from. Deliberately not defaulted and never inherited from `DISPLAY`: the suites inject input and resize the root window, so pointing them at a real session damages it. Provision a throwaway server (`Xvfb :N -screen 0 8192x4096x24 -noreset`) and name it here. |
| `E2E_WORKDIR` | `$TMPDIR/selkies-tests` | Server log, shim recordings, and other scratch. Run through the driver, each case's logs are also copied into `suite-logs/<case>/` under it, which CI uploads. Its `run/` is the `XDG_RUNTIME_DIR` every compositor, observer, and client the suites start is given, so their sockets never land in a desktop session's own. |
| `SELKIES_TEST_SERVER` | `target/release/selkies` in the tree, else `selkies` on `PATH` | The selkies server under test. Each suite process starts it on a free port of its own, so runs do not have to be serialized. |
| `E2E_PAGE_CALL_TIMEOUT` | `60` | Seconds a browser is given to answer a call that carries no deadline of its own (`evaluate`, a close). An engine whose renderer wedges would otherwise hold a suite to the runner's kill; past the bound the call raises and the suite reports who did not answer. 0 turns it off. |
| `E2E_CHROME` | unset | System Chrome/Chromium binary. Unset uses Playwright's bundled Chromium. |
| `E2E_ANGLE` | unset | ANGLE backend (`gl-egl`, `vulkan`) that draws Chromium's WebGL on the host's graphics card. Unset leaves software WebGL alone, which the Rust interface does not use. |
| `E2E_RUST` | unset | Set, a suite that starts the dashboard's sidebar gets the Rust interface in its place (`dist/web`, `scripts/ci/build-web.sh`). |
| `SELKIES_SUITES_HOST` | the debug build in the target directory (`CARGO_TARGET_DIR`, else `target/`), built first where `cargo` is on `PATH` | The `suites-host` program the Playwright suites start their servers through. |
| `E2E_FIREFOX_PROFILE` | `$E2E_WORKDIR/firefox-profile` | Persistent Firefox profile; clipboard permission does not survive a fresh one, and `tests/tools/fetch-openh264.sh` seeds the OpenH264 plugin into it. Firefox negotiates no H.264 without that plugin, and the WebRTC block skips. |
| `E2E_TURN_REST_URI` | unset | TURN REST endpoint. WebRTC runs on host candidates alone without it. |
| `E2E_MUTTER` | `mutter` on `PATH` | Mutter executable the host-portal suite's `gnome` blocks run headless. |
| `E2E_TURNSERVER` | `turnserver` on `PATH` | coturn binary the TURN relay suite starts on loopback (`apt install coturn` provides it). Without one that suite is skipped. |

## Tools

`make -C tests/tools` builds the helpers the suites need:

- **`v4l2probe`** — a libc-only V4L2 capture client (format enumeration,
  MMAP or `read()` streaming, pixel samples) that the webcam suites run under
  the V4L2 interposer or against a kernel device to see what an application
  sees.

- **`uinput_shim.so`** — an emulator for `/dev/uinput`, preloaded into the
  server. It decodes the setup ioctls against the real `<linux/uinput.h>` and
  writes the event stream to a file, so the kernel gamepad backend can be
  driven on a host that has no uinput node, which includes CI.
- **`uinput_abi_truth`** — prints the ioctl encodings, struct sizes, and offsets
  the kernel headers define. The server's gamepad tests
  (`crates/selkies/src/gamepad`, `cargo test`) compare them against its own
  constants.
- **`hide_libs.so`** — a preload that makes `dlopen` fail for the libraries
  `HIDE_LIBS` names (`:`-separated file name prefixes), so a host that has
  them runs the paths of one that does not. The missing-library suite runs the
  probe and both backends' sessions under it.

`make -C tests/tools gamepad` builds the interposer-side inspection tools
(`jsread`, `sdlenum`, `sdlread`, `udevscan`), which need SDL2 and libudev. They
are for looking at what an application sees through the Input Interposer, and
are not part of any tier. `jsread` reads the joydev node directly, `sdlenum`
lists what SDL2 enumerates, `sdlread` opens one of those pads and prints the
button, axis, and hat events SDL2 delivers for it, and `udevscan` shows the
device list `libudev` reports.

The programs of `crates/selkies-suites` (`src/bin`) are the suites' other
helpers, each built with the crate: `wl-observer`, the Wayland client the
Wayland blocks prove input reached the compositor seat with; `motion-scene` and
`wl-motion-scene`, the scene whose every frame spells its own index, with a band
of noise that holds a constant-bitrate stream at its rate; `bwrelay`, the
shaped TCP link of the congestion and transfer suites; `webrtc-peer`, the
headless WebRTC client (webrtc-rs's sans-IO stack) behind shaped UDP relays that
the pacer and recovery suites read every packet of; `mutter-portal`, the
RemoteDesktop and ScreenCast portal backend the host-portal suite's GNOME blocks
hand to Mutter's own API, whose dialog nothing answers headless;
`wl-clipboard-owner`, `wl-popup-client`, `wl-vk-keymap` and `wl-lock-probe`, the
Wayland clients the clipboard, popup, virtual-keyboard and pointer-lock suites
act through; and `session-agent`, a desktop agent that daemonizes for the
session launcher's suite. `tools/sdl_relative_probe.c` is the SDL2 window in
relative mouse mode that stands in for a game, reading locked motion the way one
does (XInput2 raw motion, the Wayland relative pointer) so a warp cannot pass
for a delta. The relays a suite puts in front of a server, a TCP-to-Unix
forwarder and the WebSocket tap that logs what the client's socket worker
sends, are in the suites themselves (`tests/lib/wstap.ts`).

## BrowserStack

`tests/browserstack/smoke.ts` runs the web client on real browsers through
BrowserStack. Edge on Windows, Safari on macOS and Chrome on a Pixel run over
WebSockets, and Edge and Safari over WebRTC. The suite is TypeScript on
WebdriverIO, run by Node's own type stripping, and has its own `package.json`.

Each transport gets a server and an X display of its own on the machine
running the suite. The servers serve HTTPS with a certificate made for the
run, since the client needs a secure context. The browsers reach them
through the BrowserStack Local tunnel, which is limited to those ports.

A case waits for the stream, pressing the client's Play Stream button where
the browser holds autoplay for a gesture. It then clicks the middle of the
page and types a key, or taps it on the phone. A window on the display reads
the button and key back as an application would.

WebRTC runs with the server's default ICE servers and no relay. A case
therefore needs a direct path between the runner and the browser's network,
which no session on BrowserStack's Pixel found, and a WebRTC failure says
whether an ICE path was found.

It needs the account's `BROWSERSTACK_USERNAME` and `BROWSERSTACK_ACCESS_KEY`,
the tunnel binary, `xev` and `xdpyinfo` (`x11-utils`), `openssl`, and what
`scripts/ci/test-stack.sh` starts. `.github/workflows/browserstack.yaml` runs
it daily and on request:

```bash
(cd tests/browserstack && npm ci)
BROWSERSTACK_LOCAL=/path/to/BrowserStackLocal BROWSERSTACK_DISPLAYS=:99,:98 \
  node tests/browserstack/smoke.ts
```

The other variables:

- `SELKIES_TEST_SERVER`: the server.
- `SELKIES_WEB_ROOT`: a web client build to serve instead of the embedded one (`scripts/ci/build-web.sh` writes `dist/web`).
- `BROWSERSTACK_CASES`: a subset of the cases, such as `websockets:edge-windows`.
- `BROWSERSTACK_OUT`: where the report, the screenshots and the server logs go.

## Image tier

The `image` tier runs the maintainer's human-testing checklist (below) against
a published desktop image rather than this tree. `tests/image/run.spec.ts` brings
the image up by tag or digest once per capture backend (`SELKIES_WAYLAND`),
switches the streaming mode the way the dashboard's own switch does
(`POST /api/switch`), and runs every item in every engine: each cell is one
image x transport x backend x engine.

```bash
E2E_DISPLAY=:99 E2E_IMAGE_NAMESPACE=selkies \
E2E_IMAGES="trixie=ghcr.io/selkies-project/selkies/desktop:main-debiantrixie,resolute=ghcr.io/selkies-project/selkies/desktop:main-ubuntu26.04" \
  cargo xtask suites --tier image
E2E_IMAGE_ITEMS=1,4 E2E_IMAGE_ENGINES=chromium E2E_IMAGE_BACKENDS=x11 \
E2E_IMAGES=egl=ghcr.io/selkies-project/selkies-egl-desktop@sha256:... \
  cargo xtask suites --tier image
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `E2E_IMAGES` | none; the suite skips | `label=ref` pairs, comma-separated. A tag is fine: the digest that ran is recorded. |
| `E2E_IMAGE_WHERE` | `kube` | `kube`: a pod in `E2E_IMAGE_NAMESPACE`, reached at its own address from inside the cluster (a node the runner cannot route to is left out and the pod tried elsewhere), or through `kubectl port-forward` with `E2E_IMAGE_REACH=forward` for a runner outside it, where WebRTC needs `SELKIES_TURN_*` in `E2E_IMAGE_ENV` (`E2E_IMAGE_KUBECTL` replaces the `kubectl` command). `docker` or `ssh:HOST`: a container here or on that host (`E2E_IMAGE_DOCKER_GPUS` is passed to `--gpus`). `url:https://HOST:PORT`: a session already running, with `E2E_IMAGE_EXEC` the prefix that runs `bash -c` inside it and `E2E_IMAGE_LOGS` the command printing its log. |
| `E2E_IMAGE_GPU` | `none` | `nvidia` (a GPU with NVENC, AV1-capable preferred), `nvidia-av1` (Ada or newer only), or `amd` (`amd.com/gpu`). The NVIDIA classes pick nodes by `nvidia.com/gpu.product`; `E2E_IMAGE_GPU_PRODUCTS` (comma-separated) replaces the list for a cluster that names its GPUs differently. |
| `E2E_IMAGE_PRIORITY_CLASS` | none | The pods' `priorityClassName`. A preempted pod is brought up again before the next cell. |
| `E2E_IMAGE_CPU` | `4` | Each pod's CPU request, in whole CPUs; the limit is twice it. A node with less free, as a shared GPU's often is, takes a smaller request. |
| `E2E_IMAGE_MEMORY` | `8Gi` | Each pod's memory request and limit. |
| `E2E_IMAGE_TRANSPORTS`, `E2E_IMAGE_BACKENDS`, `E2E_IMAGE_ENGINES`, `E2E_IMAGE_ITEMS` | all | `websockets,webrtc`; `x11,wayland`; `chromium,firefox,webkit`; `1-10`. |
| `E2E_IMAGE_ENV`, `E2E_IMAGE_LABELS`, `E2E_IMAGE_NAME` | none, none, `selkies-imagetest` | Extra container environment and pod labels (`K=V,...`; a value may hold commas, as in `SELKIES_ENCODER=h264enc,vp8enc`), and the pod or container name prefix. |
| `E2E_IMAGE_DRIFT_SECONDS` | `120` | How long item 8 watches the shared view of a still screen for quality drift; tens of minutes for the long check. |
| `E2E_IMAGE_KEEP` | unset | `1` leaves each target running after its run. |
| `E2E_IMAGE_CONSOLE` | unset | `1` keeps each page's console in the run's folder, as `<cell>-console.log`. |
| `SELKIES_IMAGE_SITE` | the static musl build of `crates/selkies-image-site` for the image's `uname -m`, built first where `cargo` is on `PATH` | The in-session helper copied into the image. |

Targets are started with `SELKIES_ENABLE_BASIC_AUTH=false` and no added
capability, as the images' docs run them, each from a fresh pod or container: one of
the same name, a killed run's, is removed first. The client browsers run headed on
`E2E_DISPLAY`, so focus, the X clipboard, and pointer lock are real there:
Chrome's focus emulation is off on every page and the Firefox profile drops the
clipboard testing pref. Inside the session the tier serves a small tester site
on loopback (`tests/image/site`, served by the in-session helper, a static
program of `crates/selkies-image-site` copied in, so no image needs a Python)
and opens it in the session's own Chrome and
Firefox: a known pattern for the decoded-picture checks, a seeded texture for
quality, and testers for the microphone and webcam, gamepads, playback, and
text input, each reporting what it saw back through the target's shell. The
run ends with `$E2E_WORKDIR/image-tier/<run>/table.md` (a row per cell, a
column per item, `passed/checked`), `results.json` with every check and its
detail, the screenshots, and each target's server log.

| Item | Module | Checked |
| --- | --- | --- |
| 1 | `i01_encoders` | Every encoder the dashboard's menu offers, under CBR and CRF, on the decoded picture and the stream description; Turbo and paint-over on a still screen at the sliders' floor (frames after the stop, quality against no paint-over); 4:4:4 on one-pixel chroma; CPU encoding where a GPU encodes. |
| 2 | `i02_media_devices` | The top bar's microphone and webcam toggles with fake client devices, heard and seen by a tester in the session's Chrome and Firefox, and the server's virtual devices up. |
| 3 | `i03_displays` | `#display2` as a second monitor and a window moved onto it; force-aligned resolution, native cursor, antialiasing, presets with HiDPI turning itself off, manual size, UI scaling (Xft.dpi), and reset, on xrandr and the window's own size. |
| 4 | `i04_clipboard` | 2.5 MB of text and multi-MB PNGs both ways between the session's and the client's X clipboards, with real focus; Upload Image through the panel's file chooser. |
| 5 | `i05_transfers` | 150 MiB up through Upload Files and down through the Download Files link, byte for byte, timed against a plain TCP stream over the same link. |
| 6 | `i06_apps` | `SELKIES_COMMAND_ENABLED` first; then an app installed and removed through the Apps panel. |
| 7 | `i07_gamepad` | A virtual pad and the touch gamepad: every button and four diagonals per stick, read by testers in the session's Chrome and Firefox. |
| 8 | `i08_shared` | `#shared` gets the screen and sound and nothing else (pointer, keys, clipboard, uploads, gamepad); its picture holds its quality; `#player2`-`#player4` drive pads. |
| 9 | `i09_shortcuts` | Ctrl+Shift+M, G, F, X and Left Click, pointer lock alone and in gaming mode's fullscreen, and shortcuts off. |
| 10 | `i10_media_ime` | A clip playing in the session's Chrome and Firefox, its sound and motion reaching the client; Korean composed through an IME on the client into a session text field. |

What WebKit cannot stand in for: Playwright's WebKit is WebKitGTK on Linux, not
Safari. Its media stack is GStreamer rather than VideoToolbox, so what decodes
and how fast says nothing about Safari's hardware decoders; it sends Safari's
user agent but is not Safari's WebRTC, autoplay, or audio-unlock policy, and
WebRTC VP8, which it decodes in libwebrtc and its player then drops as late, is
checked on the stream alone. Here it
also runs headless (headed WebKitGTK's web process dies on an Xvfb display), so
it has no real focus, no clipboard of its own (Safari's paste confirmation is
not modeled at all), no fullscreen or pointer lock, no touch moves (an iPad's or
iPhone's touch is not covered), no IME composition, and only mock camera and
microphone sources. Those checks report themselves skipped there; a Mac or an
iPad is still the only way to cover Safari.

The checklist, verbatim:

> Images: https://github.com/selkies-project/selkies/pkgs/container/selkies%2Fdesktop,
> https://github.com/selkies-project/docker-selkies-glx-desktop, https://github.com/selkies-project/docker-selkies-egl-desktop
>
> Repeat (WebSockets, WebRTC) x (X11, Wayland (`SELKIES_WAYLAND=true`)) - four times total. Trixie and Resolute should
> both be tested for the example desktop.
>
> Moreover, the same tests on Chrome, Firefox, and Safari are appreciated.
>
> 1. Check all encoders, CRF/CBR, paintover, video streaming mode, 4:4:4 colors, and CPU encoding working properly.
> 2. Check that the microphone/webcam works (use a web tester in both Firefox and Chrome). The toggle for the
>    microphone/webcam is up at the top.
> 3. Make sure the second display works properly by moving a window to the right. Then, toggle force aligned resolution,
>    native cursor style, and antialiasing. Try changing resolutions (both preset and manual, UI scaling, and HiDPI (it's
>    supposed to be disabled automatically when a resolution is set), and the reset button as well. See if the desktops
>    or windows respond.
> 4. Use very large text clipboard payloads (>2MB) and image payloads. Check if the Image Upload (clipboard) button works
>    as well.
> 5. Test file upload and download, preferably for large files over 100MB. Make sure it's fast enough and uses up the
>    available bandwidth well.
> 6. Check app install, but it would only work when `SELKIES_COMMAND_ENABLED` is enabled, so check if it's enabled.
> 7. Test the gamepad (first, the touch gamepad, and your real gamepad if you happen to have it), both on Firefox and
>    Chrome (they each use different joypad interfaces) with https://hardwaretester.com/gamepad, or any other native
>    client. You need to press all buttons and test four diagonal directions for each thumbstick.
> 8. Test `#shared` and `#player*`. For the shared window, only the screen/audio should work and nothing else. Check no
>    long-term screen quality degradations. For controllers, the gamepad should also work.
> 9. Test all of the shortcuts, and especially the pointer lock when `Ctrl + Shift + Left Click` or full screen is used.
> 10. Test audio/videos or anything else on the web browsers. Moreover, you should test IME in your own language.
