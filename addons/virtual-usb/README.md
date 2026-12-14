# Selkies Virtual USB

Driver source for the host side of Selkies USB redirection. The server's wire protocol and host
interface are in `crates/selkies/src/input/usb.rs`; a client companion app sends `usb,` verbs on
the session's data socket and this driver presents the claimed device to Windows.

This package contains **experimental driver source, not a prebuilt or production-signed binary
and not a completed USB-forwarding backend**. Its one-way HID-report pipe does not enumerate or
claim a physical USB device, carry USB request responses, or provide a clean USB/IP attach and
release. Do not describe it as working generic USB redirection. A production path needs the
Selkies Device Link companion, a trusted USB/IP host backend, real transfer validation, and clean
release. Driver development requires an explicitly approved WDK/EWDK machine; do not change test
signing or Secure Boot for this scaffold.

## Scope

The current driver presents **HID devices** (keyboards, pointers, gamepads, simple sensors). Mass
storage and isochronous devices (cameras, audio interfaces) are not carried: the pipe has no timing
guarantees an isochronous endpoint needs. State this to users rather than silently degrading.

## Wire contract

The server accepts these controller-only verbs and answers them as system actions:

| Verb | Answer |
|---|---|
| `usb,list` | `usb_list,[{id,vendor,product,description}]` |
| `usb,claim,<id>` | `usb_claim,<id>,ok\|fail` |
| `usb,release,<id>` | `usb_release,<id>,ok\|fail` |
| `usb,cancel,<id>,<endpoint>` | `usb_cancel,<id>,ok\|fail` |
| `usb,submit,<id>,<endpoint>,<base64>` | `usb_data,<id>,<endpoint>,<base64>` or `usb_error,...` |

The experimental pipe is `\\.\pipe\selkies-usb`. Its current Rust writer uses this non-USB/IP
frame layout, matching `protocol.h`:

```
u8  device id length
u8  endpoint
u16 payload length (little endian)
u8[] device id (ASCII)
u8[] payload
```

There is no response frame. A write therefore cannot establish that a USB request completed;
the production integration must not return an empty byte string as a successful transfer.

## Security

These verbs are controller-only by input authority: a read-only viewer cannot reach them.
Device ids are validated server-side before they are echoed into an action. A companion app
needs a session token with the controller role; revoking that token ends its access on the next
message.

## Files

- `protocol.h` — the pipe frame shared with the host implementation.
- `driver.c` — VHF driver scaffold: named-pipe reader, one virtual HID device, report forwarding.
- `virtual_usb.inf` — installation package.
