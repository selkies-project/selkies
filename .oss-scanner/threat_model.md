# Threat model

## What this project does and where untrusted input enters
- Selkies streams a Linux desktop to a browser or native client: a Rust server on the tokio runtime (`crates/selkies`,
  the `selkies` executable, with its WebRTC stack in `crates/selkies-rtc`) with a TypeScript web client compiled into
  it (`web/selkies-web-core`, default dashboard in `web/selkies-dashboard*`), an opt-in pure-Rust WebAssembly UI
  (`crates/selkies-ui`, `crates/selkies-ui-wasm`) over `web/selkies-web-core`, and a native multi-platform client stack
  (`crates/selkies-client-core`, `crates/selkies-sealskin`, `crates/selkies-app`, `crates/selkies-client`). One desktop
  user runs the server; it injects keyboard, mouse, touch, gamepad, and MIDI input, syncs the clipboard both ways, serves
  files under a configured root, and plays audio, microphone, and webcam through LD_PRELOAD interposers
  (`addons/*-interposer`, `addons/fake-udev`). Screen capture, video encode, virtual-webcam decode, and Computer Use
  live in `crates/pixelflux`; audio capture, Opus encode/decode, RFC 2198 RED, and Ogg output live in `crates/pcmflux`.
  Both are Rust libraries by default, with optional PyO3 bridges used only by their standalone wheels.
- Network input, weakest principal first: any peer that reaches a listener (`port`, the HTTPS `https_port`, and
  `unix_socket`, whichever are set, all serving the same router behind the same gate; HTTP, the data WebSocket, WebRTC
  signaling, ICE/STUN/TURN, DTLS, SCTP, RTP/RTCP, and in WebTransport mode QUIC and HTTP/3); a viewer token (watch
  only); a gamepad slot token; a read-write collaborator; the controller (full token or Basic auth user); the
  orchestrator holding the master token (`POST /api/tokens`, the signaling server peer). Apart from that ladder, the holder of the Computer Use token
  (`computer_use_token`): it reaches `/api/computer-use`, `/api/recording`, and the paths kept from pixelflux's own
  server (`/computer-use`, `/record_start`, `/record_stop`, `/record_status`) and nothing else, and there holds the
  session user's reach (the screen, keyboard and pointer input, and a recording written inside
  `PIXELFLUX_RECORD_DIR` or the file manager's directory). No principal of the ladder reaches the Computer Use
  routes, the master token included, and that token is no session token: it opens no other route and no WebSocket or
  signaling handshake.
- Computer Use (`http/computer_use.rs`, the actions in `crates/pixelflux/src/computer_use.rs`): the four routes
  are 404 unless the token is set (`SELKIES_COMPUTER_USE_TOKEN`, or `PIXELFLUX_CU_TOKEN` alone). With it they are served under the route prefix on the listeners above, behind
  the gate's own branch for them, or, where `computer_use_bind` names one, on a plain-HTTP listener of its own
  that serves only them (a bare port on the loopback addresses, which every local account reaches, so the token
  is what keeps those out) and not on the others. A request is refused before its body is read, a body is at
  most 4 MiB, and a handler runs only on the grant the token check makes, so the routes mounted behind no check
  refuse everything.
- WebTransport (`crates/selkies/src/wt`), in the mode of its name alone: a UDP listener on the addresses of the HTTP
  one, which any peer reaches and which speaks QUIC and HTTP/3 (`quinn`, `web-transport-proto`) from a certificate made
  in memory. The server is started in that mode (`mode`) or a controller switches it there (`POST /api/switch`),
  unless `enable_dual_mode` is off; so a controller can open that UDP port and close it, and no other: its number is
  the operator's. It opens a session only for a ticket that `POST /api/webtransport` (`Access::Viewer`, refused to another
  site's page) gave out behind the gate: random, taken once within ten seconds, and only by a CONNECT that names the
  same `Origin`. One who only asks for tickets spends its own (`wt/ticket.rs`). The ticket stands for the role and the
  session token the gate found, the token is looked up again as the session opens, and from there the session is the
  data WebSocket's, behind the same input authority. Before a ticket a peer costs a bounded handshake: 128 at once, 5 s
  each, 64 KiB of its bytes held, its address proven by a Retry from the 32nd on and answered with three times what it
  sent until then, and nothing taken as early data. After it, what it sends is parsed by `selkies-wt`'s `frame.rs`, a length over
  its kind's limit refused as its header is read; one stream of the page's is read beside its control stream, 256 KiB
  or one message ahead of the data plane; what is kept for it to ask for again ends with its word that it has it, with
  ten seconds, or with 32 MiB; and what it leaves no way for is dropped. Tests that attack each bound are in
  `wt/hostile_tests.rs`.
