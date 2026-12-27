# Test-only helpers.
#
#   uinput_shim.so    emulator for /dev/uinput: records the setup ioctls and
#                     diverts the event writes to a file, so the kernel gamepad
#                     path runs on hosts (CI included) with no uinput node
#   uinput_abi_truth  prints the ioctl encodings and struct sizes the kernel
#                     headers define, which the server's gamepad tests
#                     (crates/selkies/src/gamepad) compare against its constants
#   v4l2probe         libc-only V4L2 capture client (enumerate, MMAP or read()
#                     stream, pixel samples), run under the V4L2 interposer or
#                     against a kernel device by the webcam tests
#   uinput_create_consume  creates a uinput device in one process and reads it
#                     from another, both under the interposer preload, to prove
#                     the app-created uinput path with no kernel node
#   hide_libs.so      makes dlopen fail for the libraries HIDE_LIBS names, so
#                     a host that has them runs the paths of one that does not
#   x11_fields        paints the screen in four fields of known colors and prints
#                     where it is pressed and what is typed, for the native
#                     client's session on a phone; needs libX11, so it is built
#                     by its name
#
# windows_desk.c is x11_fields for Windows, with the pointer, keys, and eyes of
# whoever sits at a client there; windows.yaml builds it with mingw-w64.
#
# The gamepad/ tools inspect the interposer backend by hand and need SDL2 and
# libudev, so `make gamepad` builds them on request rather than `make all`.
CC = gcc
CFLAGS ?= -O2 -Wall

all: uinput_shim.so uinput_abi_truth uinput_create_consume v4l2probe hide_libs.so

uinput_shim.so: uinput_shim.c
	$(CC) $(CFLAGS) -shared -fPIC -o $@ $< -ldl

hide_libs.so: hide_libs.c
	$(CC) $(CFLAGS) -shared -fPIC -o $@ $< -ldl

uinput_create_consume: uinput_create_consume.c
	$(CC) $(CFLAGS) -o $@ $<

uinput_abi_truth: uinput_abi_truth.c
	$(CC) $(CFLAGS) -o $@ $<

v4l2probe: v4l2probe.c
	$(CC) $(CFLAGS) -o $@ $<

x11_fields: x11_fields.c
	$(CC) $(CFLAGS) -o $@ $< -lX11

gamepad: gamepad/jsread gamepad/sdlenum gamepad/sdlread gamepad/sdlhotplug gamepad/udevscan

gamepad/jsread: gamepad/jsread.c
	$(CC) $(CFLAGS) -o $@ $<

gamepad/sdlenum: gamepad/sdlenum.c
	$(CC) $(CFLAGS) -o $@ $< $(shell pkg-config --cflags --libs sdl2)

gamepad/sdlread: gamepad/sdlread.c
	$(CC) $(CFLAGS) -o $@ $< $(shell pkg-config --cflags --libs sdl2)

gamepad/sdlhotplug: gamepad/sdlhotplug.c
	$(CC) $(CFLAGS) -o $@ $< $(shell pkg-config --cflags --libs sdl2)

gamepad/udevscan: gamepad/udevscan.c
	$(CC) $(CFLAGS) -o $@ $< -ludev

clean:
	rm -f uinput_shim.so hide_libs.so uinput_abi_truth uinput_create_consume v4l2probe x11_fields gamepad/jsread gamepad/sdlenum gamepad/sdlread gamepad/sdlhotplug gamepad/udevscan

.PHONY: all gamepad clean
