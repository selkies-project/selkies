---
title: Web Client and Dashboards
description: The bundled HTML5 client, the dashboard and its three layouts, the interface of the native client in the browser, the on-screen touch gamepad, and the settings that shape what the interface shows.
---

## Web Client

The HTML5 web client is compiled into the `selkies` executable in every package, image, and wheel, and served by the server on its one port, from memory and gzip-compressed; `selkies --version` names it on its second line. A deployment that serves a client of its own points [`web_root`](../settings.md) at a directory holding its `index.html`, which is then served in its place (on Windows its `monitors.html`, the page that brings the panels of the host's monitors along, where it has one). Its core, [`selkies-web-core`](https://github.com/selkies-project/selkies/tree/main/web/selkies-web-core), is the part that streams: it decodes the video with WebCodecs over WebSockets and WebTransport, and through the browser's own receiver over WebRTC, paints without a copy where the browser allows it, sends keyboard, pointer, touch, gamepad, and MIDI input, and carries the clipboard, file transfers, printing, and the microphone and webcam uplinks. It runs on Chromium, Firefox, and Safari, and everything a page can decode is measured on the page rather than assumed of the browser: an encoder the engine cannot play is greyed out in the menus, and a stream it cannot play is reported.

Over WebSockets a browser short of WebCodecs still gets the whole session. Where it has no video decoder the screen comes as striped JPEG, and where it has no WebCodecs audio (Safari before 26, Firefox before 130, and Firefox for Android) Opus is decoded for the speakers and encoded from the microphone by libopus compiled to WebAssembly, [libopus-wasm](https://github.com/openclaw/libopus-wasm). The web build ships it in `codecs/`, about 170 KB compressed, and only such a browser loads it; it needs `import()` in a worker, which Safari has from 15 and Firefox from 114. The webcam goes up as JPEG drawn on a canvas, and a browser that cannot capture the microphone into a 24 kHz context (Firefox before 148) captures it at its own rate and the client resamples it. WebRTC needs none of this: the browser's own media stack carries the sound and the camera.

The core is embeddable in any HTML5 page and is what a custom interface builds on, through `window` messaging; [Session Sharing](../usage.md#session-sharing) and [Secure Mode](../secure-mode.md) describe the URLs a page is opened with.

### Page ping

A still screen sends nothing, so a page that embeds the core can ask for a round trip. It posts `{type: 'pagePing', id}` to the core's window, from the same origin, and the core answers the window that posted it: `{type: 'pagePong', id, rtt_ms}` when the server's echo arrives, however late, or `{type: 'pagePong', id, error: 'closed'}` when there is no connection or it drops first. After a `closed`, ask again once the stream is back. With 64 pings unanswered, further ones are ignored.

The core sets no deadline; the asking page does. A busy page or a hidden tab can delay both that timer and the answer, so a page whose timer ran late should wait once more before it treats the connection as lost. An answer shows that the connection works and the server reads it, not that the desktop is being captured or drawn. A shared WebRTC viewer (`#shared`, `#player2` to `#player4`) handles no window messages, this one included.

## Dashboard

One dashboard ships with the client, [`selkies-dashboard`](https://github.com/selkies-project/selkies/tree/main/web/selkies-dashboard): React and TypeScript over the core's `window` messaging, with one set of panels (the video, screen, and audio settings, stats, shortcuts, clipboard, files, printing, apps, sharing, gamepads, and the media player, and on a virtual machine its power buttons) and the stream toggles for the display, audio, microphone, webcam, MIDI devices, and gamepad, painted by one of three layouts:

| Layout | `ui_layout` | What it draws |
| --- | --- | --- |
| Sidebar | `default` | A drawer on the left edge, opened by the handle there or by `Control + Shift + M`, with the toggles as a row of tiles and every panel as a section below |
| Toolbar | `wish` | A floating bar along the top edge, dragged where it suits, with the panels in its menus, the settings hanging under it as tabs, and the stats and gamepads as floating panels |
| Edge | `edge` | One round button docked on an edge of the window, the top right corner to begin with, its arrow pointing back into the window, away from where it sinks. It sinks half into its edge at rest, glowing from within in the logo's pink and purple while it does, and comes fully out for a hover, a keyboard focus, or a drag. A tap opens a fan of the toolbar's tools as round buttons on an arc around it (the settings hanging against it first, then the menu, which has the stream switches, then the stats, fullscreen, and the rest, ending with the layout toggle), each named by its tooltip. The buttons, like the panels, turn translucent with the translucency knob. The buttons sit in at most two rows of arcs facing into the window, on a phone as on a desktop: a half circle on an edge, a quarter in a corner, less in a narrow window, a single arc for a few buttons. When there are more buttons than two rows hold, as when a touch client adds its own, the last button of each page, the dots, turns to the next page. A drag carries it to the nearest edge, where it docks at the spot it was dropped (kept per browser). Dropped near a corner it snaps into the corner and tucks in diagonally, hiding behind both edges. While a mouse hovers it or the keyboard focuses it, a smaller button with the Selkies logo slides out beside it and opens the project's page. The stream's live figures (the status marks, the frame rate, the video rate, and the time a frame takes to the wire) ride top-center over the stream |

Every layout carries a toggle that steps to the next, beside the dark and light theme toggle, and the translucency knob, which turns the chrome and its panels see-through in four steps; both picks are kept per browser. The theme follows the browser's own light or dark preference, live, until the toggle picks one, and under the Selkies window manager the session's desktop and its applications follow the theme the primary display's page shows, until the desktop's user picks a scheme of their own in its settings (`--color-scheme` in the [Settings Reference](../settings.md) locks or turns that off). `--ui-layout` names the layout a page starts with, and listing one value alone locks it. A layout is a component that arranges the panels, so another is one entry in the dashboard's layout registry; the panels know nothing of where they are painted.

What the shipped interface *shows* is a server setting rather than a build: `--ui-title` and `--ui-show-logo` name and brand the dashboard's header, `--ui-app-name` names the installed app and the browser tab apart from it, `--ui-show-sidebar` and `--ui-show-core-buttons` drop the chrome or its device toggles entirely, and one `--ui-sidebar-show-<section>` flag per panel — video, screen, and audio settings, stats, shortcuts, clipboard, files, apps, sharing, gamepads, webcam, fullscreen, gaming mode, trackpad, keyboard button, soft buttons — hides just that one in any layout. These govern the page only: the capability behind a hidden control keeps working, so the feature's own setting (`--webcam-enabled`, `--file-transfers`, `--enable-sharing`) is what actually turns it off. The [Settings Reference](../settings.md#client-interface) lists them.

A deployment's own look goes further: `--ui-icon` names an image for the tab and the installed app, `--ui-unfocused-image` what covers the page while its window is in the background, for users who turn that on, and `--ui-show-connection-indicator=false` takes away the mark of a poor connection.

The apps panel is backed by [proot-apps](https://github.com/linuxserver/proot-apps) in the container images, which [Desktop Container](desktop-image.md) describes.

## The native client's interface in the browser

`--ui-rust=true` (`SELKIES_UI_RUST`) shows the page with the interface of the [native client](../client.md) in place of the dashboard. It is off by default. Where it cannot start, the dashboard comes up in its place. The streaming core under it is the same. It has five looks, `pulse`, `tactile`, `vector01`, `aura`, and `classic`: `--ui-rust-shell` lists those its user may change between, the first of them to start with, and a single one fixes it.

It has four quality presets of its own: Crisp, Balanced, Low Bandwidth, and Cinema. `--ui-presets-file` names a file with others in their place, 1 to 32 of them. Every field but `id` and `label` may be left out; `ten_bit` and `use_paint_over_quality` can be set as well. Where the file has a mistake, the log says so and the page has the built-in ones:

```json
{
  "version": 1,
  "presets": [
    {"id": "text", "label": "Text", "summary": "Sharp letters", "encoder": "h264enc", "crf": 18, "framerate": 60, "chroma_444": true},
    {"id": "slow", "label": "Slow line", "video_bitrate_kbps": 2000, "framerate": 30}
  ]
}
```

[Its architecture](../architecture/unified-client.md) is described for developers.

## Universal Touch Gamepad

The [Universal Touch Gamepad](https://github.com/selkies-project/selkies/tree/main/web/universal-touch-gamepad) is a TypeScript library that adds a customizable on-screen touch gamepad overlay to the web interface, toggled with `Control + Shift + G`. It intercepts `navigator.getGamepads()` to inject a virtual gamepad, making touch devices compatible with applications and games that expect the browser Gamepad API.
