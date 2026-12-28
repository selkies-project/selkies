#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
"""qmp-relay.py SOCKET VM [USER]: the guard between `selkies qemu --qmp SOCKET` and QEMU.

VM is the UUID of a virtual machine of libvirt's, or qmp:PATH for QEMU's own QMP socket at PATH.
SOCKET is made anew at each start and handed to USER, who gets through it to the machine's display
and to its reset and power buttons, and to nothing else of QEMU: each command is built here, and
of a request only its name and the display's descriptor go on.

docs/proxmox-truenas.md has the services around it. It needs Python 3.9, and python3-libvirt for a
machine of libvirt's (LIBVIRT_URI names another libvirt than TrueNAS').
"""

import json
import os
import shutil
import socket
import sys
import threading

DISPLAY = "@dbus-display"
DESCRIPTOR = "selkies-relay"
COMMANDS = {
    "query-chardev": {},
    "query-display-options": {},
    "system_reset": {},
    "system_powerdown": {},
    "getfd": {"fdname": DESCRIPTOR},
    "add_client": {"protocol": DISPLAY, "fdname": DESCRIPTOR, "skipauth": False},
}
LONGEST_REQUEST = 64 * 1024
# Seconds QEMU has for an answer, before the connection to it is made anew.
PATIENCE = 10


def built(request):
    """The command for QEMU that a request stands for."""
    name = request.get("execute")
    if name not in COMMANDS:
        raise PermissionError(f"{name} is not passed on")
    if name == "add_client" and request.get("arguments", {}).get("protocol") != DISPLAY:
        raise PermissionError("add_client is passed on for the display alone")
    return json.dumps({"execute": name, "arguments": COMMANDS[name]})


def by_libvirt(uuid):
    import libvirt
    import libvirt_qemu

    libvirt.registerErrorHandler(lambda *_: None, None)
    uri = os.environ.get(
        "LIBVIRT_URI", "qemu+unix:///system?socket=/run/truenas_libvirt/libvirt-sock"
    )

    def ask(command, descriptors):
        connection = libvirt.open(uri)
        try:
            domain = connection.lookupByUUIDString(uuid)
            reply = libvirt_qemu.qemuMonitorCommandWithFiles(domain, command, descriptors, 0)
            return json.loads(reply[0] if isinstance(reply, tuple) else reply)
        finally:
            connection.close()

    return ask


def by_qmp(path):
    held = {}

    def connect():
        qemu = socket.socket(socket.AF_UNIX)
        qemu.settimeout(PATIENCE)
        qemu.connect(path)
        held["socket"], held["lines"] = qemu, qemu.makefile("r")
        held["lines"].readline()
        qemu.sendall(b'{"execute": "qmp_capabilities"}\n')
        held["lines"].readline()

    def ask(command, descriptors):
        try:
            if not held:
                connect()
            socket.send_fds(held["socket"], [command.encode() + b"\n"], descriptors)
            while True:
                line = held["lines"].readline()
                if not line:
                    raise OSError("QEMU is gone")
                reply = json.loads(line)
                if "event" not in reply:
                    return reply
        except OSError:
            held.clear()
            raise

    return ask


said = {}


def log(name, reply):
    """Prints an answer where it differs from the last one to the same command.

    Of a command that is not passed on, not even the name: whoever asks could write the log's lines.
    """
    answer = reply["error"].get("desc", "error") if "error" in reply else "ok"
    if name not in COMMANDS:
        name, answer = "another command", "is not passed on"
    if said.get(name) != answer:
        print(name, answer, flush=True)
    said[name] = answer


def answer(line, descriptors, ask, lock):
    name = None
    try:
        request = json.loads(line)
        name = request.get("execute")
        if name == "qmp_capabilities":
            return {"return": {}}
        command = built(request)
        with lock:
            reply = ask(command, descriptors if name == "getfd" else [])
    except Exception as error:
        reply = {"error": {"class": "GenericError", "desc": str(error)}}
    log(name if isinstance(name, str) else None, reply)
    return reply


def serve(client, ask, lock):
    waiting, descriptors = b"", []

    def close():
        while descriptors:
            os.close(descriptors.pop())

    try:
        with client:
            client.sendall(b'{"QMP": {"version": {}, "capabilities": []}}\n')
            while len(waiting) <= LONGEST_REQUEST:
                data, new, _, _ = socket.recv_fds(client, LONGEST_REQUEST, 4)
                if not data:
                    return
                waiting += data
                descriptors += new
                while b"\n" in waiting:
                    line, waiting = waiting.split(b"\n", 1)
                    reply = answer(line, descriptors, ask, lock)
                    close()
                    client.sendall(json.dumps(reply).encode() + b"\n")
    except OSError:
        pass  # The client is gone.
    finally:
        close()


def main():
    path, vm, *user = sys.argv[1:]
    ask = by_qmp(vm[4:]) if vm.startswith("qmp:") else by_libvirt(vm)
    lock = threading.Lock()
    if os.path.exists(path):
        os.unlink(path)
    server = socket.socket(socket.AF_UNIX)
    os.umask(0o177)
    server.bind(path)
    if user:
        shutil.chown(path, user[0])
    server.listen()
    while True:
        client = server.accept()[0]
        threading.Thread(target=serve, args=(client, ask, lock), daemon=True).start()


if __name__ == "__main__":
    main()
