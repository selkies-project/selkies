# Working on this repository

Selkies' Rust workspace lives under `crates/`: `crates/selkies` is the executable, `crates/selkies-rtc` its WebRTC
stack, `crates/pixelflux` its screen-capture and video-encode library, `crates/pcmflux` its audio-capture and encode
library, `crates/selkies-wm` the window manager the server runs under `--wm` (the window policy of pixelflux's
compositor on Wayland, an x11rb manager on X11), `crates/selkies-draw` the one rasterizer the window manager's frames
and menus and the desktop shell draw with, and `crates/selkies-desktop` that shell, its own binary the server starts
under `--desktop`; `crates/selkies-confine` holds the paths requests name to their roots; `crates/selkies-winsec` holds
who may reach a file or a pipe on Windows; `crates/selkies-pads` is Selkies' gamepad driver for Windows, which no
release has until it is signed (its `README.md`), with the messages the server sends it and each gamepad as a HID
device; `crates/selkies-setup` is the library Windows Installer calls for the steps of Selkies' installer that its
tables have no word for; `crates/selkies-display-agent` is the Windows tool that makes a virtual monitor the primary
display and puts the layout back, and its library, which the server calls; `crates/selkies-qemu` is
the QEMU D-Bus display, input, clipboard, and audio client library
integrated into the `selkies` binary as `selkies qemu`; `crates/selkies-turn-rest` is the TURN REST credential service the `turn-rest` image runs, a binary
of its own that shares none of the server's code, `crates/selkies-suites` the integration suites that drive a built
server as a black box and the harness they share, and `crates/xtask` the repository's own tooling (`cargo xtask`: the
generated pages, fragments, and images, and the license gate); neither of the last two depends on a crate of the
workspace. The unified pure-Rust UI and native multi-platform client stack lives beside them in six crates:
`crates/selkies-ui` (the shared pure-Rust interface: its tree of panels, looks, presets, localization, and headless
`--agent` audit surface), `crates/selkies-ui-wasm` (the WebAssembly frontend mounting `selkies-ui` over
`web/selkies-web-core` behind an opt-in server setting), `crates/selkies-client-core` (transport-agnostic native
client core for WebSockets, native `selkies-rtc` WebRTC, media decode, audio, input, clipboard, gamepad, multi-monitor
state, QR parsing, and TOFU TLS pinning), `crates/selkies-sealskin` (SealSkin end-user API client with Application
Keys, Key-File E2EE v2, catalog, session launch, and open-URL handoff), `crates/selkies-app` (the native application
runtime combining `selkies-ui`, `selkies-client-core`, and `selkies-sealskin` with the Session Hub, native windowing,
and desktop Seamless mode), and `crates/selkies-client` (the thin native executable entry point across Linux, Windows,
macOS, Android, and iOS).

Server binary isolation is a hard rule: GUI, windowing, mobile, audio-playback, gamepad, and native-client crates
(`winit`, `objc2`, `ndk`, `cpal`, `gilrs`, `midir`, and the six client/UI crates above) must never enter `crates/selkies`'s
dependency graph. `crates/selkies` may embed compiled static web assets (including the opt-in WASM bundle from
`crates/selkies-ui-wasm`) without linking any client GUI or platform-windowing runtime into the server binary.

The server links both native libraries directly as Rust crates, without Python. Their optional PyO3
features are only for standalone wheels: the Python bindings serve outside users, so nothing in this repository drives
pixelflux or pcmflux through them but their own tests (the `soak` tier's API suites, `tests/soak`) and examples, and
tools and tests reach the libraries through the Rust API, the server, or its commands. The web client is under `web/`: `selkies-web-core` (the streaming core),
`selkies-dashboard` (the default dashboard built on it), and `universal-touch-gamepad`; `addons/` holds what runs beside
Selkies rather than in it: the interposers, `fake-udev`, the images, and the integrations.

Dependencies follow one rule in every language and form the project takes them in (a crate, an npm or PyPI package, a
conda or system library, a GitHub Action, a container image): the candidates for a capability are compared with each
other by usage (downloads and dependents in their own ecosystem) and by maintenance (how recent and how steady their
releases and commits are), and the one that leads on the two together is taken. One that trails the alternatives on
either, or is archived or deprecated, is not taken even where it would fit, and the change that adds a dependency
gives the comparison. One dependency serves each capability: where the tree already depends on one for something, a
second one for the same thing is not added beside it. Where no candidate fits the tree's other constraints (its
licenses, the dependencies it already has) or every one is abandoned, the capability is written here, on dependencies
that do.

This file holds working conventions and the cross-cutting invariants no single module reveals. Mechanism and
rationale live in the docblock of the module that implements them, never here.

## Comments and documentation

The developer reference is generated from the docblocks, so explanation that lives in an inline comment is lost to
it. Put rationale in the docblock of the function or module it explains, and prefer a clearer name or a small
helper over a comment. An inline comment is for the line that stays surprising after that — a workaround for a
specific bug, an ordering or value that looks wrong but is required — and says why the line is that way, not what
it does. Comments are terse and current: no PR summaries, no issue or task numbers, no narration of what the code
used to do. Everything is written in American English -- color, behavior, center, initialize, canceled, and the
serial comma in a list of three or more -- except a name something upstream owns, such as GitHub Actions'
`cancelled()`, a Wayland `Cancelled` event, the Web Audio `AnalyserNode`, or an NVENC `colourMatrix` field. The
prose under `docs/` follows the same rule: it describes what the tree does now, not what an earlier revision did
or what a change replaced.

Every language follows one shape: a docblock on the module, on every type, and on every function that is not
trivially self-describing, with the types on the signature. A docblock opens with a summary line, then the
mechanism and its rationale, then what the parameters, return value, and failures mean only where non-obvious;
never pad trivial helpers. Contrasting with a rejected design alternative is good rationale; narrating past
revisions is forbidden. A module's docblock carries the mechanism the module implements — a fallback ladder, a
wire framing, the `window` contract a streaming core publishes for the dashboards. Docblocks render as Markdown,
so keep anything shaped like `<name>` or containing braces inside backticks.

