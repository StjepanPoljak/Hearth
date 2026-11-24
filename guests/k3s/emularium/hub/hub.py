#!/usr/bin/env python3
"""The Emularium hub: gives each user a session of their own. "New session"
creates a podman pod (as ../session/session.yaml describes one for k3s)
on the host with the fewest sessions, publishes its front on a port of
that host, and sends the browser there. Sessions go when their user ends
them, when no page has used them for IDLE_MINUTES, or after MAX_HOURS; at
most MAX_SESSIONS run on each host.

  /                       the hub's page
  /api/sessions           GET: the sessions; POST ?template=T: a new one
  /api/sessions/NAME      DELETE: end it

HOSTS names the hosts, space-separated: "local" is this machine's podman,
any other name a podman system connection, e.g. after
  podman system connection add pi1 ssh://pi@pi1/run/user/1000/podman/podman.sock
with the session image loaded on each. A session's address is its host's
from that connection's URI, and the browser's address of the hub for a
local one. There are no accounts: anyone who reaches the hub can start and
end sessions, so it belongs on a trusted network only.
"""

import json
import os
import re
import secrets
import subprocess
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

IMAGE = os.environ.get("SESSION_IMAGE", "emularium-session:1")
HOSTS = os.environ.get("HOSTS", "local").split()
FIRST_PORT, LAST_PORT = map(int, os.environ.get("PORTS", "31000-31099").split("-"))
PORTS = range(FIRST_PORT, LAST_PORT + 1)
MAX_SESSIONS = int(os.environ.get("MAX_SESSIONS", "4"))
IDLE_MINUTES = int(os.environ.get("IDLE_MINUTES", "30"))
MAX_HOURS = int(os.environ.get("MAX_HOURS", "8"))
TEMPLATES = ("tetris", "spiram")
LABEL = "emularium-hub/session"
SESSION_NAME = re.compile(r"emularium-[0-9a-f]{6}")
HERE = os.path.dirname(os.path.abspath(__file__))
# Emularium's schematic editor, once the front has put a board in /work.
EDITOR = ["sh", "-c", "while [ ! -e /work/board.toml ]; do sleep 0.2; done; "
          "exec python3 /opt/emularium/tools/schematic.py /work/board.toml --no-browser --port 8001"]


class Podman:
    """One host's podman, through the podman command."""

    def __init__(self, host):
        self.host = host
        self.args = ["podman"] if host == "local" else ["podman", "--connection", host]
        self.address = None                     # None: the browser's address of the hub
        if host != "local":
            conns = json.loads(subprocess.run(["podman", "system", "connection", "list", "--format", "json"],
                                              capture_output=True, text=True, check=True).stdout)
            uri = next((c["URI"] for c in conns if c["Name"] == host), None)
            if uri is None:
                sys.exit(f"no podman connection {host!r}: podman system connection add {host} ssh://...")
            self.address = urlparse(uri).hostname

    def run(self, *args, check=True):
        r = subprocess.run(self.args + list(args), capture_output=True, text=True, timeout=60)
        if r.returncode and check:
            raise RuntimeError(f"{self.host}: podman {' '.join(args[:2])}: {r.stderr.strip()[-300:]}")
        return r

    def pods(self):
        """The host's sessions, as podman pod ps describes them."""
        return json.loads(self.run("pod", "ps", "--filter", f"label={LABEL}", "--format", "json").stdout or "[]")

    def pods_or_none(self):
        """The same, or None for a host that can't be reached just now."""
        try:
            return self.pods()
        except (RuntimeError, subprocess.TimeoutExpired, ValueError) as e:
            print(e, file=sys.stderr, flush=True)
            return None


def create_session(pm, name, template, port):
    """The pod of ../session/session.yaml, named for this session: its
    containers share the pod's network namespace and /work, a tmpfs
    volume that goes with the session. The volume is the pod's, so that
    its infra container keeps it mounted: podman unmounts a tmpfs volume,
    and loses what is in it, once no container uses it. The front fills
    /work from the template as it starts, and the editor waits for it."""
    pm.run("volume", "create", "--label", f"{LABEL}={name}",
           "--opt", "type=tmpfs", "--opt", "device=tmpfs", "--opt", "o=size=16m", name)
    pm.run("pod", "create", "--name", name, "--label", f"{LABEL}={name}",
           "--label", f"emularium-hub/port={port}", "--label", f"emularium-hub/created={int(time.time())}",
           "--publish", f"{port}:8080", "--volume", f"{name}:/work")

    def c(cname, command, memory, *extra):
        pm.run("create", "--pod", name, "--name", f"{name}-{cname}", "--pull", "never",
               "--memory", memory, *extra, IMAGE, *command)
    c("front", ["python3", "/opt/session/front.py", "--port", "8080", "--template", template],
      "128m", "--restart", "always")
    c("editor", EDITOR, "128m", "--restart", "always")
    # A board simulates its PIC in real time: about a third of a core. The
    # limit keeps a runaway board from starving the other sessions.
    c("emulator", ["emulator-loop"], "128m", "--cpus", "1", "--restart", "always")
    c("websockify", ["websockify", "127.0.0.1:6080", "127.0.0.1:5900"], "64m", "--restart", "always")
    pm.run("pod", "start", name)


def idle_seconds(address, port):
    """What the session's front says, or None while it can't be asked."""
    try:
        with urllib.request.urlopen(f"http://{address or '127.0.0.1'}:{port}/session/idle", timeout=3) as r:
            return json.loads(r.read())["idle"]
    except (OSError, ValueError, KeyError):
        return None