- Embedding (`crates/selkies/src/ws/app.rs`; pixelflux's `AppPipeline` and its GPU surface in `app_pipeline.rs` and
  `app_surface.rs`; pcmflux's `PushAudioEncoder`): an application links the `selkies` crate as a library, pushes its
  own frames and PCM, and mounts `WsService`'s WebSocket on its own router through `app_websocket_handler`. None of
  this server's listeners, gate, or route declarations stand in front of that socket, so the application is the
  gate: it authenticates every request before the handler, and the handshake is then the operator under an open
  token policy (`DynamicTokens::open`, `Principal::of_embedding` in `http/auth.rs`, which alone makes that grant) or
  the role its token names under a secure one, as on this server's own socket, behind the same input authority.
  What the application pushes is its own and as trusted as it is, and is still read only as described: a host
  frame's geometry is checked against the bytes that come with it before a row is read (`push_host_scaled`,
  `AppSurface::draw`, VA-API's `check_host_frame`), and a dmabuf is imported (VA-API, EGL) as described and read by
  the GPU alone.
- Entry points, under `crates/selkies/src` unless named otherwise: `http` (the auth gate in `auth.rs`, which resolves
  every request it passes to a principal: anonymous where no credential was checked, a viewer, or a controller
  holding a grant nothing else makes; the access every route declares where it is registered in `access.rs`, which
  the gate reads a path's credentials from and every route checks the principal against again behind it; the token
  endpoint and table in `tokens.rs`, the operator routes in `routes.rs` — including `GET /api/diagnostics`, which is
  controller-only (`Access::Controller`), redacts all tokens, passwords, TURN credentials, and TURN/STUN addresses,
  and gates the bounded server-log tail to the operator/master token when secure mode is active — on Windows the
  display manager's routes in `displays.rs`, controller-only as well: `GET /api/displays` lists the host's monitors,
  and `POST /api/displays/vdd` takes a bounded number of virtual monitors and a checked list of modes, writes them to
  the Virtual Display Driver's fixed settings file, and restarts that driver, with no path or command taken from the
  request, through a held handle of that folder that follows no link, and from an elevated server only where no account
  without administrator rights may change the folder, its `Backups`, or the file — the web client in `static_files.rs`: a
  `web_root` directory no path or link leaves, or the table `embedded.rs` serves, which a request names by key,
  with the manifest built from the settings and the entry page's `<title>` set, escaped, to the name they give, the
  one file `ui_icon` names served under the client's three fixed icon names alone, and the one file
  `ui_unfocused_image` names under `unfocused.svg` alone),
  `files` (upload, download, recording, screenshot, print, apps routes), `ws` (data plane, binary opcodes in
  `protocol.rs`; a viewer may ask for a display other than the primary and is shown it only while a controller
  streams it, over WebRTC as here, `Registry::settle_viewers` and `WebRtcService::shown_to_viewer`), WebRTC signaling (`crates/selkies-rtc/src/signaling`, mounted by `webrtc/routes.rs`), the WebRTC
  stack (`crates/selkies-rtc`: `ice`, `dtls`, `srtp`, `rtp`, `sctp`, `sdp`, `crypto` (the AWS-LC provider they run on, with its `aws-lc-sys` calls), and the vendored `rtc-dtls`, `rtc-ice`, `rtc-sctp`, `rtc-srtp`, and `rtc-turn` under `vendor/`, edited in tree and in scope),
  `input` (`Dispatcher::on_message`, the input authority in `authority.rs`: one table of every verb and the least
  role that may send it, applied by both transports and again by the dispatcher, a verb it does not name refused, a page's fingers on a
  Windows host's touchscreen, `tc`, taking the pointer's role;
  ahead of it each transport echoes `_sent,<n>` to any role, and the data WebSocket takes from any role its own
  socket's framing capabilities, `_gz,1`, `_pad,1`, `_ping,1` (the server's pings as text the page
  answers `_pong,<n>`), `_frag,1` (video cut into `0x09` pieces the page joins) and `_still,1`, which change only how that socket is sent to,
  and once a connection `_audio,` with what it takes beside plain Opus, by which the one audio stream every page hears
  is coded as all of them take it),
  `core` (`Role`), and on a Wayland session the display control socket (`display/control.rs`,
  `$XDG_RUNTIME_DIR/selkies-display-<the compositor's socket name>`, mode 0600, a peer of another uid closed
  unanswered), which takes one `resize WxH` line from `selkies resize` and sizes the primary's screen, fitted
  under the RandR ceiling and never over another display's output: it is the session user's alone, as the X
  server `selkies resize` reaches on X11 is. Where SudoVDA is installed, the size a page asks for is that of a monitor
  the server has the driver make, held to numbers a monitor can have (`Mode::of_page` in `display/sudovda.rs`). On Windows `selkies-display-agent serve`
  (`crates/selkies-display-agent`) takes one-line commands on the named pipe `\\.\pipe\selkies-display-agent`, which
  make a virtual monitor the primary display or restore the saved layout, from SYSTEM and the one account it serves:
  the pipe (`crates/selkies-winsec/src/pipe.rs`) has a list of its own, is the first and only instance of its name,
  refuses other machines, and takes one message of at most 256 bytes within five seconds of each client, and the
  server speaks only to a pipe that its own user, SYSTEM, or the Administrators own, which learns who calls and
  cannot act as the caller. Native media entry
  points include browser webcam bitstreams and H.264 SPS input in `crates/pixelflux/src/{webcam,encoders/sps.rs}`,
  microphone Opus and RED in `crates/pcmflux/src/red.rs`, the Computer Use action and recorder requests in
  `crates/pixelflux/src/computer_use.rs` (JSON a token holder sends), and untrusted Wayland buffers and local
  recording, webcam, and Ogg sockets, and what a VNC server sends the capture source `crates/pixelflux/src/vnc`
  connects to where `CaptureSettings::vnc_url` names one (`SELKIES_VNC_URL`, its login `SELKIES_VNC_USERNAME` and
  `SELKIES_VNC_PASSWORD`; no client reads or sets any, and the diagnostics leave them out). A controller's keys, pointer, clipboard text, and
  size then go to that server under the rules they pass for this host's desktop, and never to that desktop
  (`crates/selkies/src/remote`). A login that server refused is not sent again by itself: a page asks for one more
  attempt (the `vnc` verb, controller-only, held to secure mode's input token like `cmd`), and is told the kind of the
  refusal alone. The operator picks the server and nobody else does, but its
  bytes are not trusted, so every size, length, and compressed stream decodes within a fixed bound or ends the
  connection, and the text it gives the log or an error is one printable line. The server's password is never
  logged. Over TLS (`wss://`, VeNCrypt with a certificate) the server's certificate is checked against its host and the
  system's roots, or is the one `SELKIES_VNC_CERTIFICATE` pins, before the login leaves. What a server offers is said in
  the clear and can be stripped on the way, so with a certificate pinned or a trusted one asked for (`trusted`), with a
  user name set, and once a session was encrypted, nothing but the protocol's version goes to a server in the clear.
  The operator can lift the user name's part of that rule with `SELKIES_VNC_WEAK_LOGIN`, off by default and no
  client's to set, for the Diffie-Hellman and MS-Logon II logins alone, which have the server prove nothing; the rules
  for a certificate and for a session that was encrypted hold with it on.
  Otherwise plain VNC is taken, which carries the password weakly and the session in the clear, and the log warns of
  it. pixelflux's own token-gated HTTP server for those requests
  (`crates/pixelflux/src/computer_use/server.rs`, the `computer-use-server` feature) is built into its Python
  wheel alone (`PIXELFLUX_CU`); the `selkies` executable does not carry it.
- `selkies qemu` (`crates/selkies-qemu`): what a virtual machine's guest controls reaches this process through QEMU,
  its framebuffers, cursor, and clipboard over D-Bus, and, where QEMU has a character device for the webcam, USB
  control and bulk requests in usbredir packets (`usbredir.rs`), whose lengths and counts are bounded. Where QEMU has
  the character device of the guest's agent, the bridge is the agent's peer (`agent/`): it reads the agent's chunks and
  messages, takes memory only for what arrived, a clipboard's only while it asked for one, and stops reading while the
  guest does not. The guest gets of the clipboard what the server put on the session's, in the kind it was offered,
  and of files the bytes of uploads by a controller, which the bridge has by descriptor and under a cleaned name; it
  can name no file and send none. The camera's
  frames come from the server's own webcam socket (`webcam.rs`), which its user alone can bind and connect to.
- The session's media players (`media_player`, on by default; `media/mod.rs`): what any application on the session
  bus says of itself over MPRIS, which a web page fills in too through its browser (title, artist, album, artwork
  address, position), is read, and told as bounded text to the primary display's controllers alone, over both
  transports; a viewer and a second display's page are not told. The `media,<action>` verb (controller-only, held to
  secure mode's input token like `cmd`) is a fixed set of actions with a checked value, called on a player found on
  that bus, never on a bus name or a method the page gives; a pick is matched against the players there are. Once a
  controller's page asks for the artwork (`media,artwork`, unless `media_artwork` is locked off), the server reads the
  address the player named (`media/artwork.rs`): a `data:` URL, a regular file, or one GET with nothing of the session
  in it, redirected to http(s) only, each within a size and a time. The bytes go to the `image` crate's decoders, one
  picture at a time within a bound of its sides and memory, and `GET /api/media/artwork/{id}` (controller-only) serves
  a new image of the decoded pixels. On Windows the players are the media sessions its own controls show (`media/sessions_win.rs`),
  under the same bounds, and a picture is the bytes the application hands over, never an address. Serving bytes it did not encode, or a file through a redirect, is a defect.
- The client's MIDI devices (`midi_enabled`, off by default; `midi/mod.rs`, `crates/pixelflux/src/midi`): the
  `midi,` verb (controller-only, held to secure mode's input token like `cmd`) names an input, up to 32 a session
  (64 with those still closing), and plays whole MIDI messages of up to 16 KiB into it. The name is cut to 50 bytes,
  control characters taken out, and names nothing but the input: a PipeWire node of the session and, where the
  session was given `/dev/snd/seq`, a port of the host kernel's sequencer, which every account and container given
  that device sees and can read. Nothing the session or another reader of the sequencer sends reaches the client's
  devices.
- Under `--wm` (`crates/selkies-wm`, installed in the compositor through `crates/pixelflux/src/wm.rs`): the
  openbox-format `rc.xml` and `menu.xml` the session user's configuration directory or `/etc/xdg` carries are
  parsed (`selkies-wm/src/config`), as is the user's key bind override file the desktop shell's shortcut editor
  writes (`~/.config/selkies-wm/keybinds`: a bind moved to another chord, disabled, or a command added on one,
  read again within a second of a change, `Config::apply_overrides`), the `autostart` file there is run as the
  session's application (`selkies-wm/src/session.rs`, `start_autostart`) holding a lock on
  `$XDG_RUNTIME_DIR/selkies-autostart.lock` that what it starts inherits, and run again when that lock frees under
  `--app-restart`, the session's mode is read from `~/.config/selkies-wm/session` (the one word `desktop` or
  `application`; anything else is the image's mode) and written when the root menu or the window menu switches
  it, which they offer unless `--session-switch` is off or `--desktop` is locked; `POST /api/session` switches it
  for the master token wherever `--desktop` is not locked, and for a controller only where the menus offer the
  switch, never for a viewer, and that switch is not written; a locked mode only keeps the
  window manager from starting the shell, since the session user can start any program; the environment the
  window manager starts programs in, the process's own with the display sockets, bus, and interposers, is
  written to `$XDG_RUNTIME_DIR/selkies-session-env.json` with mode 0600, nothing a session user's process cannot
  already read from `/proc`; `--wm-menus` or
  `--wm-keybinds` turned off take the menu, close, kill, and run bindings away and have the window manager read
  only the system's `rc.xml`, `menu.xml`, and no key bind overrides, which narrows what a session user reaches
  through the window manager and nothing else, since the session user can still run programs and write files; a
  locked `--wm-maximize` (`true|locked`) has the application alone keep its top-level windows maximized on every
  virtual desktop, refusing the client's and the user's requests to unmaximize, minimize, tile, shade, move, resize,
  or send one elsewhere (`Engine::keeps_maximized`), a kiosk's layout rather than a boundary for the same reason; a pipe menu runs the command the menu names and parses what it prints, the
  key and pointer bindings start the commands they name in the session user's environment, the Xwayland socket
  the compositor starts for its X11 clients (`crates/pixelflux/src/wayland/xwm.rs`) is one more local socket in
  `/tmp/.X11-unix`, and `zwlr_foreign_toplevel_manager_v1` lets any Wayland client of the capture socket list,
  activate, minimize, and close windows (`crates/pixelflux/src/wayland/foreign_toplevel.rs`), and
  `ext_workspace_manager_v1` lets any such client read the virtual desktops and ask the window policy for a switch
  (`crates/pixelflux/src/wayland/workspace.rs`), and `zwp_keyboard_shortcuts_inhibit_manager_v1` lets the client
  whose window holds the keyboard have the policy's binds stand aside while it reads keys (the desktop shell's
  shortcut editor; an inhibitor on any other window is left inactive, `KeyboardShortcutsInhibitHandler` in
  `crates/pixelflux/src/wayland/frontend.rs`); all three carry no bytes to parse beyond the protocol's typed
  arguments.
  Everything there runs as the session user, who may already do each of these; the boundary it keeps is the
  stream's: a panic in the window manager is caught at the policy boundary and the compositor carries on without it.
- Under `--wm`, the window manager in the `selkies` process serves the desktop Settings portal
  (`crates/selkies-draw/src/appearance/portal.rs`, kept by `crates/selkies-wm/src/appearance.rs`), and a
  `selkies-desktop` shell under another window manager serves it itself: `org.freedesktop.portal.Settings` on the
  session bus under `org.freedesktop.portal.Desktop`, taken only while no other process owns that name. Any process
  of the session user's bus may call it; it answers `ReadAll`, `ReadOne`, `Read`, and its `version` property from the
  desktop's own theme decision, takes no writes, and runs nothing a caller names, so a caller learns only the scheme,
  accent, and theme names every window of the session is drawn with. The primary display's page names the scheme
  the desktop follows (`color_scheme` in its `SETTINGS`, sanitized against `light`, `dark`, and `off`): it chooses
  between the desktop's own Light and Dark colors, written into the session user's desktop configuration while that
  configuration lets it, and no byte of the page's reaches the file.
- Under `--desktop` the shell is also the session's notification server (`crates/selkies-desktop/src/notify.rs`):
  `org.freedesktop.Notifications` on the session bus, taken only while no other process owns that name. Any
  process of the session user's bus may call `Notify`, `CloseNotification`, `GetCapabilities`, and
  `GetServerInformation`, and every one hears the `NotificationClosed` and `ActionInvoked` signals. What a caller
  sends is bounded on the server's own thread before the shell draws it: texts are cut to a length (application
  name 64 characters, summary 256, body 2048 after its markup is stripped to text), actions to eight, the hints
  are read as typed fields with every other key skipped, an `image-data` hint is dropped unless its sides are
  1 to 1024, its samples 8 bits, its channels 3 or 4, and its rows fit the bytes sent, an `image-path` or icon
  path is a file the session user can read of at most 16 MiB, decoded under the image crate's allocation limits,
  a `desktop-entry` hint naming a path is ignored, every image is shrunk to 128 pixels, and the shell keeps at
  most 64 notifications, closing the oldest. A caller can show text and an image on the user's screen and learn
  when the user invoked one of its actions; nothing it sends is run, opened, or written.
