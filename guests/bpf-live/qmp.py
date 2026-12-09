#!/usr/bin/env python3
"""Sends one command to Hearth's QMP monitor, and prints what it returns.

Usage: qmp.py SOCKET COMMAND [ARGUMENTS]

ARGUMENTS is a JSON object, e.g.
  qmp.py build/bpf-live/qmp.sock bpf-load '{"path": "x.bpf.o", "attach": true}'
  qmp.py build/bpf-live/qmp.sock bpf-list
Exits with 1 if the command failed. Any QMP client works as well; with
socat, send '{"execute": "qmp_capabilities"}' first."""

import json
import socket
import sys


def main():
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    sock = socket.socket(socket.AF_UNIX)
    sock.connect(sys.argv[1])
    conn = sock.makefile("rw")
    conn.readline()  # the greeting
    args = json.loads(sys.argv[3]) if len(sys.argv) == 4 else {}
    for command, arguments in (("qmp_capabilities", {}), (sys.argv[2], args)):
        conn.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
        conn.flush()
        reply = json.loads(conn.readline())
    print(json.dumps(reply.get("return", reply)))
    sys.exit("error" in reply)


main()