- Rust, the same structure pixelflux and pcmflux keep: a `//!` docblock on every module and a `///` one on every
  type, trait, field whose meaning is not its name, and non-trivial function, its summary line a sentence of its
  own; what a failure or a panic means is said where the summary leaves it open, an `unsafe fn` states its
  contract under `# Safety`, and an `unsafe` block whose soundness is not plain from the call it wraps says why in a
  `// SAFETY:` comment; intra-doc links (`` [`Name`] ``) for the items it names.
  Code is formatted by rustfmt and linted by clippy with warnings denied
  (`cargo clippy --workspace --all-targets -- -D warnings`); a lint is fixed in the code, never `#[allow]`ed where
  the code can be written its way. Borrow before cloning: a `.clone()` is for a value that must outlive its
  source, and a parameter is `&str`, a slice or `&T` unless the function keeps the value or runs a thread with it.
  Integer types are sized to their domain; a conversion is `T::from` where it cannot lose and `T::try_from` where
  it can, and `as` is left for the narrowing and sign-changing conversions of C interfaces and the pixel arithmetic
  at them. The workspace lint table (`[workspace.lints.clippy]` in the root `Cargo.toml`, which the crates inherit
  and pixelflux, pcmflux and the fuzz crates, built outside the workspace, repeat) refuses the rest: redundant,
  assigned and implicit clones, needless collects, `Arc<Vec<_>>` buffers, small values passed by reference and
  large ones by value, and widening `as` casts. A site whose alternative would cost a copy on a frame, packet or
  sample path keeps its form under `#[expect(clippy::..., reason = "...")]`.
  Tests sit beside the code they test (`mod tests`, or a `tests.rs` beside a large module) and are named for the
  behavior they hold, as a sentence.
- TypeScript (`.ts`/`.tsx`): JSDoc blocks with `@param name description`, `@returns`, `@throws`, and no types in
  the tags — the signature is the type. Props are an `interface` or `type` with a line per field. No `any`: a
  value whose shape is not known is `unknown` and narrowed before use (a wire message once, where it is parsed, by
  the shape its module declares), and an untyped global or a vendor-prefixed API is declared in a `.d.ts`
  augmentation (`web/selkies-web-core/lib/window-globals.d.ts`), never reached through a cast. No `as` that
  narrows: a value of a wider type is checked into the narrower one (`web/selkies-web-core/lib/narrow.ts`, or a
  guard beside the type it checks), and `as` only widens or says `as const`. Where no check can show a type, a
  named function in one place says so and why (`listenerOf` in `lib/input.ts`, `asSessionSocket` in the
  WebSockets core, `asGamepad` in the touch gamepad). ESLint refuses the rest (`no-explicit-any`, the type-checked
  `no-unsafe-*` rules, `no-unsafe-type-assertion` among them), and takes no inline configuration (`noInlineConfig`
  in every config): a finding is fixed in the code, never turned off by a comment.
- No JavaScript files: a classic script a browser is handed as it is (`tests/tools/pad_init.ts`, the image tier's
  `tests/image/site/it.ts`) is TypeScript too, its types stripped where it is handed out (`stripTypes` in
  `tests/lib/static.ts`), so it keeps to erasable syntax, declares the `window` globals it sets with `declare global`, and is
  checked against the browser's types alone (`tests/tools/tsconfig.browser.json`). The web core is TypeScript,
  checked strictly by its own `tsc -b` (`web/selkies-web-core/tsconfig.json`), and the dashboard's `tsc` compiles
  the `lib` modules it imports, the touch gamepad, and the build helpers Node runs with their types stripped
  (`tsconfig.node.json`); the site's `tsc` checks its scripts (`website/scripts`). The Node audits under
  `tests/tools` are TypeScript that Node runs with the types stripped, checked by their own project
  (`tests/tools/tsconfig.json`), as is what a CI machine runs out of `scripts/ci`, and held to the same lint
  rules; what they build to stand in for the browser is
  typed as a `StandIn` subset of the interface it stands in for (`tests/tools/stand_in.ts`) wherever one describes
  it, and crosses to that interface through `standIn` alone.
- TypeScript and JavaScript: a `/** ... @module */` block after the license header is the module docblock;
  `_`-prefixed members are private and hidden from the reference; a React component documents what it renders and
  which core messages or `window` state it consumes. A tag TypeDoc does not know (`@constructor`) is a build
  warning. Every docblock is published, exported or not, so a closure's docblock is reference material, not a
  private note.
- Python is left only in the test suites and the Jupyter entry point the wheel carries
  (`infra/wheel/selkies`): a docstring on every module and on every function that is not self-describing, type
  hints on signatures, and ruff's rules (`ruff.toml`).

Vendored code keeps upstream documentation style and is excluded from the reference: the crates under
`crates/selkies-rtc/vendor`, `crates/selkies-app/vendor`, and `crates/pixelflux/vendor`, and the shadcn/ui primitives under
`web/selkies-dashboard/src/components/ui`; only Selkies-added comments there follow these rules. The vendored crates
are vendored so that they can be changed here rather than worked around, so editing them is the expected way to fix
what they do -- a change belongs upstream as well where upstream would take it. The translation tables and the build helpers (`copy-*.ts`, `gendb.ts`, the vite
and eslint configs) are excluded too.

A file that takes a substantial part of its code verbatim from a BSD-, Apache- or MIT-licensed project opens with
the MPL-2.0 header, continued by "This file incorporates work covered by the following copyright and permission
notice:" and that project's notice, indented (`crates/selkies-rtc/src/rtp/clock.rs`); code written anew from another
project's ideas carries the MPL header alone.

Update the translations whenever user-facing strings change, adding entries where necessary.

## Logging

