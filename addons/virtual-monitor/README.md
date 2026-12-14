# Selkies Virtual Monitor

Driver source for the headless-Windows display gap. The server's display path
(`crates/selkies/src/display/win32_display.rs`) already enumerates and sets modes on any display
Windows exposes, including ones created by an indirect display driver. What is missing is the
driver that creates them.

This is a **design scaffold, not a buildable driver**. An Indirect Display Driver (IDD) is a UMDF
COM component implementing `IDIDevice`, `IDIDeviceFactory`, `IDIAdapter`, and a swap-chain
object. Writing it correctly requires the WDK and an on-machine display to test against. This
workspace has the Windows SDK only (no `km` headers, no WDK build targets), so nothing here has
been compiled. Treat it as the starting point for a WDK build, and test-sign before use.

## What the server expects

- A plug-and-play monitor Windows reports as a normal `DISPLAY_DEVICEW`; the server needs no
  driver-specific API to enumerate it or call `ChangeDisplaySettingsExW` on it.
- Modes the guest can set at the refresh the session asks for. The server clamps layouts to what
  Windows reports as realized, so a mode the driver refuses only limits the stream's size.
- The monitor must be identifiable as Selkies' so the deployment can tell it from a physical one.

## Shape of the driver

See `idd.h` for the interfaces to implement. The intended flow is:

1. `IDIDeviceFactory::CreateInstance` returns an `IDIDevice` for each virtual monitor.
2. `IDIDevice::SetAdapter` receives the compute adapter; `GetAdapter` reports it back.
3. `IDIDevice::SetMonitor` receives the monitor interface the framework created; the driver
   reports a fixed EDID describing a 1920x1080 display and the modes it supports.
4. The swap chain hands frames to the GPU; Selkies captures the resulting output through WGC
   like any other monitor, so nothing in the capture path changes.

## Security and deployment

A display driver runs in the driver host and must be signed: test signing for development
(requires a reboot), WHQL for deployment. No part of it should run with the user's privileges by
default. The server treats a driver-created monitor exactly like a physical one.