class Hub:
    def __init__(self):
        self.hosts = [Podman(h) for h in HOSTS]
        self.lock = threading.Lock()

    def sessions(self):
        out = []
        for pm in self.hosts:
            for p in pm.pods_or_none() or []:
                labels = p.get("Labels") or {}
                port = int(labels["emularium-hub/port"])
                idle = idle_seconds(pm.address, port)
                out.append({
                    "name": p["Name"],
                    "host": pm.host,
                    "address": pm.address,
                    "port": port,
                    "phase": p.get("Status", "Created"),
                    "ready": p.get("Status") == "Running" and idle is not None,
                    "age": int(time.time() - int(labels["emularium-hub/created"])),
                    "idle": idle,
                })
        return sorted(out, key=lambda s: s["age"])

    def create(self, template):
        """Starts a session on the host with the fewest, and returns its
        name, address and port."""
        if template not in TEMPLATES:
            raise ValueError(f"no template {template!r}")
        with self.lock:
            counts = [(len(pods), i, pm, pods) for i, pm in enumerate(self.hosts)
                      for pods in [pm.pods_or_none()] if pods is not None]
            if not counts:
                raise RuntimeError("no host can be reached")
            n, _, pm, pods = min(counts, key=lambda c: c[:2])
            if n >= MAX_SESSIONS:
                raise ValueError(f"all {MAX_SESSIONS * len(self.hosts)} sessions are in use; try again later")
            used = {int((p.get("Labels") or {}).get("emularium-hub/port", 0)) for p in pods}
            port = next((p for p in PORTS if p not in used), None)
            if port is None:
                raise ValueError(f"no free port on {pm.host}")
            name = "emularium-" + secrets.token_hex(3)
            try:
                create_session(pm, name, template, port)
            except (RuntimeError, subprocess.TimeoutExpired):
                self.remove(pm, name)
                raise
        return name, pm.address, port

    def remove(self, pm, name):
        pm.run("pod", "rm", "--force", "--time", "2", name, check=False)
        pm.run("volume", "rm", "--force", name, check=False)

    def delete(self, name):
        """Ends a session, and nothing else: only names the hub makes, and
        only pods labelled as that session."""
        if not SESSION_NAME.fullmatch(name):
            raise ValueError("not a session")
        for pm in self.hosts:
            if any(p["Name"] == name and (p.get("Labels") or {}).get(LABEL) == name
                   for p in pm.pods_or_none() or []):
                self.remove(pm, name)
                return
        raise ValueError("no such session")

    def reap(self):
        """Ends sessions nobody uses, and ones past their time."""
        while True:
            time.sleep(60)
            try:
                for s in self.sessions():
                    idle = s["idle"]
                    if s["age"] > MAX_HOURS * 3600 or (idle is not None and idle > IDLE_MINUTES * 60):
                        print(f"ending {s['name']}: age {s['age']} s, idle {idle} s", flush=True)
                        self.delete(s["name"])
            except Exception as e:                  # keep reaping whatever went wrong
                print("reaping:", e, file=sys.stderr, flush=True)


def handler(hub):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            pass

        def reply(self, code, body, ctype="application/json"):
            if not isinstance(body, bytes):
                body = (body if isinstance(body, str) else json.dumps(body)).encode()
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def url(self, address, port):
            """A local session is on the hub's address as the browser knows it."""
            host = address or (self.headers.get("Host") or "localhost").rsplit(":", 1)[0]
            return f"http://{host}:{port}/session/"

        def do_GET(self):
            url = urlparse(self.path)
            if url.path == "/":
                with open(os.path.join(HERE, "hub.html"), "rb") as f:
                    return self.reply(200, f.read(), "text/html; charset=utf-8")
            if url.path == "/api/sessions":
                try:
                    sessions = hub.sessions()
                except (RuntimeError, subprocess.TimeoutExpired) as e:
                    return self.reply(502, {"error": str(e)})
                for s in sessions:
                    s["url"] = self.url(s.pop("address"), s["port"])
                return self.reply(200, {"sessions": sessions, "max": MAX_SESSIONS * len(hub.hosts),
                                        "templates": TEMPLATES, "idleMinutes": IDLE_MINUTES})
            self.reply(404, {"error": "not found"})

        def do_POST(self):
            url = urlparse(self.path)
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            if url.path != "/api/sessions":
                return self.reply(404, {"error": "not found"})
            template = parse_qs(url.query).get("template", ["tetris"])[0]
            try:
                name, address, port = hub.create(template)
            except ValueError as e:
                return self.reply(409, {"error": str(e)})
            except (RuntimeError, subprocess.TimeoutExpired) as e:
                return self.reply(502, {"error": str(e)})
            self.reply(201, {"name": name, "url": self.url(address, port)})

        def do_DELETE(self):
            url = urlparse(self.path)
            prefix = "/api/sessions/"
            if not url.path.startswith(prefix):
                return self.reply(404, {"error": "not found"})
            try:
                hub.delete(url.path[len(prefix):])
            except ValueError as e:
                return self.reply(400, {"error": str(e)})
            except (RuntimeError, subprocess.TimeoutExpired) as e:
                return self.reply(502, {"error": str(e)})
            self.reply(200, {"ok": True})
    return Handler


def main():
    hub = Hub()
    threading.Thread(target=hub.reap, daemon=True).start()
    server = ThreadingHTTPServer(("0.0.0.0", int(os.environ.get("PORT", "30999"))), handler(hub))
    server.daemon_threads = True
    print(f"Emularium hub: {' '.join(HOSTS)}, at most {MAX_SESSIONS} sessions each, "
          f"idle after {IDLE_MINUTES} min", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