- Under `--desktop` with its tray on, the shell is also the session's system tray watcher and host
  (`crates/selkies-desktop/src/sni.rs`): `org.kde.StatusNotifierWatcher` on the session bus, taken only while no
  other process owns that name. Any process of the session user's bus may call `RegisterStatusNotifierItem` and
  `RegisterStatusNotifierHost`, read the registered items, and hear the registration signals. The shell then calls
  the registering connection back: `GetAll` on its item, `AboutToShow`, `GetLayout`, and `Event` on its
  `com.canonical.dbusmenu` menu, and `Activate`, `SecondaryActivate`, `ContextMenu`, and `Scroll` on the user's
  clicks, each on a worker thread under a five-second method timeout, so an item that never answers holds up no
  other part of the shell. What an item sends is bounded before the shell draws it: at most 64 items, titles,
  tooltips, and labels cut to 128 characters, properties and menu entries read as typed values with any of another
  type dropped, an `IconPixmap` taken only with sides of 1 to 512 and bytes that cover them, an icon in the item's
  own `IconThemePath` read only as a regular PNG or SVG file of at most 16 MiB and decoded on the worker, an icon
  name with a path ignored, and a menu cut to 512 entries and eight levels. An item can show an icon, a tooltip,
  and a menu on the user's bar and learn which entry the user chose; nothing it sends is run or written.