The log is what a remote user pastes back, so INFO tells the story of a session and nothing else: the one
startup line saying what the server came up as (`server::startup_summary`), what each client connected as
and what its display streams as, the capture and encoder path each display took, and every later change or
failure. A step of the mechanism (a reconfiguration phase, a broadcast, a task starting, a message received,
a value re-seeded) is DEBUG; something the operator has to act on is WARNING or ERROR. Every module logs
through a short target that says which part of the server spoke (`main`, `server`, `ws`,
`webrtc`, `signaling`, `display`, `input`, `gamepad`, `audio`, and the module's own name elsewhere), the same
target in both transports and on both backends. A line names its display and its client, states values as
`1920x1080`, `60 fps`, `crf 25`, and says what was decided rather than which function ran; the same event is one
line, not a "starting" and a "done". Levels are configured in one place (`crates/selkies/src/log.rs`): `--debug`
opens DEBUG on every Selkies target and reaches pixelflux as `debug_logging`, other crates stay at WARNING, and
the WebRTC and ICE targets are paced to one line per template per five seconds (`PacedFilter`). A debug line that
fires per frame, per packet or per cursor change goes behind that pacing or stays out. The `[X11]` and
`[Wayland]` lines pixelflux prints beside these follow the same rule; the exact strings the suites wait on
(`Capture started for`, `Stream settings active`, `Selkies server running on`, `Socket listening on:`) are
contracts, so a change to one changes the test with it.

## Testing

Validate in a sandbox, never in the session you are shown: the devcontainer, or a host set up as the Agentic
Development section of `docs/development.md` describes, where `scripts/ci/test-stack.sh` provides the display and
audio the suites stream from on `E2E_DISPLAY`, apart from any desktop's `DISPLAY`, and the suites run under a `HOME`
apart from any desktop's, since their servers write every density they apply into its resource files. Run the cheapest
tier that covers a change on every change (`pre-commit run --all-files`, `cargo test --workspace`,
`cargo xtask suites --tier unit`), the `integration` tier and the `e2e` blocks the change touches before reporting it, and a
measurement for every claim that is a number. The suites in `tests/` and `crates/selkies-suites` drive the server
as a black box over its public interfaces; a part of the server is tested in process by its own `cargo test`, never
by a suite reaching into it. A suite that needs only the server, a socket, and the display is written in Rust on
the harness of `crates/selkies-suites` (its module docblock), every test `#[ignore]`d with what it needs so that
`cargo test --workspace` runs none, a wait a condition with a bound rather than a sleep, and a check that
something did not happen a watch over a stated window. End-to-end testing is possible with the installed Firefox and Chrome, and Playwright/Selenium/Puppeteer/
Cypress WebKit in place of Safari. Ask before building an environment on a machine that was not set up for one
(keep the system `libgbm.so` for GBM on NVIDIA and other GPUs) and take the operator's directives on how it is
constructed and constrained. A suite that skips is a failure in CI; say which checks could not run where the
hardware for them was not available.

A defect that predates the change you are making is still in scope: fix it, or say precisely what is broken, what
you ruled out, and what you would do next. The same applies to a failure you cannot reproduce yet — narrow it until
it is fixed or precisely described, and never let a test that fails for an unknown reason pass unremarked.

Nothing is pushed before `pre-commit run --all-files` passes on the exact tree being pushed: CI's Lint job runs the
same hooks (`rustfmt`, `clippy`, `ruff-check`, `codespell`, `settings-doc`, `file-index`, and `web-lint` for the web
client) and fails the run on what they find. Before a suite failure is called a regression, run it against the
unchanged tree as well: the suites start the server built in the tree they run from (`target/release/selkies`,
else `SELKIES_TEST_SERVER`), so a worktree builds its own before running them. Check the sandbox's own health the
same way. The sound server must answer `pactl info` within a few seconds, else every websockets handshake pays the
control plane's bounded timeouts and the log-polling suites fail on their windows: point `PULSE_SERVER` at a
private PulseAudio instead (the harness passes it on). Nothing the shell running the suites exports reaches their
servers and browsers by accident: a compositor that needs `LD_LIBRARY_PATH` gets it from a wrapper script on
`PATH`, never from the environment. A process is never ended by name or pattern; attribute it by
`/proc/<pid>/environ` (`E2E_WORKDIR`, `XDG_RUNTIME_DIR`, `DISPLAY`) and end that pid or its group, since the
desktop session's own compositor and sound server share the host.

## Threat model, scanner, and fuzzing

`.oss-scanner/` serves Anthropic's OSS Scanner. `threat_model.md` states what Selkies does, its principals from any
peer up to the master token, its entry points, the components that matter most, how to exercise them, and how
severity is rated; `Dockerfile` builds the tree and compiles its tests the way CI's unit tier does, for the scan to
run them offline as an unprivileged user. The threat model is the rule the code is held to, not a description of
it: where the code lets a principal
reach what the model keeps from it, the code is the defect even when `docs/` and a test agree with it, and the fix
corrects all three. Anyone, an agent included, may change the rule to harden it (a principal reaching less, a
boundary it did not state yet); loosening it is a maintainer's call. Keep the model current in the commit that moves
it: a new route, WebSocket or data-channel verb, socket, or served directory joins its entry points, a new
credential or role its principals, and a change to what a role may reach its rules. Carry a change to what the unit
tier needs (a system package the crates build against, a Makefile under `addons/` or `tests/tools`, a web
package's lockfile) into `Dockerfile`.

`.clusterfuzzlite/` builds the independent `cargo fuzz` workspaces of `crates/selkies-rtc`, `crates/selkies`,
`crates/pixelflux`, and `crates/pcmflux` in an OSS-Fuzz builder for ClusterFuzzLite (`.github/workflows/fuzz.yaml`:
changed code for five minutes, every target for an hour a day) and OSS-Fuzz. `build.sh` builds every target each
`cargo fuzz list` names and zips its seeds from `fuzz/seeds/<target>/`. The targets are `dtls`, `mdns`, `rtp`, `sctp`,
`sdp`, `signaling`, `srtp`, `stun`, and `turn` for the WebRTC stack (`dtls` runs a handshake against the vendored
`rtc-dtls` and changes its datagrams, `turn` plays the server the relay candidate is allocated on, `datagrams` is the
framing the targets that read several datagrams split their input with), `credit`, `webtransport_frame`,
`secure_desktop`, `gamepad_driver`, and `vm_agent` for selkies (the window of an upload, whose clock stamps are the
page's word, and the streams a page opens over WebTransport; on Windows, what the server sends the helper that runs as
SYSTEM, and what a client or a game sends the gamepad driver; and what a virtual machine's guest writes to its agent's
peer in `selkies-qemu`), `sps`, `keyframe`, `midi`, and `vnc` for pixelflux (the sequence parameter set reads and
rewrites, the frame-kind reads the webcam uplink runs on a client's bitstream before any decoder, the messages of a
client's MIDI devices, and what a VNC server sends its capture source), and `red` for pcmflux. Code that parses bytes a
peer, a client, or another local account controls gets a target, a seed corpus where valid inputs are hard to stumble
on, and its source among the workflow's `pull_request` paths. Native fuzz targets compile their parser modules directly
so the builder needs no media libraries, standing in for what those modules reach elsewhere in their crate; the
`clippy-fuzz` hook (`scripts/ci/clippy-fuzz.sh`) checks every target on each commit and push, with the `fuzzing` cfg
`cargo fuzz` builds with. A crash is fixed at its cause, and its input joins the corpus.

CodeQL's code scanning and the other checkers (clippy, rustfmt, ruff, codespell, eslint and tsc through pre-commit;
cargo-deny's advisories, licenses and bans; Dependabot's alerts; Snyk's (its GitHub app's pull-request checks, daily
tests and fix pull requests; `.github/workflows/snyk.yaml`'s Snyk Code alerts in code scanning and daily test of the
Rust crates and of each build's codec libraries), whose license findings answer to the Licenses workflow's policy;
the OSS Scanner's and the fuzzers' findings) are at least stylistic recommendations: a finding is fixed in the code
and its alert closed by the next scan or update, never dismissed or closed by hand, and a lint is not silenced
(`#[allow]`, `noqa`, `eslint-disable`) where the code can be written its way. Code that is safe through a check a
checker cannot follow
(a validator in another function, a lookup in a table the code fills itself) is rewritten so the check sits where it
is recognized (the language's models in github/codeql list the forms: for a path, canonicalized and then checked
with `starts_with` against the root it must stay under; for a value from a fixed set, a comparison against
literals; for a redirect, a constant prefix the value follows), so the checker keeps watching that path. A protocol
requirement alone is dismissed, with the standard that fixes it named (a hash, port or file format the protocol or
its tools prescribe). An advisory that no release of a library fixes, once the code removes the path it describes, is
listed with that mitigation in `scripts/ci/snyk-mitigated.json` on a maintainer's word, and the entry goes with the
advisory or the library.

## Security invariants

Each of these holds by construction, and a test or lint fails when code steps outside it. A change keeps both, and
a change that adds a route, a message verb, or a filesystem sink takes the step named for it.

- Who a request is. The gate (`http::auth`) resolves every request it passes to a `Principal`: anonymous where no
  credential was checked, a viewer, or a controller holding a `Grant`, which nothing outside `http::auth` makes. A
  request that presents no credential is anonymous, never a controller; on a server with no credentials at all,
  everyone is the operator. A handler that acts for a controller takes the `Grant`, and no handler reads a missing
  role as no limit: a WebSocket or signaling handshake that no credential reached outside secure mode is a viewer.
- Routes. A route enters the server only through `http::access::Routes`, which names its `Access` where it is
  registered: open, the page, a WebSocket handshake, a viewer's, a controller's with the 403 it answers a viewer,
  the master token's, or Computer Use's. The gate reads which credentials a path takes from those declarations,
  never from its prefix, and every route runs behind a check of the principal against its declaration, so a route
  reached past the gate refuses too. A refusal that comes before the role's (a feature turned off, another site's
  page) or that records itself is the route's `Routes::refusing` handler. Adding a route: declare it. One declared
  short of a controller's joins `BELOW_CONTROLLER` in `http/route_tests.rs` with why that is enough, and a route
  set `server::run` or `http::build` mounts joins `declared_routes` there, from which
  `every_declared_route_answers_every_credential_as_declared` sends every route every credential in every mode.
- Messages. Every input message's verb is in `input::authority::VERBS` with the least role that may send it, an
  unknown verb is refused, and both transports and the dispatcher admit each message through that one table, so a
  transport that misses its own check still meets it. A value both transports take from a client is held to one
  rule both call, as a display id is to `selkies_rtc::signaling::valid_display_id`. The viewer's and the
  collaborator's sets are pinned by `the_viewer_and_collaborator_sets_are_pinned`; widening them is a maintainer's
  call. Adding a verb: give it an entry, which `every_dispatched_verb_has_an_entry` asks for.
- Paths. A path a request or message names reaches the filesystem only as a `Confined` that a `FileRoot` made
  (`crates/selkies-confine`), and what a route serves, lists, removes, or records into is opened from it by descriptor
  (`FileRoot::pin`, `pin_parent`, `open_dir_fd`), never looked up by name again; a file response takes a `Pinned`,
  never a path. A recording writes over no file: pixelflux creates each of its files new (`O_EXCL`) in the pinned
  directory, at the first free name where the one asked for is taken (`Existing::Keep`), and reports the name it
  took; a recording's name a request gives ends in `.mp4`, refused before anything is made otherwise. A request
  names no socket: a recording's audio is read from `PIXELFLUX_RECORD_AUDIO` or the caller's argument alone, and
  `/record_start` ignores an `audio_socket` in its body. The modules that handle requests deny raw path writes and
  program starts
  (`crates/selkies/clippy.toml`), and a program started there carries an `#[expect]` that says why. Adding a
  filesystem sink: take a `Pinned` or a directory descriptor, and test a name swapped between the check and the
  act through `files::confine::seam`, as `a_name_swapped_after_the_check_is_not_followed` does.
- Setup. The server refuses to start, rather than warn, where it would serve a login nobody chose a password for
  (`http::require_configured_credentials`), and opens no Computer Use listener without its token.
- Reports. A security report is fixed by class. Fix the instance, hunt its variants across the selkies-project
  repositories, and add the check that would have caught it: a proof type at the sink, a default-deny declaration,
  a generated test, or a lint. The report's proof of concept stays as a test. Each remediation item the reporter
  lists is done, or answered with why not.

A change to any of these runs the in-process tests of `http`, `files`, and `input`, the e2e blocks of what it
touches (`secure_mode`, `file_transfer`, `printing`, `operator_api`, `signaling_roles`, `ws_verdicts`), and keeps
`.oss-scanner/threat_model.md` current.

## Landing a change

A change is ready when four questions have answers, and the commit or pull request gives them to the reviewer:

1. Was the defect, or the missing behavior, reproduced on the code before the change? A failing check or a
   measurement on the old tree is that answer; an argument from the source is not.
2. Is it gone, or present, on the exact code being committed, through the path a user takes? A test that reaches the
   result only through a switch a user would never flip (a developer toggle, a debug key, a knob of the rig) has
   confirmed nothing.
3. Can the change affect behavior it was not aimed at, and what was run to know? Name the suites and measurements
   that ran and the paths they did not cover.
4. Is the change stripped to what makes it work? Every line the first two answers do not need is noise the maintainers
   have to sift; drop it, or say why it stays.

**The release notes are kept in the same commit.** `release-notes/<version>.md`, of the version after the last tag, is
written as the work happens and not at release time. A commit that changes what somebody who runs or uses Selkies sees
adds a line there, or amends or removes the one it makes untrue: a feature, a setting or its default, a mend of what a
release had, something removed, something to do at an upgrade, a known limitation that came or went. Name the settings,
and give what an operator has to do its line under the heading on upgrading. These need no line: a mend of what no
release has had, tests, workflows, comments, and refactoring. A commit that needs none says nothing about it. The mend of
a flaw that is still private gets its line on the day of the release. Whoever lands somebody else's pull request adds the
line it lacks, and the notes of a version that is tagged are changed no more.

**A default asks for no more than the last release did.** A new function that needs something a plain host may lack (a
domain, a certificate, another image, a kernel's feature, a published port) is off until it is asked for, or falls back
by itself to what was there before.

A change in an area a maintainer has said they are working on goes to a branch and a pull request carrying those
answers, never straight to `main`, whatever standing permission to push `main` exists. An issue is closed by a
maintainer, never by you. A pull request's `Closes` keyword is not you closing it; the maintainer's merge
is. An optional path another
component may offer (a protocol a compositor advertises, a driver feature, a device) is taken only when its presence
is detected and never as the default: that it is exposed is not proof it works, and a reviewer has to be able to tell
what runs where.

## Engineering priorities

- Priority: End-to-End Processing Latency > Resource Usage or Unrestricted Frame Rate >= Quality (non-perceptible or
  statistically insignificant latency fluctuations of up to 5% are acceptable in exchange for quality or bandwidth
  consistency, and slightly more GPU or CPU usage is also acceptable if it has no latency impact and brings a
  substantial quality improvement) >> Overall Bandwidth Efficiency (since encoded frames are only used once, unlike
  .mp4/.mkv)
- Parity between X11 and Wayland, WebSockets, WebTransport and WebRTC, the dashboard's layouts, and across encoders and
  codecs (the hardware encoders, NVENC, VA-API, V4L2 M2M, Tegra and Media Foundation, and the software ones, x264,
  OpenH264, x265, kvazaar, libvpx, SVT-AV1 and libjpeg-turbo; H.264, H.265, AV1, VP8, VP9 and JPEG): anything wired up
  on one side but not the other is a bug, and a fix or a feature made for one encoder or codec is checked against every other
  its mechanism applies to and carried there, or the reason one cannot take it is stated. Prefer deduplicating code
  that serves the same purpose across modes over keeping parallel copies, when you are confident there is no
  regression or can validate it.
- Screen async code in Rust and JavaScript, and thread usage in every language, so nothing hangs or lags: no
  blocking call or long computation on a tokio worker (it goes to `spawn_blocking` or a thread of its own), no lock
  held across an `.await`, and no work on a hot path the frame does not need. There is no server-wide GIL: thread
  independent capture, encoding, transport, display, and peer work where that improves latency, unrestricted frame
  rate, zero-copy pipelines, or reasonable CPU consumption without adding queueing or contention. Use an additional
  thread for slight extra CPU when latency justifies it, never for work that merely moves a queue or a contended lock.
- End-to-end latency and an unrestricted frame rate are separate goals, not two ends of one dial: neither is
  spent to buy the other, and a change that trades one away has not improved the other.
- This is a low-latency remote desktop, not a video clip, and over WebSockets, WebTransport and WebRTC alike:
  - Video always runs at the lowest latency it can, and latency always outranks smoothness. A frame that arrives
    late is shown at once or dropped, never held back to even out the cadence, and nothing buffers, paces, or
    plays back frames behind the live picture to make motion look steadier.
  - Audio latency comes first too, and every effort goes into reducing it. Keeping audio free of artifacts (gaps,
    clicks, dropouts, sped-up or slowed playback) matters as much, and the two goals go together: a change that buys
    one by spending the other has not finished the job. The smallest buffer that plays cleanly is the target, and
    delay that builds up (behind a stalled link, a queue, or the other stream) is shed rather than played out late.
  - Audio and video do not wait on each other: neither is delayed to stay in step with the other, and neither
    queues behind the other on the wire.
- A change never drops a capability or falls back to an older implementation to make itself simpler. Where one
  seems to be in the way, say what it is rather than removing it.
- Compatibility spans the Rust toolchain from the workspace's `rust-version` on and CUDA/NVENC 11 to 13 or higher.
  Gate on capabilities, never on versions: prefer the API that already encapsulates the difference, else probe the
  feature itself (a symbol resolved at run time, a capability the driver reports, an error the API returns) —
  never compare a version number.
- pixelflux and pcmflux are built from the workspace's path dependencies, never fetched from a second revision or
  detected through a compatibility probe: every build and release uses the pixelflux and pcmflux sources beside the
  server. Call their Rust APIs directly and change caller and callee together. A suite that skips because the build
  lacks an API hedges a combination that never ships and hides the path it was meant to measure. Each native crate
  retains its own `Cargo.lock` for standalone wheel builds, while root `Cargo.lock` governs workspace builds; release
  stamping updates every public crate manifest and both lock contexts together. What a build was compiled with
  (software H.264, below) is still read, as is the host's CUDA range above.

## Structure

These rules rank below the engineering priorities above. End-to-end latency, an unrestricted frame rate, zero-copy
paths, and resource usage win over structure: where a clean boundary would cost a copy, a queue, a thread hop, a
contended lock, or a frame, keep the fast path and state the reason in the docblock of the module that crosses the
boundary. Everywhere else, they hold.

- Cohesion up, coupling down. Code lives with the concern it serves, and a module or crate has one. Moving code
  between crates, or between modules, is justified when each side ends up owning one concern and the two meet
  through a narrower interface than before; fewer lines, fewer files, or one server instead of two are not reasons
  on their own. A change that moves code says what each side owns afterwards.
- Each crate owns its concern and nothing of its neighbors'. `pixelflux`: the display (capture, encode, the
  compositor, input injection, screenshots, recording). `pcmflux`: audio capture, encode, and decode.
  `selkies-rtc`: the WebRTC transport. `selkies`: serving and access (HTTP, TLS, tokens, roles), settings,
  sessions, and the orchestration of the others. `selkies-wm`: window policy. `selkies-draw`: rasterization.
  `selkies-desktop`: the shell. `selkies-confine`: paths under a root. `selkies-winsec`: who may reach a file or a pipe
  on Windows. `selkies-pads`: the virtual gamepads of Windows, their driver and its messages. `selkies-setup`: the steps
  of the Windows installer. `selkies-qemu`: QEMU D-Bus scanouts, input,
  clipboard, and audio, presented through
  the session compositor and integrated into the `selkies` executable under `selkies qemu`.
  `selkies-ui`: the state, panels, looks, presets, and texts of the Rust interface, and its headless
  `--agent` audits. `selkies-ui-wasm`: its bridge to `web/selkies-web-core`. `selkies-client-core`: the native client's
  transports, decoding, input, sound, clipboard, gamepads, and pinned certificates. `selkies-sealskin`: the client of
  Sealskin's API. `selkies-app`: the native program, its hub, windows, and drawing. `selkies-client`: its executable.
  A library crate knows no HTTP, authentication, or setting names, but for a client's of its own remote API: the server
  reads its settings and passes values in, and never links a client crate.
- Dependencies point one way: the server depends on the libraries, never the reverse, and no crate reaches into
  another's internals. What a crate exports is what another crate calls; everything else stays private.
- One interface per axis of variation, with the difference behind it: X11 and Wayland (and host capture), the
  encoders and codecs, WebSockets, WebTransport and WebRTC, the desktop environments. A caller does not branch on the backend
  where the interface can carry the difference, backend-specific code stays in that backend's module, and logic
  the backends share is written once. This is what keeps the parity rule above cheap to hold.
- One source of truth for each fact: a constant, a wire format, a setting's default, or a capability check is
  defined once and read from there, in Rust and in the web client alike.
- No abstraction ahead of need: an interface is introduced when a second implementation or a test seam exists,
  and a helper when a second caller does.

## Unified Pure-Rust UI and Native Clients

The pure-Rust UI engine (`crates/selkies-ui`) powers both an opt-in WebAssembly web frontend (`crates/selkies-ui-wasm`)
and the native multi-platform application (`crates/selkies-client` / `crates/selkies-app`). Changes across the web and
native client surfaces obey these rules:

- **Web coexistence (no hard cut)**: `web/selkies-dashboard` stays in the repository as the default web UI and the
  automated end-to-end testing baseline. `crates/selkies-ui-wasm` sits opt-in behind a server setting over untouched
  `web/selkies-web-core` (WebCodecs, WebRTC, and WebSockets). There is no runtime hot-swapping between legacy
  `selkies-dashboard` and Rust `selkies-ui`: the server chooses which web frontend is served from its configuration.
  Within Rust `selkies-ui`, server settings control the default shell (`tactile`, `aura`, `vector01`, `pulse`) and the
  allowed shells array; when the allowed shells array contains a single shell, shell switching is disabled in the UI.
- **Native clients and Session Hub**: `selkies-ui` is the sole UI of the native client (`selkies-client`). Beyond
  streaming sessions, the native app provides a Session Hub supporting direct Selkies hosts (WebSockets and native
  `selkies-rtc` WebRTC, QR code pairing, explicit user-confirmed TOFU TLS certificate pinning, and multi-monitor native
  OS windows) and SealSkin end-user API integration (Application Keys, Key-File E2EE v2 using RSA-OAEP and ML-KEM-768
  with downgrade pinning, application catalog, session launch, and open-URL handoff). SealSkin administrative UI stays
  in the SealSkin web application and is not duplicated in `selkies-sealskin` or the native client.
- **Server binary isolation**: Keep the server dependency graph free of GUI, windowing, mobile, audio-playback,
  gamepad, and native-client crates (`winit`, `objc2`, `ndk`, `cpal`, `gilrs`, `midir`, `selkies-ui`, `selkies-ui-wasm`,
  `selkies-client-core`, `selkies-sealskin`, `selkies-app`, `selkies-client`). `cargo xtask licenses` fails where a
  program of the server links one.
- **One tree, no control twice**: a control is described once, in `crates/selkies-ui/src/panels`, with its id, name,
  value, and action, and every look draws that node; a look (`look.rs`, `arrange.rs`) holds colors, shapes, and places
  only. Using a control changes the state in `act.rs` alone. In the browser the interface reads and changes the
  dashboard's own state (`web/selkies-dashboard/src/rust-ui/session.ts`), so a new setting of the dashboard is added
  there and in a panel, and its strings, in `translations.ts` or for the interface alone `translations-client.ts`,
  reach the Rust side with `npm run locales`.
- **File-driven presets and terse UI copy**: UI quality and experience presets (`PresetCatalog`) load from a
  configurable file setting (falling back to bounded placeholder defaults when unconfigured) rather than hard-coding
  operator profiles into widgets. Keep UI copy concise across all 19 locales so controls, status badges, and preset
  descriptions fit cleanly without clipping or awkward wrapping across shells and viewport sizes.
- **Virtual-carved Seamless mode (desktops only)**: On Linux, Windows, and macOS desktops, Seamless mode carves remote
  `selkies-wm` windows (including popups, override-redirect windows, and undecorated notification windows) out of the
  single full-frame desktop stream into chromeless local OS windows with no native OS title bars or window borders.
  Mobile targets (Android and iOS) run a focused single-surface client subset that omits Seamless mode and desktop
  multi-window carving.
- **UI and rendering invariants**:
  - **Zero-poll idle**: When no animation, transition, or pending work is active, `next_wake()` returns `None` so the
    event loop sleeps completely with zero background timers or busy polling.
  - **O(1) per-frame rendering**: Frame layout and draw cost stay constant per frame regardless of history length or
    catalog size; never scan unbounded lists or rebuild full trees on every frame.
  - **Zero disk I/O in `draw()`**: Rendering performs no filesystem reads, writes, asset loads, or blocking calls;
    fonts, icons, presets, and cached textures load asynchronously or ahead of draw.
  - **GPU/CPU parity**: GPU-accelerated rendering and CPU rasterization produce visually equivalent output and honor
    the same clipping, DPI scaling, and damage behavior.
- **Deterministic headless and cross-platform verification**:
  - `selkies-ui` exposes a deterministic headless `--agent` NDJSON verification interface supporting `audit_matrix`
    (viewport, shell, and locale sweeps), `audit_nav` (keyboard focus and action traversal), and annotated `render_png`
    captures for automated visual and layout checks without requiring a live display.
  - Linux GPU rendering and windowing tests run against an isolated hidden GPU screen
    (`weston --backend=headless --renderer=gl`), never against an active desktop session.
  - Native Windows builds and tests run on the local Windows 11 KVM build/test VM (`win11-build`).
  - Native macOS ARM64/universal builds, Metal/MoltenVK checks, and bundle verification run on the LAN Apple Silicon
    host (`alpha@192.168.0.16`).
  - Mobile targets (Android and iOS) validate builds and the focused single-surface client subset on their respective
    SDK toolchains and target environments.

## Cross-cutting invariants

Each is documented in full where named; read that before changing the subsystem.

- The Wayland path is subprocess-free: never reintroduce wtype, wl-copy, or similar forks where the in-process
  pixelflux harness exists. Injection and clipboard are fallback ladders whose cooldowns re-probe the top rung
  rather than latching (`crates/selkies/src/input` module docblock).
- A DPI is an output scale on the session compositor, never Xft resources; only a changed capture scale restarts a
  capture (`crates/selkies/src/display` and `display/dpi.rs` module docblocks).
- Software H.264 is a property of the linked pixelflux build, never a Selkies setting (`software_encoders`,
  `canonical_encoder` in `crates/selkies/src/settings`; the OpenH264 profile gate in the WebRTC engine,
  `crates/selkies/src/webrtc/engine.rs`).
- The sound-server control plane is in-process over one libpulse connection under a never-cancel discipline;
  `pactl` is only the fallback where that connection cannot be had (`crates/selkies/src/audio/control.rs` module
  docblock).
- Bulk traffic sharing the session connection is paced by an end-to-end gauge, never by the local send
  queue alone: a proxy or a receive window in front absorbs writes, so that queue reads empty on the very
  transfer burying the stream (`crates/selkies/src/files/pacing.rs`, `UplinkGauge`; the WebSockets server's
  `bulk_window`; WebRTC instead rides SCTP's own congestion control, which no such hop can hide). An upload's
  sender is held by its socket's receive window, sized to the allowance, never by paused reads alone: the
  kernel's own window is megabytes, all of them the client's first hop's to hold (`UplinkGauge::windowed`,
  which takes the request to have its connection to itself, as HTTP/1.1 gives it).
- A modifier's role comes from the keysym the client resolved for it, never from the engine's flags:
  browsers name the same physical key differently (macOS Option is `AltGraph` to Gecko, `Alt` to Blink, a
  Meta key to WebKit). That decides both text-versus-shortcut and when a held modifier is stale
  (`Input._composesText`, `Input._releaseDesyncedModifiers`).
- A display of an extended desktop is a RandR output with a CRTC of its own wherever the X server offers
  pluggable outputs (spare outputs carrying a `Connected` property, which the Xvfb the images build has): it is
  plugged in, given its exact mode and position, and unplugged when its client leaves, so window managers and
  toolkits meet what hardware would show them and none has to be taught about a framebuffer. The capability is
  detected, never assumed, and a layout that both adds a display and moves the primary publishes the move first,
  because a desktop takes in a new screen before a moved one (`crates/selkies/src/display` module docblock,
  `apply_output_layout`, `output_layout_stage`). Everything a server without such outputs gets instead
  lives in `display/monitors.rs` and runs nowhere else: a lone primary display at the origin uses the
  physical output's own CRTC and automatic RandR monitor directly (clearing any stale `selkies-*`
  monitors so desktops like KDE Plasma 6 whose `libkscreen` matches monitor and output names never
  meet `selkies-primary` over `screen`); when several displays share the output, every display is a
  RandR logical monitor listing the physical output, because a toolkit realizes a monitor only where
  one is listed; whether the server lets several monitors share the output read back from the reply
  rather than assumed, since RandR 1.5 gives an output to one monitor and servers before 21.1 enforce
  that (`set_selkies_layout`). A server whose driver reports no display device has no output to list
  and no screen of its own: there the monitors are the only screens the toolkits find, so they are
  published without one and clearing the layout leaves one covering the framebuffer.
