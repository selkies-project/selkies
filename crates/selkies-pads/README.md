# selkies-pads

Selkies' own gamepad driver for Windows: a user-mode driver that makes an Xbox Series controller or a DualShock 4 of what a browser's gamepad does, and the messages the server sends it.

**No release has it.** Windows installs no driver without a publisher's signature, and this one has none yet. Until it has, the server is built without it, and a user finds no word of it in the program, the installer, or the documentation.

It works where it was tried. `gamepad-driver.yaml` installs it on a Windows Server 2025, reads and shakes each gamepad, and removes it. On a Windows 11 (26H2, x86_64) without test signing, with the certificate of such a run among the trusted ones in place of a publisher's, a gamepad at a browser pressed buttons in XInput, HID, raw input, DirectInput, and `Windows.Gaming.Input`, and a game's rumble came back to it. Sleep, a machine with memory integrity on, and a server that runs as the service were not tried.

## What is here

| Path | What |
| --- | --- |
| `src/` | The messages, and each gamepad as a HID device: safe Rust without the standard library, tested and fuzzed on every system (`crates/selkies/fuzz`, target `gamepad_driver`). The driver reads every byte of a client's or a game's with it |
| `src/ffi.rs` | The feature `driver`: the same as a C interface, for the driver |
| `src/device.rs` | The feature `client`: a client's requests on Windows, for the server and the tests |
| `driver/driver.c` | The driver: Microsoft's User-Mode Driver Framework above its Virtual HID Framework |
| `driver/selkies-pads.inf`, `.rc`, `build.ps1` | The package and how it is built |
| `driver/tests/bench.c` | The driver as it is over stand-ins for the frameworks |
| `tests/installed.rs`, `driver/tests/check.ps1` | The driver as Windows runs it, on a machine that may be thrown away |

The server's half is `crates/selkies/src/gamepad/own.rs` and `crates/selkies/src/commands/pads.rs`, both behind the feature `gamepad-driver` of the crate `selkies`, which is off by default.

## Build

On Windows with Visual Studio's C++ tools, the Windows Driver Kit, and Rust's target `x86_64-pc-windows-msvc`:

```
crates/selkies-pads/driver/build.ps1 package 1.2.3
```

`package` then has `selkies-pads.dll`, `.inf`, and `.cat`. Only the catalog needs a signature. ARM64 is not built: Windows loads there only what Microsoft itself has signed.

A server that uses the driver, and an installer that offers it, take the signed package:

```
SELKIES_GAMEPAD_DRIVER_PACKAGE=package infra/windows/build.sh out
infra/windows/msi.sh out 1.2.3
```

## Turn it on in the releases

One variable does it: set `SELKIES_GAMEPAD_DRIVER_PACKAGE` to the folder of the signed package at the step **Build the programs** of `.github/workflows/windows.yaml`. `infra/windows/build.sh` then builds the server with the feature and puts the package beside it, and `infra/windows/msi.sh` packs it and offers it as a choice that is off. Do so once a publisher signs the catalog. GitHub's runner is a Windows Server, which has no filter for XInput, and has test signing on, so what `gamepad-driver.yaml` shows of a changed driver has to be shown again on a Windows 11 without it. The documentation follows by hand: `OWN_GAMEPAD_DRIVER` of `crates/selkies/src/settings/mod.rs` takes the place of the table's entry, from which `docs/settings.md` is generated, and `docs/windows-drivers.md` tells the users what follows here.

## What users have to know then

An administrator installs the driver, for the one account that runs the server, with the server ended:

```
"C:\Program Files\Selkies\selkies.exe" pads install --user ACCOUNT
```

Windows asks once whether to trust the publisher. The command is run again after an upgrade, and to give the driver to another account: whoever opens its device can press buttons in the session at the console, so one account has it at a time, and no other can use it, administrators' included. `selkies.exe pads uninstall` takes the driver out of Windows; while a server holds the device, that takes effect as Windows restarts.

- It is for Windows 11 and Windows Server 2025 on x86_64.
- Each client gamepad is an Xbox Series controller with rumble. While a page with motion drives the slot, it is a DualShock 4 with its gyroscope, accelerometer, touchpad button, and light bar.
- A gamepad is plugged in when a page has one, and unplugged 15 seconds after the page let go of it, so that a page loaded again finds it as it was. A game that looks for controllers only as it starts has to be started once the page has its gamepad. The other gamepads, and controllers of the machine's own, keep their places among XInput's four.
- The gamepads go when the server ends, however it ends. They also go when the machine sleeps or the driver is exchanged, and the server plugs them in again afterwards, in the order of the slots.
- Games that use XInput see the Xbox controller through a filter of Windows 11's. Windows Server does not have it. Games that read HID or DirectInput devices see both controllers. Games that look for an Xbox 360 controller by its name, and not through XInput, find none.
