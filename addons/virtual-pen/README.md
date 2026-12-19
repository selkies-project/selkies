# Selkies Virtual Pen

A Virtual HID Framework (VHF) digitizer that lets Windows applications read the pressure and
tilt of a browser pen. The Selkies server's user-mode client
(`crates/selkies/src/input/pen_win.rs`) writes fixed 20-byte records to the named pipe
`\\.\pipe\selkies-pen`; this driver turns them into HID reports for Windows Ink.

This package contains **driver source, not a prebuilt or production-signed binary**. Build and
validate it in a WDK or EWDK environment before use. Test-signed builds require a development
machine with test signing enabled; production deployment requires a properly trusted signature.

## What it publishes

- HID Usage Page 0x0D (Digitizer), Usage 0x02 (Pen), one report id.
- Tip switch, barrel switch, eraser, invert and in-range in the first byte.
- X, Y and pressure as 16-bit values; X and Y tilt as signed 8-bit degrees.
- Vendor `0x1D50`, product `0x7010`, version `0x0100`.

The report descriptor is in `driver.c`; the shared record layout is in `report.h` and mirrors
`encode()` in `pen_win.rs`. Change both together.

## Build

In a WDK/EWDK environment matching the target Windows version (the source was written against
10.0.26100.0):

```text
msbuild /t:build /p:Configuration=Release /p:Platform=x64 virtual_pen.vcxproj
inf2cat /driver:. /os:10_X64
signtool sign /fd SHA256 /f <cert.pfx> /p <password> virtual_pen.cat
```

The included `virtual_pen.vcxproj` builds the driver with the WDK's `WindowsKernelModeDriver`
toolset. Use `virtual_pen.inf` as the installation package INF.

## Install (development)

A test-signed driver needs test signing enabled and a reboot, and Secure Boot must be disabled
in firmware first when it is enabled. If Secure Boot is on, `bcdedit /set testsigning on` reports
"The value is protected by Secure Boot policy." Do this only on a machine set aside for driver
development:

```text
bcdedit /set testsigning on        # reboot required
pnputil /add-driver virtual_pen.inf /install
devcon install virtual_pen.inf Root\SelkiesVirtualPen
```

Production use needs WHQL signing; a test-signed driver is for development only. Confirm in
Device Manager that "Selkies Virtual Pen" appears under Human Interface Devices, then start a
Selkies session with a pen client. The server logs one line when it finds the driver's pipe;
without it, pen input falls back to the mouse path.

## Limitations

- Pressure comes from the browser's normalized `PointerEvent.pressure`. Vendor-proprietary tablet
  protocols, extra device controls, and driver preferences are not carried by this generic path.
- The pipe is best-effort: a lost report is dropped rather than queued, so the cursor never
  lags behind live input.