- Under `--pelorus` (`crates/selkies/src/pelorus.rs` and `pelorus/`, the `pelorus` crate's accessibility-bus reader
  and the shell's description it reads from the desktop shell's control socket, the dashboard's `src/pelorus`): routes under `/api/pelorus` that every credential short of the controller's is refused, in secure mode a
  controller's session token or the master token as on every other API route, and every write from another site's
  page is refused whatever it carries (the desktop as text, the agent's tools, `run`, `models`, `models/names`,
  `session`); the page itself is static under `/pelorus/`. A run hands
  the model the session user's reach: input through Computer Use, and the `shell` tool and the `apps` tool where
  `--command-enabled` allows it (`pelorus/apps.rs`: the apps panel's jobs on the panel's own queue and rules, an
  install only of a name the catalog lists), so what the model reads on screen is untrusted input steering the session user's own power; a model
  that is talked into acting is the session user acting, never more. A saved configuration's endpoint is an
  address the server fetches for the controller who saved it, which a locked `--pelorus` (`true|locked`) refuses
  along with every change to the model; a stored key, the server's own or one kept from the interface, goes only
  to the provider and endpoint it was stored with, so a model listing naming another address runs on the key it
  sends or on none (`configs.rs`, `probe`). Keys: `--pelorus-api-key` from the settings; a key saved from the interface
  and kept on the server, in `~/.config/selkies/pelorus.json` (mode 0600, so readable by the session user and by
  anything running as that user, the agent's own shell among them); or a key sealed by the browser that saved it,
  where that file holds only AES-GCM ciphertext under a non-extractable Web Crypto key kept in that browser's
  IndexedDB (`keys.ts`), and the browser sends the opened key with each run and model listing, used for that request
  alone and never written (`configs.rs`, `opened`). No listing returns a kept key. Sealing keeps the key from a
  reader of the file and its copies; it is no defense against whoever controls the server, which receives every key
  a run is sent and serves the page that opens them.
- Under `--pelorus-mcp` as well (off by default; `pelorus/mcp.rs`, `credentials.rs`, `presence.rs`, on the `rmcp` crate's
  Streamable HTTP server): `/api/pelorus/mcp`, for agents that bring their own model. Its principal stands apart from
  the ladder, as the Computer Use token's holder does: a named credential a controller makes at `/api/pelorus/agents`
  (random 256 bits, shown once, its SHA-256 kept in `~/.config/selkies/pelorus-agents.json`, mode 0600), which opens
  that route and nothing else, while no principal of the ladder reaches the route. The gate holds each request to the
  `Origin` rule and then to the credential, and to what the credential was made under: a session token that is still
  a controller's, the same master token, or a server that still has no login. A credential that may look reads the
  desktop as text, and as pictures where it was made with them, whatever its address asks for; one that may act holds what a run of the agent
  above does, the `shell` tool under `--command-enabled` alone. An agent that acts can therefore reach what the
  session user can, the file of credentials among it, which the server reads once as it starts. Requests are bounded
  (1 MiB that arrives within a minute, 8 at once and 20 a second of one agent, 32 at once of all; one question waiting
  of one agent and 4 of all, five asked at once and then one a minute), no state but a question is kept between them,
  and a call ends as its credential is revoked, a command with all it runs. A person's pointer and keyboard come
  first, and a controller's page pauses or stops every agent (`agent,` in `input/authority.rs`). An agent that may act
  puts questions to the controllers' pages (`questions.rs`): its text is untrusted, held to one line of 240 characters
  without control and direction characters, shown as plain text apart from Selkies' own, and answered by two buttons
  of the page alone (`agent,yes,<id>`, `agent,no,<id>`), never by text, so no secret passes through it; a viewer is
  neither told of a question nor may answer one. Giving way, the pause, the stop, and the questions are for a person who
  shares the desktop with an agent that means well, not a boundary against one that acts through a shell it was given.
- Local input: other accounts on the same host, through sockets and directories under `/tmp` and
  `$XDG_RUNTIME_DIR` (interposers, CUPS, X11, Wayland, PulseAudio, D-Bus), and through a file-manager directory they
  can write (planted names, FIFOs, set-ID files). `selkies session` keeps the session bus and the system bus it
  starts, and its PulseAudio socket, which asks for no cookie, in a runtime directory of mode 0700 from the moment it
  exists, whatever the umask (`--runtime-dir` makes the one it names so), so that directory's mode is their access
  control; under `--host` the session joins the host's buses and sound server instead and starts none of these.
  `selkies` run with no arguments serves the user's own desktop and home on `localhost:8080`, as that user
  (`commands/standalone.rs`); every local account reaches the loopback addresses, so the login stays on, and the
  program carries no password of its own: it refuses to start until the user sets one, as the server does.
  `--basic-auth-password-file` reads the password from a file at startup, so it is in neither the environment nor
  the command line another local account can read; the file's own mode is its access control. The single-file
  executable (`commands/carried.rs`) has no run path, since one would name a directory beside wherever the file was
  put. It unpacks its bundle and executes the server there only in a directory, and one within it, that the user owns
  and no one else can write to, in the state home or, where programs cannot run from there, the temporary directory;
  the tree is renamed into place whole, and its server has to match its SHA-256 digest before that. The screen is no account's to map: Xvfb starts without `-shmem`, whose
  segment any local account could read and write, and shares its framebuffer (`SELKIES-FRAMEBUFFER`) only with a
  local X client that may read the root, read-only.

- On Windows an access control list is a file's owner and mode (`crates/selkies-winsec`). What Selkies keeps, the
  certificate with its key, the print spool, and the saved display layout, is in `%LOCALAPPDATA%\Selkies`, whose list
  is its own and lets in the user, SYSTEM, and the Administrators alone; a folder of that name another account made is
  refused. A file with a secret in it (`settings::SECRET_FILES`: the password file, the tokens file, the TLS key, and
  the RTC configuration file) any other account may read, change, or owns, and a certificate one may change or owns, is
  refused, all but the RTC configuration file through the handle it is then read from; `service install` refuses such a
  file that more than one user, or a group, may read.
- `selkies service` (`crates/selkies/src/commands/service.rs`) and the helper below are the parts of Selkies that run as
  LocalSystem, on Windows. The service opens no socket or pipe and reads nothing a client or a user writes: it takes
  the token of the user in the active session, starts the server with it, and ends the server through a job object. Of
  LocalSystem's privileges it keeps the three that takes, and the helper has no others. `service install` refuses a program an account without administrator
  rights could exchange, and among the arguments, which every account may read, a secret, an address that may carry one,
  and what no setting takes, the names resolved as the server resolves them. The server's reach is its
  user's, as without the service; code that gives a client's bytes to the service is a defect.
- The privacy screen of Windows (`privacy_screen`, off by default, the operator's alone; `display/privacy_win.rs`) covers
  the host's monitors and drops its keyboard and mouse while a page streams. It keeps a bystander from reading along; it
  is no boundary against one who can restart the machine, unplug it, or attach a touchscreen. What Windows puts above
  every window shows over it (the lock screen, prompts, the Start menu, notifications), and no page can turn it on or
  off. A server that ends and leaves the host dark or deaf is a defect.
- The camera of a Windows 11 host (`crates/selkies-camera`) is a library Windows loads into its Camera Frame Server,
  which runs as LocalService in session 0, and into that service's monitor. Only the installer registers it, where an
  administrator asked for it, from the folder administrators alone write. It opens no file and no registry key and
  serves nothing. What it is told, the attributes of a camera, any user may set: it takes a pipe's name of 32
  hexadecimal digits and puts it behind a fixed prefix of this machine, lets the server learn who calls and not act as
  the caller, and refuses a pipe that is not of the account named. The four pipes a server makes for it are each the
  first and only instance of a random name and let in LocalService and SYSTEM, which guards the pictures. The library
  says first which camera it was loaded for, by the symbolic link Windows gives each camera and writes itself, and the
  server sends pictures to the library of its own camera alone, compared once Windows has told it that camera's link
  (`wire.rs`). Pictures go one way, each message exactly as long as the size agreed on makes it (`picture.rs`). The
  camera is the server's user's alone (`MFVirtualCameraAccess_CurrentUser`): that Windows opens it, by its link too,
  for no program of another user is assumed, and a picture that reaches one through the server or the library is a
  defect. A path, a length, or an index of either side that reaches memory or another object unchecked is a defect,
  and so is a panic in the library, which would end every camera of the machine.
- Selkies' own gamepad driver (`crates/selkies-pads`) is in a build with the feature `gamepad-driver` alone, which no
  release is. It runs as LocalService in Windows' host for user-mode drivers, where an administrator installed it (`selkies pads install`, `crates/selkies/src/commands/pads.rs`); no code of Selkies runs
  in the kernel, and no certificate is put into Windows' store. Its one entry point is the device interface
  `{5b1c6a0e-93d7-4e0b-8f1b-6c2c4d0f7a31}`, whose list, held to every name below the device too, lets in SYSTEM, the
  driver host, and the one account whose server makes gamepads, since a gamepad reaches the session at the console whoever plugged it in. That account may send four
  requests of a fixed size: it names one of two gamepads and never a descriptor, so it can make no keyboard, and reaches
  only the gamepads of the handle it holds, which go with it. Every program of the session may send reports to a gamepad
  that is there. All of these bytes are read in safe Rust (`src/lib.rs`, `xbox.rs`, `dualshock4.rs`; fuzzed by
  `gamepad_driver`), and the C code around it (`driver/driver.c`) takes no index or length from them. A pad left behind
  by a server that ended, another account let in, and a crash of the host are defects.
- The printer of Windows (`selkies printer install`, `crates/selkies/src/commands/printer.rs`) is made by an administrator
  for one user, from the driver Windows has. Its port is a file in that user's print spool, which the spooler writes with
  the rights of whoever prints, and with those of SYSTEM where it was started again while a document waited. The path is
  taken from Windows' own list of profiles, never from the environment, and refused where a link leads out of the
  profile; a link laid there later is the spooler's to refuse. The printer's list lets in that user, SYSTEM, and the
  Administrators. Another account that can read a printed document, a port outside the profile it is made for, and a
  printer or port that outlives the product are defects.
- ViGEmBus, which makes the gamepads on Windows where `gamepad_driver` names it, is an unmaintained kernel driver: a
  weakness in it is one of the whole machine, and none will be fixed. So the server is never the reason it is there or
  is used: it brings none, opens it for the operator's setting alone, which no page changes, and a build that uses one
  because it is installed is defective. What a client sends reaches it as reports of a fixed size
  (`gamepad/vigem.rs`), and no answer of its is used as an index or a length (`vendor/vigemclient`).
- The secure-desktop helper (`crates/selkies/src/secure_desktop`) is started by the service beside its server only where
  the service's own arguments turn `secure_desktop` on, which an administrator sets and neither the user's environment
  nor a client does. It runs as SYSTEM in the server's session and reads no network. Its one entry point is the named pipe
  `\\.\pipe\selkies-secure-desktop-<session>`: made as the first and only instance, for this machine alone, with a
  list of SYSTEM and the server's user, and closed at once to a process other than the server the service started. It
  takes messages of one fixed size (`wire.rs`, fuzzed), each held to its ranges or the end of the connection, and none
  names a path or a program or carries text of a client's. `guard.rs` lets input in and pictures out only while the
  input is on the desktop `Winlogon`, looked at before every batch; keys and buttons down are released on that desktop
  and pictures end as it goes. Pictures lie in memory without a name whose list is SYSTEM's, and the server's handles only read it and signal.
  Ctrl+Alt+Del goes on to the service as one byte, the only one its pipe to the service carries and that pipe not its
  output, any other ending the helper. In a Remote Desktop session, which the service's call does not reach, the helper
  presses it itself. It goes at most every two seconds, pressed or refused, from a controller alone, and is in the
  Application log; the policy it needs is set for the call only where no administrator configured one. The server
  speaks only to a pipe SYSTEM owns, and lets its owner identify and not impersonate it.
  So a server an attacker took over has what the person at the keyboard has and no more: it sees and answers prompts for
  administrator rights and the lock screen, which with an administrator's session is a way to administrator rights,
  and is why this is off by default. Any program of the signed-in user is such an attacker: it has the server's own
  account and integrity, steers its environment and files, and so can raise a prompt and approve it with no page and no
  password. With the setting on, UAC is no boundary between that user's programs and administrator rights where the user
  is an administrator, which `docs/windows.md` and the setting's help say. The service gives the server's process a list
  of SYSTEM's that keeps the user's programs from its memory and handles, which raises the cost and is no boundary: its
  threads and what it reads stay the user's. More than that, input to the user's own desktop through the helper among
  it, is a defect. Another local account reaches nothing: at most it takes the pipe's name first, and nothing is shown.


## Unified Pure-Rust UI, Native Clients, and Seamless WM Boundaries

These rules extend and harden the threat model across the pure-Rust UI, native multi-platform clients, file-driven
presets, OS integration handlers, and Seamless window-management protocol. None of them loosens any server principal,
route, verb, or confinement boundary above.

- **Web UI coexistence and WASM frontend (`crates/selkies-ui`, `crates/selkies-ui-wasm`)**:
  - The opt-in Rust WASM UI runs over `web/selkies-web-core` inside the same browser origin, authentication, and token
    boundaries as `web/selkies-dashboard`.
  - Selection between legacy `web/selkies-dashboard` and opt-in `crates/selkies-ui-wasm`, the default Rust shell
    (`tactile`, `aura`, `vector01`, `pulse`), and the allowed shells list are operator-controlled server settings. There
    is no client-triggered runtime hot-swap between legacy and Rust frontends, and a single allowed shell disables
    shell switching.
- **Native client and `selkies-sealskin` (`crates/selkies-client-core`, `crates/selkies-sealskin`, `crates/selkies-app`,
  `crates/selkies-client`)**:
  - Every remote or external input entering the native client (video, audio, and control frames from a Selkies server;
    WebRTC signaling and media packets; SealSkin JSON responses and catalog icons; and QR pairing payloads) is untrusted
    and must be strictly bounds-checked (byte lengths, image dimensions, allocation caps, and schema/UTF-8 validation)
    before decoding, rasterizing, or acting on it.
  - SealSkin Key-File E2EE v2 (RSA-OAEP and ML-KEM-768) enforces cryptographic downgrade pinning: once a server or
    identity is pinned to E2EE v2, any attempt to silently fall back to v1 or unencrypted transport is rejected.
  - TLS verification defaults to WebPKI roots. Self-signed or private certificates are accepted only through explicit
    user-confirmed Trust-On-First-Use (TOFU) certificate fingerprint pinning; silent insecure verification skips are
    forbidden.
  - Secrets, Application Keys, E2EE private keys, session tokens, and TOFU pin material are stored solely in the
    platform OS keychain or confined user configuration files (mode 0600 on Unix) and are never written to logs at any
    level.
  - SealSkin administrative capabilities stay in the SealSkin web application and are excluded from `selkies-sealskin`
    and the native client.
- **File-driven UI presets (`PresetCatalog` and `/api/ui/presets`)**:
  - Preset catalog files are strictly bounded to `256 KiB` before parsing and validated against a strict schema
    (allowed preset IDs, bounded numeric parameters, and bounded string lengths). Malformed, unknown, or oversized
    catalogs fail closed to bounded placeholder defaults.
  - When served by the Selkies server at `/api/ui/presets`, the route is read-only `Access::Viewer` (declared through
    `http::access::Routes` and documented in `BELOW_CONTROLLER` in `http/route_tests.rs`). The server reads only the
    operator-configured preset file path (never a client-supplied path or query override) via confined descriptor I/O.
- **Opt-in OS URL and MIME handlers**:
  - Custom URL schemes and file/MIME associations on desktop and mobile operating systems are registered only upon
    explicit user opt-in, never silently on install or startup.
  - URLs and file paths delivered by the OS are untrusted inputs: handlers must never execute local shell commands or
    spawn arbitrary programs from remote URLs or files, and must pass them strictly as validated data arguments to
    authenticated SealSkin or Selkies APIs.
- **Seamless WM protocol (`selkies-wm` and desktop native clients)**:
  - All window mutation verbs (`wm_mode`, `wm_activate`, `wm_geometry`, `wm_state`, `wm_close`, `wm_raise`) must be
    registered in `input::authority::VERBS` as `Need::Controller` with `drives_session: true`. The pinned
    `Need::Viewer` and `Need::Collaborator` verb sets are never widened for window management.
  - Client-supplied `WindowId` values are validated against active session windows (unknown or out-of-session IDs are
    refused with no side effects), and geometry rectangles (`x`, `y`, `width`, `height`) are checked against arithmetic
    overflow and strictly clamped to the session display bounds before reaching `selkies-wm` or the compositor.
  - Cached window icons served to clients are size-bounded in bytes and dimensions and opened exclusively through
    confined descriptors (`FileRoot::pin` / `Pinned`), never raw path lookups.
  - On Linux, Windows, and macOS desktops, Seamless mode runs as a maximized transparent click-through overlay per
    monitor driven by frame-attached Y-X banded chop masks (`FRAME_CHOP` on `0x04`/`0x03`, strictly bounded to 32 KiB,
    4096 bands, 8192 disjoint rectangles, and canonical strictly-sorted coordinates) plus optional `panel_edge`
    placement (`top`/`bottom` allow-listed before reaching `selkies-desktop` IPC). Legacy per-window carving enforces
    client-side caps on window count, dimensions, and placement. Mobile targets omit Seamless mode.

## Components that matter most / least
- Most: authentication and role checks (a viewer or slot token must never reach input, files, the clipboard, window
  mutation verbs, or another role; a route takes the credentials its registration declares whatever its path, a request
  that presents none is anonymous and never a controller, and a handler acting for a controller takes the gate's grant;
  the limits of controllers and viewers, `places.rs`, lower a connection's role or refuse it and never raise one. The ids
  by which a page is known again are its own word, so the limits are no boundary between holders of one credential who
  work together);
  the parsers of remote bytes in `crates/selkies-rtc` (one packet must not stall a tokio worker or a
  task every client depends on); native decoder and FFI memory safety, RED bounds, Computer-Use token checks, and
  peer-controlled sizes in pixelflux and pcmflux; the interposers' C code; file upload and download confinement:
  the paths the file routes take (the file manager's, a recording's, a printed document's, a catalog icon's) resolve
  through `FileRoot` (`crates/selkies-confine`) to a `Confined` path under their root, what a route serves, lists, takes,

@@CLIENT@@
  or records into is opened from it by descriptor (`FileRoot::pin`, `pin_parent`, `open_dir_fd`) and never looked
  up by name again, so a link swapped in after the check cannot lead it out, and on Windows a link that leads to
  another machine, which following it would log the user in to, is refused by what it says before anything follows it
  (`stays_here`); a recording creates each of its files
  new (`O_EXCL`) there, at the first free name where the one asked for is taken, so it writes over no file, a start
  that then fails included, and a name a request gives it (`/api/recording`, `/record_start`) ends in `.mp4`; a
  recording's audio socket is `PIXELFLUX_RECORD_AUDIO` or the caller's argument, never a request's (`/record_start`
  ignores an `audio_socket` in its body); `crates/selkies/clippy.toml`
  refuses a raw path write or a program start in the modules that handle requests unless an `#[expect]` there says
  why; and in the native client stack (`crates/selkies-client-core`, `crates/selkies-sealskin`, `crates/selkies-app`),
  untrusted remote-input bounds checks, WebPKI/TOFU TLS verification, SealSkin Key-File E2EE v2 downgrade pinning,
  secret storage isolation, and command-free OS URL/MIME handlers.
- In scope but lower: the web client (origin checks on `postMessage`, token handling), CI workflows and release
  scripts, and what the images download at build time outside a signed apt repository: the desktop image takes the
  proot-apps release checked against the digest GitHub records for it.
- In scope but lower, too: the `selkies-desktop` shell (`crates/selkies-desktop`), its own process the server
  starts under `--desktop`, whose control socket sits in the session's `$XDG_RUNTIME_DIR` and whose file manager
  decodes images and scans directories under the session user's home; it is kept out of the stream's process for
  that reason. Besides the commands a session user's `selkies-desktop --menu` and the like send it, the window
  manager writes one there itself, `bar-attached`, a list of display corners each with a flag (`ipc.rs`,
  `parse_bar_edges`): a word that does not read is skipped, and what reads only moves the bars of the displays it
  names. One command is answered: `describe`, which returns every control the shell shows (its menus' entries, the
  file names in its file manager's view, its text fields' contents) as JSON on the same connection, what any process
  of the session user could read off the screen; under `--pelorus` the server sends it and reads the answer, from
  whatever process holds the socket, as untrusted as the screen's text, cut to 4 MiB and 800 ms
  (`pelorus/surfaces.rs`). The other way, the shell writes where its desktop icons stand to `$XDG_RUNTIME_DIR/selkies-desktop/icons`,
  which the window manager reads on a click over the desktop (`selkies-draw/src/desktop_icons.rs`): a line that
  does not read is skipped, and what reads only decides whether that click also runs the root's bindings. Its settings layer an image's `/etc/xdg/selkies-desktop/config` under the user's file and the
  `SELKIES_DESKTOP_<KEY>` environment over both; the `terminals`, `run_command`, and `settings` keys only leave
  entries out of its menus and its launcher, which the session user can still get around by running a program
  any other way, so an image that must keep a user from a terminal removes the binaries' permissions as well.
- In scope but lower, as well: the TURN REST credential service (`crates/selkies-turn-rest`, the `turn-rest`
  image), a process and a listener of its own (port 8008) that no desktop runs. Its one route answers any peer
  that reaches it with a time-limited TURN credential, or, with `TURN_API_KEY` set, only a request carrying that
  key (compared in constant time). It holds the TURN server's shared secret, which no response carries; a request
  chooses only the user name, the transport, and the TLS flag of the credential, never the relay or the lifetime,
  and its body is read up to 1 MiB. Without a key it mints for whoever reaches it, by design: such a deployment
  keeps it on a private network or behind a proxy.
- Out of scope: `website/`, `docs/`, `infra/`, and the prebuilt third-party wheels and patches in `addons/base`.

## How to exercise it
- `cargo test --workspace` runs the server's own tests in process, and they show how to drive the token table
  (`http/tokens.rs`), the auth gate and the routes over a real loopback listener (`http/route_tests.rs`), the file
  routes' confinement (`files/route_tests.rs`), and the input dispatcher and its authority (`input/tests.rs`). It
  builds pixelflux and pcmflux, so it needs the native libraries they build against (the packages
  `scripts/ci/server-build-deps.sh` installs). Six tests need a network interface besides loopback and fail without
  one, as in a container started with `--network none`: the two ICE topology tests in
  `crates/selkies-rtc/src/ice/tests.rs` for their host candidates, the mDNS test in `ice/mdns.rs` beside them, and
  the three tests in `crates/selkies/src/webrtc/tests.rs` that hold a peer gathering against a silent STUN server.
- The access rules have generated tests to start a reproducer from: in `http/route_tests.rs`,
  `every_declared_route_answers_every_credential_as_declared` (every declared route, each credential, every auth
  mode, through the real gate) and `BELOW_CONTROLLER` (every route declared short of a controller's, with why); in
  `input/authority.rs`, `every_entry_is_enforced_for_every_sender` and the pinned viewer and collaborator sets; and
  `files::confine::seam`, which swaps a name between the confinement's check and the act that follows it
  (`files/route_tests.rs`, `a_name_swapped_after_the_check_is_not_followed`).
- `cargo xtask suites --tier unit` runs offline from the source tree, as the unprivileged `tester` user the image
  creates, since some suites check that permission errors are handled; the unit tier's audits
  (`tests/tools/*_audit.ts`, run by `node`) drive the web client's modules and the interposers (`tests/tools` builds
  a uinput shim and a V4L2 probe).
- The parsers of what a WebRTC peer sends can be called directly from `crates/selkies-rtc`: `ice::stun::parse`,
  `rtp::RtpPacket::parse` and `rtp::RtcpPacket::parse`, `sctp::Sctp::handle_packet`, `sdp::SessionDescription::parse`.
  `crates/selkies-rtc/fuzz` drives each the way the server does (`cargo fuzz run
  dtls|mdns|rtp|sctp|sdp|signaling|srtp|stun|turn` on a nightly toolchain, seeds in `fuzz/seeds/<target>`).
- The scanner also runs pixelflux with `--features python` and with `--no-default-features --features openh264`,
  and pcmflux with `--features python`. The pixelflux suites cover SPS/webcam decoding, Computer-Use requests, and
  VA-API through a pure-Rust mock driver; pcmflux covers RED parsing and Ogg page construction and round trips.
  GPU, render-node, encoder-device, and physical sound-server tests remain `#[ignore]` without their hardware.
  `crates/pixelflux/fuzz` drives the SPS reads, the frame-kind reads the webcam uplink runs on a client's
  bitstream, the messages of a client's MIDI devices, and what a VNC server sends (`sps`, `keyframe`, `midi`,
  `vnc`), `crates/selkies/fuzz` the window of an upload on credit (`credit`), the messages a page sends over
  WebTransport (`webtransport_frame`), and what the server sends the secure-desktop helper of Windows
  (`secure_desktop`), and `crates/pcmflux/fuzz` drives RED, beside the WebRTC targets. QUIC and HTTP/3 are parsed by
  `quinn-proto` and `web-transport-proto`, not here, so they have no target of their own.
- The full server needs a display, PulseAudio and a GPU or software encoder; reproducers that need no display are
  preferred.

## How you rate severity
- Critical: an unauthenticated peer gains input, files, the clipboard, or code execution on a deployment with
  authentication on; memory corruption in the C interposers that a remote or other local user controls; local command
  execution in the native client triggered by a remote URL, MIME payload, QR payload, or server message.
- High: escalation between roles (viewer or slot token to input, files, the clipboard, or Seamless WM mutation verbs;
  any token to the master token's powers); one message or packet from an unauthenticated or viewer peer that blocks a
  tokio worker or a task every client depends on for seconds or more, repeatably; a cross-origin page that injects
  input or reads the stream or a token; a TLS certificate verification bypass or silent SealSkin Key-File E2EE v2
  downgrade in the native client.
- Medium: another local account reaching the session through shared sockets or directories; resource exhaustion
  that needs an authenticated session or is bounded; secrets in logs at INFO or above; mutable unverified fetches in
  release builds.
- Low: secrets in DEBUG logs; hardening without a demonstrated crossing.

## Anything to leave alone
- A controller can do whatever the desktop user can: that is the product. Shell commands from the client
  (`command_enabled`, off by default) are a feature when the operator turns them on, and so are the apps panel's
  requests under the same setting (the `apps,<json>` verb, controller-only and held to secure mode's input token
  like `cmd`: `input/handler.rs` `apps_request`, `session_screens/app_jobs.rs`). Those name an operation and an
  application and never a command line: the name is checked against what the runner takes as one application
  (`valid_app_name`, never `all` or an option) and passed to `selkies-proot` as an argument, a launch as well as a
  job, so no app name reaches a shell; every page of the session is told each job's output. The catalog they are
  listed from is the operator's (`--apps-catalog`): a URL the page and, for Pelorus, the server fetch, or a file
  the server serves under `/api/apps/` behind the session's login, icons only from the `img/` directory beside it
  (`files/apps.rs` `icon_path`).
- The artwork of what plays is fetched from whatever host the player names, the local network's included: the
  session's applications reach the same ones by themselves, and neither the address nor the outcome is told to
  whoever named it (`media/artwork.rs`, under the entry points above).
- With authentication turned off (no password, no tokens), any connector controls the desktop by design; operators
  front such deployments with their own proxy.
- On a GNOME host, Mutter keeps a copy of every selection and puts it in place when the program that copied it quits,
  without the `x-kde-passwordManagerHint` type that marked a password: that password then reads as plain text to every
  clipboard route over Mutter, a page's included. Over Mutter's own remote-desktop session it reads as nothing in the
  session that saw the password and in every session of Mutter's the host capture opens after it
  (`crates/pixelflux/src/wayland/mutterclip.rs`, `Owner`), and a password the page clears does not return; one copied
  and taken back while no page was connected is read at the next session, which only a fix in Mutter can close.
- The documented placeholder container password (`mypasswd`), which the base image sets for its operator to
  change, and the turn-rest addon's public openrelay secret are intentional; the `selkies` program itself carries
  no password.
- Reports should name the file and line, give a reproducer runnable against the source tree, and propose a patch.