- One remote pointer is driven by an `Input` per display page, so a pointer message carries the buttons the
  event reports held, never the transitions one page happened to witness: a held drag crosses between pages,
  reaching one that never saw the press and leaving one that never sees the release
  (`Input._mouseButtonMovement`).
- That drag is placed through the stream box the page it crossed onto published in desktop coordinates (the
  `vp` verb), never from the grabbed page's own coordinates: two viewports share no origin, chrome height, or
  device pixel ratio. Two events have to agree on the offset between a page's client frame and the desktop's
  before it publishes a box, because page zoom scales one frame and not the other, and short of that agreement
  the crossing keeps to the scaled overshoot. So does a crossing between two boxes that overlap on the desktop:
  two windows cannot both be under the pointer, and an engine reporting screen coordinates relative to its own
  window publishes exactly such boxes (`Input._noteScreenAnchor`, `Input._mapToLayout`).
- A client asks the server only for what its own decoder will take, measured rather than assumed: engines
  differ on H.264 4:4:4 and change with every release, and one whose decoder lacks the profile shows no picture
  at all rather than a worse one (`util.canDecodeFullColor`, `canDecodeEncoder`). A full color the server's
  own unlocked default announces is turned off by such a client the same way, so the stream stays on its
  codec at 4:2:0; a WebRTC client says in its hello which 4:4:4 it decodes (`fullcolor_codecs`), so the
  server settles that before the first offer (`settle_fullcolor` in the WebRTC engine) and never switches the
  profile under a decoder mid-stream; only a locked full color goes to the refusal ladder (a report over WebRTC).
  That ladder is one order on both transports (`ENCODER_LADDER` and `encoder_rung` in
  `crates/selkies/src/settings`, `LADDER_ORDER` and `nextRung` in the core): the full-frame codecs the host encodes
  in hardware, most efficient first, then those it encodes in software by their encoders' measured time per frame,
  and JPEG last. Over WebSockets the client walks it through the encoders it decodes; over WebRTC the offer lists
  it behind the display's codec (`video_preferences`) and the display follows the codec the answer took. 10 bits (`video_10bit`) follow the same rule with one difference: the client is asked by decoding a
  10-bit key frame of the format, never by its decoder's word, since engines accept 10-bit configurations they then
  fail to decode (`util.canDecodeTenBit`); the server says which formats its encode node and its software encoders
  carry (`encoder_backends`' `ten_bit`, from pixelflux's hardware formats and `software_formats`), a format the
  engine lacks running on the software encoder as a 4:4:4 it lacks does (`encoder_ten_bit`,
  `conditional-settings.tenBitStream`), a WebRTC hello names the formats decoded (`tenbit_codecs`), and
  `settle_ten_bit` settles it before the offer.
