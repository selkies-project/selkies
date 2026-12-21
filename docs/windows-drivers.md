---
title: Windows drivers
description: Optional virtual display, audio, pen, USB, and gamepad drivers and prerequisites for Selkies on Windows.
---

# Windows drivers

The Windows server drives capture, input, and clipboard through Win32 APIs that need no driver.
Audio needs a Windows audio endpoint; the other optional features below need a driver installed
on the machine that **hosts** the session. Nothing needs to be installed in the browser.

An existing signed virtual display or audio driver can be used instead of Selkies' custom driver
source. WDK, `devcon`, `InfVerif`, and driver test signing are only for developing the custom
kernel drivers from this repository, not for building or running the Selkies server, native
capture, ordinary keyboard/mouse or pen-as-mouse input, clipboard, and desktop audio.

Test-signing and disabling Secure Boot are not general deployment requirements. Use them only on a
machine explicitly set aside for driver development, or use a production-trusted signature. A
physical tablet/controller is only a validation device for the corresponding input-forwarding
feature; users do not need dedicated test hardware for ordinary streaming.

## Optional components at a glance

The **host** is the Windows machine running the streamed desktop. The **client** is the machine
holding the user's physical peripherals. An optional component is needed only for its named
feature, not for basic keyboard/mouse streaming, and its presence alone does not prove that a
feature is complete.

