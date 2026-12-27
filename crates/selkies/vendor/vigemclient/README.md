# ViGEmClient (vendored)

Vendored from <https://github.com/nefarius/ViGEmClient> at commit
`b66d02d57e32cc8595369c53418b843e958649b4`, MIT-licensed (see `LICENSE`).

`src/ViGEmClient.cpp` with `Internal.h` and the public headers under
`include/ViGEm/` are here, and of the first only the functions the server calls.
`build.rs` compiles them into a static library on Windows hosts. The driver, a
kernel driver nobody maintains, is never brought, and nothing here runs unless
the operator chose it (`gamepad_driver`; see `docs/windows-drivers.md`). Upstream
is archived as well, so what is wrong here is mended here.

What Selkies changed, marked `Selkies:` where a line of its own does it:

- The thread that waits for a controller's vibration ends with its unregistration,
  which cancels the request and joins the thread, where upstream leaves it running
  on a target and a client that are freed next.
- A request the driver refuses before it is queued is not waited for. Upstream
  waits for its event, which nothing signals.
- The thread that fetched a DualShock 4's raw reports is gone with the calls that
  read them, which the server does not use. It looked a target up by a number of
  the driver's without a bound, and asked again without a pause while the device
  was gone.
- The driver is not asked to say when a controller is ready. A controller that goes
  while the driver still waits for that, as with a server that is ended, stops
  Windows with a blue screen (`IRQL_NOT_LESS_OR_EQUAL` in `ViGEmBus.sys`).
- A bus of another version is closed, and an interface without a path is passed over.