- A picture a client could not decode is repaired by taking it out of the encoder's references, not by a key frame:
  the client names the frame it lost, the server asks that display's capture to forget it, and the stream keeps
  predicting past it while the other clients see nothing. Over WebSockets the client's decode gate names it
  (`web/selkies-web-core/lib/decode-gate.ts` module docblock, the `LOST_FRAME` verb); over WebRTC a second NACK for a
  packet the sender still holds does (`RtpSender::retransmit` in `crates/selkies-rtc/src/rtp/sender.rs`, the
  `lost_frame` hook, which the WebRTC engine answers). A stream whose encoder names no reference -- a session that
  cannot invalidate -- gets the key frame instead, and so does a run of drops the encoder never predicts past, or an
  H.264 loss covering the frame at the encoder's `frame_num` wrap, which the browsers' FFmpeg decoder cannot be
  predicted past. A WebSockets stream that one page streams keeps one reference frame (`video_reference_frames`, the
  WebSockets server's `capture_settings`) on every encoder but NVENC: every client decodes against the whole buffer on
  every frame, and TCP loses nothing, so there x264 and VA-API's H.264 and H.265 answer a drop with the key frame.
  Once two pages or more stream the display, the encoder takes its own depth (`deepen_references`: x264 and VA-API
  reopen in place on the key frame the joining page starts from) and keeps it until its
  capture next starts, or x264's next resize, so a page beside the owner that its link leaves frames is predicted
  past, as NVENC and the encoders that keep a buffer of their own (libvpx, SVT-AV1 at a constant rate from 4.2,
  VA-API's VP8 and VP9, and its AV1 where the driver takes the session's picture headers) predict past it. x264 also
  takes its depth at the first run its owner's paced path is left, on the key frame that ends that run, the run told
  as that path's though the path lapsed before the tell, as it may in a gate or while the run waits
  (`Inner::lost_paced`): a key frame for every run would cross the path slower than the next run lasts. A run on that
  path that reaches five frames with no room is told then, while the encoder still holds the frame before it, and the
  delta frame predicting past it goes whatever the room, one such frame on the path at a time: a run that waited for a
  key frame to cross would outlast the depth. It goes only where the writer sends it behind what is in flight, the
  newest message there being no more than the path holds on time, or no key frame before a stamp has given the newly
  paced path a rate (`BulkPacing::takes`), and its own crossing at the rate the path delivers is under five frames
  (`BulkPacing::crossing`); elsewhere the run waits for room. Behind a key frame the path does not hold on time, the
  writer would keep the frame until the page counted the key frame whole, the run behind it past its reach by then; it
  would then go alone, its round trip the path's least, and start over the flight's reading of the longer way round
  that ends a run of key frames on such a path (`Flight::note_stamp`). In a cascade, each run answered with a key
  frame, it goes once a settle span (`FLIGHT_SETTLE_S`): one that does not bridge has the next key frame written
  behind it, which that reading does not count (`Inner::cascade_holds`). A run of a cascade whose frame before it the
  encoder no longer holds (`RelayHost::holds_before`), answered with a key frame whenever it is told, is told once
  nothing is in flight, so that key frame goes out alone too, or once its recovery window has passed
  (`VIDEO_RELAY_LOST_RECOVERY_SECONDS`); one it still predicts past is told as ever (`repair`). x264 gives the depth
  back once the path has stayed on time for ten seconds, a wait each return doubles, and past 80 s keeps it; it keeps
  it too while congestion control holds the display below its target, a capped CRF display below what its frames asked
  for over the last ten to twenty seconds (`DisplayLink::asked_kbps`), where the stream fills the path and the
  return's key frame, queued behind it, has the depth taken again on another. A run is told early only where x264's
  buffer holds it, which its level bounds at five frames at 3840x2160 and 60 fps (`h264_session_references`). Where
  the session names no reference, the relay skips such a page ahead to the next key frame instead
  (`crates/selkies/src/ws/relay.rs` module docblock).
- The webcam uplink mirrors the microphone: nothing about a frame is decoded or copied in the server
  (`web/selkies-web-core/lib/webcam-capture.ts` header, `crates/selkies/src/webcam` module docblock,
  `addons/v4l2-interposer/v4l2_interposer.c` header for the interposer's locking rules).
- A client's MIDI message is heard by the browser's time stamp, never on arrival, so that a phrase keeps its spacing
  over an uneven path: the wait that takes follows the path up to a limit that is not felt in the playing, and
  PipeWire is handed a message early enough to place it on its own frame (`crates/selkies/src/midi` and
  `crates/pixelflux/src/midi/pipewire.rs` module docblocks).
- What a session starts with is one rule both transports read (`Settings::pipeline_starts_on`, the
  `*_on_start` settings): the server captures only what a page receives and the page requests only what
  the policy or the user turned on, so nothing is started only to be stopped and a capture nobody receives
  never runs (`crates/selkies/src/webrtc/pipeline.rs` module docblock, the WebSockets server's
  `video_start_state`, each core's `applyStartPolicy`). A camera or microphone policy of `demand` starts nothing at
  connect: what reads the virtual device decides, once for both transports, and only one page is ever asked
  (`crates/selkies/src/webcam/demand.rs` module docblock).
- What a session runs on is reported, never inferred from settings, and what moves is sent only to a page
  looking at it: pixelflux records each capture and encoder decision where it makes it
  (`ScreenCapture::stream_info`), the server relays that once and on every change as `stream_info`, and every
  periodic figure (`stream_stats`: the host's load, the encode's rate and cost, the link) is sampled and sent
  only while a controller's dashboard has its stats on screen (the `_stats` verb; `crates/selkies/src/stats`
  module docblock, `web/selkies-web-core/lib/stream-stats.ts`). A shared viewer is sent neither, and both
  dashboards draw one reading of it (`lib/stream-stats-view.ts`), where a row warns for a session that fell
  short of what it asked for, never for a choice and never for a host built without the faster path: a server
  exposed no GPU (`gpu_present`), or a display server that offers the encoder no zero-copy path
  (pixelflux's `zero_copy_available`), each an ordinary deployment.
- Window management is a policy the compositor asks, never state it keeps: pixelflux's frontend decides nothing
  about placement, focus, stacking, or frames, and with no policy installed every window is fullscreen on its
  output as before; under `--wm` the engine in `crates/selkies-wm/src/core` answers every decision point for
  both backends through one event and command interface (`crates/pixelflux/src/wm.rs`), the Wayland frontend
  and the X11 manager (`crates/selkies-wm/src/x11`) only carrying its commands out. A panic in the policy is
  caught at that boundary and the stream goes on without it (`crates/pixelflux/src/wayland/wm.rs`). The
  frames follow the desktop shell's theme read from its own configuration (`crates/selkies-wm/src/theme.rs`),
  never a theme file engine; the images' openbox-format `rc.xml` and `menu.xml` are read as they stand
  (`crates/selkies-wm/src/config`).
- The WebRTC ICE topology is decided once, at startup: the WebRTC engine's `open_ice_muxes` binds the shared UDP
  and TCP ports the settings name (failing the service on a port in use), and every peer's gatherer reads the
  muxes and the ICE-lite choice from its ICE configuration (`IceConfig`), never from the settings directly;
  sessions on a shared socket are told apart by their ICE username fragment alone, which is why it is eight
  characters (`crates/selkies-rtc/src/ice/mux.rs` module docblock, `IceConnection`).