| Capability | Windows host component | Client component and state |
|---|---|---|
| Virtual gamepads | Signed [ViGEmBus](https://github.com/ViGEm/ViGEmBus/releases), using the standard rather than OEM interface | The browser's Gamepad API forwards events; no raw-device companion is required. This is not generic USB forwarding |
| Desktop audio and microphone playback | Any WASAPI render endpoint; [VB-CABLE](https://vb-audio.com/Cable/) can provide one on a headless host | A WASAPI loopback endpoint on the host is required; no additional client application |
| Virtual webcam | A DirectShow virtual-camera filter selected by the deployment | Browser camera permission is separate. The Windows publish step itself is not implemented and validated, so choosing a filter alone does not complete this feature |
| Virtual monitors | A working virtual display driver when no physical monitor is available | The browser can request a size, but arbitrary filling needs a driver that actually accepts that size. Selkies' own IDD code remains a scaffold, not an installable driver |
| Pen pressure / tablet | A signed Virtual HID Framework driver built from the optional Selkies Virtual Pen source | Browser pen events can be captured without a companion. This feature is deferred and falls back to mouse input without its host driver |
| Raw USB device forwarding | A compatible virtual USB host-controller backend integrated by Selkies USB Host | The planned **Selkies Device Link** companion and explicit user permission are required for each device. Host integration, companion, and real-device transfer are not complete |

Virtual gamepad buttons, microphone audio, pen samples, and ordinary keyboard/pointer input are
forwarded as application-level events. Raw USB forwarding instead requires actual device
enumeration, protocol replies, and a clean disconnect. Supporting the former does not imply
support for the latter.

## Virtual gamepads (ViGEmBus)

A client's gamepad is presented to Windows as an Xbox 360 controller. The server creates
one virtual controller per slot through the statically linked client library; the library
talks to the ViGEmBus kernel driver.

1. Install the **standard** ViGEmBus driver from <https://github.com/ViGEm/ViGEmBus/releases>.
   Use the signed installer matching the host's architecture and reboot when asked. OEM variants
   (for example an HP Omen branded ViGEmBus component) use a different device interface and the
   standard client library cannot connect to them.
2. Reboot if the installer requests it, then start a session. Each connected client gamepad
   appears in Device Manager as an Xbox 360 controller.
3. If a session was already running when the driver was installed, restart it.

Without the driver, gamepad slots report that no virtual controller came up and the rest of
the stream is unaffected. To check the controller, open a gamepad tester in the browser on
the host and move a stick.

The client library itself is statically linked into the server from the vendored
[ViGEmClient](https://github.com/nefarius/ViGEmClient) source (`crates/selkies/vendor/vigemclient`,
built by `crates/selkies/build.rs`), so the driver above is the only prerequisite to install.
On the development laptop the four slots come up ready and enumerate as Xbox 360 controllers.
A physical pad in the browser drives its slot — sticks, triggers, and buttons verified
against the virtual controller's XInput state — and vibration a game sets on the virtual
controller is relayed back to the driving client.

## Desktop audio (virtual sound card)

Desktop audio is WASAPI loopback of the default multimedia **render** endpoint: Selkies captures
what that endpoint plays. A physical sound device works without another driver. A headless VM
often has no sound hardware and therefore no endpoint, even while `Audiosrv` and
`AudioEndpointBuilder` are running; capture then reports `no default WASAPI endpoint` with
HRESULT `0x80070490`.

For such a host, install [VB-CABLE](https://vb-audio.com/Cable/) as an administrator. Extract the
package and run its x64 setup; `-i -h` performs the unattended installation:

```powershell
Start-Process .\VBCABLE_Setup_x64.exe -ArgumentList '-i', '-h' -Wait -Verb RunAs
```

Restart Windows when the installer requests it, then make **CABLE Input** the default playback
device. Applications send their output to CABLE Input, and Selkies captures that render stream
through WASAPI loopback. Keep `--audio-enabled true`; the independent `--microphone-enabled`
setting does not disable desktop audio.

`--audio-device-name` / `SELKIES_AUDIO_DEVICE_NAME` can select a WASAPI **endpoint ID** instead of
the default. A value that does not resolve as an endpoint ID falls back to the default endpoint.
The Linux default `output.monitor` therefore needs no special handling on Windows.

Verify in the server log that capture reports `WASAPI capture open` after a client requests audio;
`AUDIO_STARTED` and a nonzero stream of binary audio messages verify the complete client path.

## Microphone playback

The server plays a client's microphone into a Windows render endpoint. Any installed endpoint
works, including the virtual sound card above: the microphone plays to CABLE Input and applications
record from CABLE Output. Enable microphone forwarding separately with `--microphone-enabled true`.

## Virtual webcam

The webcam uplink writes encoded frames into a virtual camera. On Windows this needs a
DirectShow virtual camera filter installed on the host; applications then select the virtual
camera as their capture device. The filter is a deployment choice — a virtual-camera driver
that exposes a documented capture interface can be fed from the uplink's decoded frames.
Without one, the uplink reports that no camera device was created.

The server's ring and decode path work on Windows; only the final publish step depends on
which filter is installed.

## Printing

Printing watches the session's spool directory for whole PDF documents and hands them to the
browser through `/api/print/{name}`. On Windows, a virtual PDF printer or a print-to-file port
must write completed documents into that directory; the watcher then announces them exactly as
the Linux path does. The watcher itself needs no driver — it uses `ReadDirectoryChangesW` — but
without a printer writing into the spool there is nothing to announce.

## Virtual monitors

A headless Windows host needs a virtual display driver to offer monitors. Install one that
creates plug-and-play displays; the server then captures the outputs it finds. No driver is
needed for a host with physical displays. An interface scaffold for a Selkies indirect display
driver is in [`addons/virtual-monitor`](https://github.com/selkies-project/selkies/tree/main/addons/virtual-monitor); it is a design
starting point, not a built or signed driver.

The supported virtual-display driver is the open-source
[Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (MIT,
Microsoft-signed packages): install it separately - Selkies never installs or bundles a
display driver - and configure its modes in its `vdd_settings.xml`, restarting the driver
from its control app after changing the list. Current releases (26.12.3 and later) can
generate modes from an EDID profile: place the profile at
`C:\VirtualDisplayDriver\EDID\monitor_profile.xml` (for example the repository's
`monitor_profile.xml`) and choose **EDID profile** as the Display Manager's mode source; the
dialog reads the profile's modes, writes them into the driver's resolution list (preferring
1920x1080 as the default mode), clears the driver's global refresh-rate list so the modes are
not multiplied past its limit, and reloads the driver. Older settings without the EDID sections
keep the manual resolution list. Set its
monitor count (`<monitors><count>2</count>`) to expose a second monitor for the dashboard's
**Add Screen +** button; the second page captures the second Windows monitor and places a
dynamic VDD output at the requested side.
Selkies identifies its outputs by the adapter
hardware id `Root\MttVDD`; a browser resize on such an output applies an advertised mode
transiently (Win32 verifies the realized size, and Windows restores the prior mode when the
session exits), snapping to the nearest advertised mode the viewport fits. When a client
connects, the server makes the virtual display the primary output automatically (and restores
the prior layout when the last client leaves), so the primary-resize path drives it without
naming it primary by hand. Physical outputs are never browser-resized or repositioned, and
displays from other drivers are captured but not mode-set.

The display agent ([`crates/selkies-display-agent`](https://github.com/selkies-project/selkies/blob/main/crates/selkies-display-agent/src/lib.rs)) makes the
virtual display the session desktop and switches Windows between extend and duplicate
topologies: `selkies-display-agent use-virtual` snapshots the layout once and promotes the
`Root\MttVDD` output to primary (one CCD `SetDisplayConfig` apply shifting the other sources), `restore` puts
the saved primary and positions back and reapplies each dynamic output's saved mode, and `serve` answers the
same commands on `\\.\pipe\selkies-display-agent` (`send <cmd>` talks to it). The snapshot is one text file
(`--state`, default under `%ProgramData%\Selkies`). The server calls the agent automatically when a client
connects and restores the saved layout when the last client leaves; where the server process itself lacks
display-change rights, run `selkies-display-agent serve` elevated in the interactive session and the server
falls back to its pipe. On the development laptop the promote/restore/pipe cycle is validated against the
installed driver below, physical layout restored exactly.

On the development laptop, driver 26.12.3.103 from the signed
`VirtualDisplayDriver-x64.Driver.Only.zip` is installed: its output enumerates as
`Root\MttVDD`, and a transient advertised-mode set through this path realized and restored
with the physical primary untouched (the ignored test
`a_virtual_display_driver_output_accepts_and_restores_a_transient_mode` in
`crates/selkies/src/display/win32_display.rs`).

The Alluno VDD broker is not used. Its reviewed reference package, **Alluno VDD v1.0.1.2**
(revision `97670fd2e97548fc1b5fa426de8e805ed34515cc`, `alluno-vdd.zip` SHA-256
`0ac6e8fdc7b109194288452ad8170ad223ac9d3e2501d85ef9bebd0f6bf298f3`), carries embedded
signatures from a self-signed `CN=Alluno` certificate (thumbprint
`10EDD06353BED8AAA8AE404F5A533D9624BC2CD0`) whose chain terminates in an untrusted root.
Selkies does not depend on that package, install its driver or certificate, or change a trust
store or signing mode for it, and its mode-update behavior has not been validated.

On any other output — physical, or a driver Selkies does not identify — a browser resize
keeps the current mode and the client shows the whole picture letterboxed or pillarboxed
rather than cropping or distorting it. Exact filling on every viewport requires a driver
that accepts the requested dimensions themselves, validated on the deployment's hardware;
a fixed advertised mode list can only snap.

## Pen pressure and tablet

A stylus' pressure, tilt and tool identity reach Windows applications through the optional
[Selkies Virtual Pen](https://github.com/selkies-project/selkies/tree/main/addons/virtual-pen) driver, a Virtual HID Framework digitizer.
The server's user-mode client publishes pen samples to it over a named pipe; with no driver
installed, the pen falls back to the ordinary mouse path and pressure is ignored. The client
sends the browser's normalized pressure and tilt. Proprietary tablet protocols, extra device
controls, and vendor-specific driver preferences are not carried by this generic path.

The WDK project and installation INF are included; prebuilt and production-signed binaries are not.
Build the driver in a WDK/EWDK environment, test-sign it for development and reboot with test
signing enabled, or sign it with a production-trusted certificate for deployment. Test signing
requires disabling Secure Boot in firmware first when it is enabled: Windows refuses the BCD
change with "The value is protected by Secure Boot policy." Do not bypass that policy outside a
machine set aside for driver development.

## USB forwarding (optional components)

Raw USB device forwarding is separate from ordinary keyboard, pointer, gamepad, clipboard,
camera, and microphone forwarding. The latter do not need these components. A driver by itself
does not make Selkies' `usb` control verbs into a working hardware-forwarding path.

**Status: the client companion, host integration, and real-device validation are incomplete.**

### Selkies Device Link (client)

Selkies Device Link is the companion application on the user-owned client machine. Its native
protocol core performs incremental USB/IP reassembly and tracks selected-device ownership,
completions, cancellation, and release. Those paths have 25 portable fake-backend tests, including
reply ordering, malformed completions, and failed cleanup. These tests do not involve a physical
USB device or a Windows host controller.

The companion must enumerate local devices and ask the user to select a device to forward. A device
is not forwarded without that user's permission. The operating-system USB backend, WebSocket/WebRTC
transports, and actual device demonstration are still incomplete, so Device Link is not yet a usable
forwarding application. Disconnecting a client must release its claims; a later client must not
inherit ownership silently. Its identity, device description, and lifetime remain distinct from the
remote desktop's ordinary input channels.

### Selkies USB Host (Windows host integration)

Selkies USB Host is the name of the integration between Selkies and a compatible virtual USB host
controller, not the name of a separately branded driver from another remote-desktop vendor.

One candidate backend is the open-source [`usbip-win2`](https://github.com/vadimgrn/usbip-win2)
driver. It uses USB/IP protocol 1.1.1 and supports Windows 10 version 1903 or later on x64. An
operator must approve its installation. Download only its official release, verify the exact
release hash and Authenticode signing certificate before use, and read its installation notes:
[USB/IP on Windows](https://github.com/vadimgrn/usbip-win2#setup-usbip-on-windows). Installation
may briefly restart connected USB hubs and their devices. Another compatible, trusted backend may
be selected by a deployment instead of silently replaced by Selkies.

The VHF project under [`addons/virtual-usb`](https://github.com/selkies-project/selkies/tree/main/addons/virtual-usb) is a separate
experimental scaffold, not the validated backend above and not a production driver. Its files are
not shipped as signed binaries. Do not enable test signing or disable Secure Boot to treat it as
working forwarding; custom kernel-driver development belongs only on a machine explicitly
approved for it.

The initial validation target is a user-selected **HID device** such as a tablet, controller, or
security key, with actual control and interrupt transfers and a clean release. Mass storage and
isochronous devices such as cameras and audio interfaces are not claimed as supported without
separate implementation and validation. A device's mere presence in a listing is not evidence
that it works through the session.

The control schema and authorization checks live under `crates/selkies/src/input` (including
`usb.rs`, `usb_win.rs`, and `dispatch.rs`). The `selkies-usb` crate supplies bounded USB/IP and
binary tunnel codecs with unit tests and fuzz targets, but no session manager or device backend
uses it yet. Neither its codecs nor the controller verbs substitute for the missing companion,
full protocol data path, and actual driver-enumerated device. A supported status must be based on
an end-to-end device exchange, not an acknowledged `usb_claim` or an empty transfer response.
