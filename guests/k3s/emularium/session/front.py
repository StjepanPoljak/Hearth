#!/usr/bin/env python3
"""The front of an Emularium session pod: the only server on the pod's
address, as Emularium and its schematic editor listen on 127.0.0.1 only.

The pod's containers share /work: the editor edits /work/board.toml, the
emulator loop (emulator-loop) runs Emularium on it, and this server ties
them together for the browser:

  /session/            the page: the editor beside the board's display
  /session/status      JSON: the template, whether Emularium runs, its log,
                       and the debugger's status while it runs
  /session/parts       JSON: the saved board's parts, and the file each
                       takes (an MCU's firmware, a memory's image)
  /session/run         POST: restart Emularium on the saved board;
                       ?paused=1 keeps it stopped at the start
  /session/stop        POST: end Emularium until the next Run
  /session/debug       POST: the body, a command line for Emularium's
                       debugger; its JSON answer
  /session/firmware    ?part=P: GET the file part P takes; POST the body
                       as that file (Intel HEX for an MCU), and restart
  /session/template    POST ?name=T: start over from boards/T
  /session/download    the board, its layout and the files its parts take,
                       as a zip
  /session/idle        seconds since the last request, for the hub; it
                       doesn't count as one itself
  /session/mcp         the same for an AI, as a Model Context Protocol
                       server (Streamable HTTP): the board, firmware, Run
                       and Stop, the debugger, the display and the keypad
  /novnc/...           noVNC, the VNC client in the page
  /websockify          WebSocket to websockify, which speaks VNC to Emularium
  anything else        proxied to the editor (it uses /, /api/save, ...)

Usage: front.py [--port N] [--template T]
  serve; with --template, first fill /work from boards/T if it has no board
  yet. The editor and the emulator loop wait for /work/board.toml.
"""

import argparse
import http.client
import io
import json
import os
import re
import base64
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import tomllib
import zipfile
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

WORK = os.environ.get("WORK", "/work")
BOARDS = os.environ.get("BOARDS", "/opt/emularium/boards")
NOVNC = os.environ.get("NOVNC", "/usr/share/novnc")
HERE = os.path.dirname(os.path.abspath(__file__))
EDITOR = ("127.0.0.1", 8001)
WEBSOCKIFY = ("127.0.0.1", 6080)
DEBUGGER = ("127.0.0.1", 3333)
VNC = ("127.0.0.1", 5900)
LOG_TAIL = 200
MAX_UPLOAD = 1 << 20
last_use = time.monotonic()
# Counts changes to the board made outside the editor (a template, or an AI
# through /session/mcp), so that the page reloads the editor, which would
# otherwise save its own copy over them.
board_edits = 0

# Boards a session can start from: name -> (board file, firmware in it).
TEMPLATES = {
    "tetris": ("tetris/tetris.toml", "tetris.hex"),
    "spiram": ("spiram/spiram.toml", "spiram_test.hex"),
}
ROM = re.compile(r'rom\s*=\s*"[^"]*"')

# Models whose parts take a file, the parameter naming it, and what it is;
# and the models the debugger knows as MCUs.
FILE_PARAMS = {"PIC16F876": ("rom", "firmware (Intel HEX)"),
               "25LC1024": ("image", "image (raw bytes)")}
MCUS = {"PIC16F876"}
# Files of the session itself, which a part's file mustn't be.
OWN = {"board.toml", "board.layout.toml", "board.svg", "template", "breakpoints",
       "emulator.log", "emulator.state"}


def path(name):
    return os.path.join(WORK, name)


def use_template(name):
    """Replaces the board, its layout and firmware with a template's, its
    PIC's ROM renamed to firmware.hex, and drops the breakpoints."""
    board, rom = TEMPLATES[name]
    src = os.path.join(BOARDS, board)
    with open(src) as f:
        text = f.read()
    if not ROM.search(text):
        raise ValueError(f"{board} has no rom = ...")
    with open(path("board.toml"), "w") as f:
        f.write(ROM.sub('rom = "firmware.hex"', text, count=1))
    layout = os.path.splitext(src)[0] + ".layout.toml"
    if os.path.exists(layout):
        shutil.copy(layout, path("board.layout.toml"))
    elif os.path.exists(path("board.layout.toml")):
        os.remove(path("board.layout.toml"))
    shutil.copy(os.path.join(os.path.dirname(src), rom), path("firmware.hex"))
    with open(path("template"), "w") as f:
        f.write(name)
    if os.path.exists(path("breakpoints")):
        os.remove(path("breakpoints"))


def valid_hex(data):
    """Intel HEX: lines of ':' and hex digits, each with a correct checksum,
    ending with an end-of-file record."""
    try:
        lines = data.decode("ascii").split()
    except UnicodeDecodeError:
        return "not text"
    if not lines:
        return "empty"
    for n, line in enumerate(lines, 1):
        if not re.fullmatch(r":([0-9A-Fa-f]{2})+", line):
            return f"line {n} isn't an Intel HEX record"
        b = bytes.fromhex(line[1:])
        if len(b) < 5 or len(b) != b[0] + 5 or sum(b) & 0xff:
            return f"line {n}: wrong length or checksum"
    if lines[-1].upper() != ":00000001FF":
        return "no end-of-file record"
    return None


def request_run(paused=False):
    prune_breakpoints()
    with open(path(".restart"), "w") as f:
        f.write("paused" if paused else "")


def parts():
    """The saved board's parts: name -> {model, param, what, file}, the
    last three for parts that take a file (file None when it names none,
    or one that isn't a plain file of the session)."""
    try:
        with open(path("board.toml"), "rb") as f:
            board = tomllib.load(f)
    except (OSError, tomllib.TOMLDecodeError):
        return {}
    out = {}
    for name, p in (board.get("parts") or {}).items():
        if not isinstance(p, dict):
            continue
        model = str(p.get("model", ""))
        part = {"model": model, "mcu": model in MCUS}
        if model in FILE_PARAMS:
            param, what = FILE_PARAMS[model]
            f = p.get(param)
            ok = isinstance(f, str) and re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", f) and f not in OWN
            part.update(param=param, what=what, file=f if ok else None)
        out[name] = part
    return out


def read_breakpoints():
    try:
        with open(path("breakpoints")) as f:
            return [tuple(l.split()) for l in f if len(l.split()) == 2]
    except OSError:
        return []


def write_breakpoints(bps):
    with open(path("breakpoints.tmp"), "w") as f:
        f.writelines(f"{d} {a}\n" for d, a in bps)
    os.replace(path("breakpoints.tmp"), path("breakpoints"))


def prune_breakpoints():
    """Drops the breakpoints of MCUs the saved board no longer has, which
    Emularium would refuse to start with."""
    mcus = {n for n, p in parts().items() if p["mcu"]}
    bps = read_breakpoints()
    if any(d not in mcus for d, _ in bps):
        write_breakpoints([(d, a) for d, a in bps if d in mcus])


def debug(line, timeout=5):
    """Sends a command to Emularium's debugger; its answer, parsed, or
    None when Emularium isn't running. The breakpoints it reports are kept
    for the next run."""
    try:
        with socket.create_connection(DEBUGGER, timeout=timeout) as s:
            s.sendall(line.encode() + b"\n")
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    return None
                buf += chunk
    except OSError:
        return None
    try:
        answer = json.loads(buf)
    except ValueError:
        return None
    if "devices" in answer:
        bps = [(d["name"], hex(a)) for d in answer["devices"] for a in d["breakpoints"]]
        if bps != read_breakpoints():
            write_breakpoints(bps)
    return answer


def read(name, default=""):
    try:
        with open(path(name), errors="replace") as f:
            return f.read()
    except OSError:
        return default


def status():
    log = read("emulator.log").splitlines()[-LOG_TAIL:]
    state = read("emulator.state").strip()
    return {"template": read("template").strip(), "state": state,
            "debug": debug("status", 1) if state.startswith("running") else None,
            "log": "\n".join(log), "boardEdits": board_edits}


def change_template(name):
    global board_edits
    use_template(name)
    board_edits += 1
    request_run()


# ---- the MCP server ----------------------------------------------------------

MCP_VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26")
MCP_INSTRUCTIONS = """\
An Emularium session: one emulated board (a PIC16F876 with its firmware, an
ST7920 LCD, a keypad, SPI memories...) described by board.toml, run in real
time. A typical loop: get_board; save_board to change the schematic; for an
MCU, upload_firmware with Intel HEX (there is no assembler here); run;
screenshot to see the display; press_keys to use the keypad; debug for
Emularium's debugger (status, pause, continue, step [MCU] [N], break [MCU]
ADDR, delete [MCU [ADDR]], regs [MCU], x [MCU] ADDR [N]). The whole board
stops and goes on together. A person may be using the same session in a
browser."""
KEYSYMS = {"enter": 0xff0d, "return": 0xff0d, "backspace": 0xff08, "tab": 0xff09,
           "escape": 0xff1b, "esc": 0xff1b, "left": 0xff51, "up": 0xff52,
           "right": 0xff53, "down": 0xff54, "space": 0x20}


class ToolError(Exception):
    """A tool's failure, told to the AI as the tool's result."""


def run_state():
    """emulator.state as (running?, run number)."""
    st = read("emulator.state").split()
    n = int(st[1]) if len(st) > 1 and st[1].isdigit() else 0
    return bool(st) and st[0] == "running", n


def wait_for_run(before, timeout=8):
    """Waits for the run after run `before` to load (its debugger answers)
    or stop, and describes it."""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        running, n = run_state()
        if n > before and (not running or debug("status", 1) is not None):
            break
        time.sleep(0.1)
    return describe_run()


def describe_run(log_lines=15):
    st = status()
    out = f"state: {st['state'] or 'not started'}"
    if st["debug"]:
        out += "\ndebugger: " + json.dumps(st["debug"])
    if log_lines:
        out += "\noutput:\n" + "\n".join(st["log"].splitlines()[-log_lines:])
    return out


def tool_part(name):
    p = parts().get(name)
    if p is None:
        raise ToolError(f"The saved board has no part {name!r}; its parts: {', '.join(parts()) or 'none'}.")
    if "param" not in p:
        raise ToolError(f"{name} ({p['model']}) takes no file.")
    if not p["file"]:
        raise ToolError(f"{name} names no {p['param']} file: give it one in board.toml "
                        f"({p['param']} = \"{name}.hex\", say) with save_board.")
    return p


class Vnc:
    """Just enough of a VNC client for Emularium's display, beside the
    page's own viewer: one whole frame, and key presses."""

    def __init__(self, timeout=5):
        try:
            self.s = socket.create_connection(VNC, timeout=timeout)
        except OSError:
            raise ToolError("Emularium isn't running, so there's no display: run it first.")
        try:
            self.recv(12)
            self.s.sendall(b"RFB 003.008\n")
            if 1 not in self.recv(self.recv(1)[0]):
                raise ToolError("The display wants a password.")
            self.s.sendall(b"\x01")                          # no authentication
            self.recv(4)
            self.s.sendall(b"\x01")                          # shared
            self.w, self.h = struct.unpack(">HH", self.recv(4))
            self.recv(16)
            self.recv(struct.unpack(">I", self.recv(4))[0])
            # 32 bpp, little-endian, true colour, red at bit 16: B, G, R, x in memory.
            self.s.sendall(b"\x00\x00\x00\x00" +
                           struct.pack(">BBBBHHHBBB3x", 32, 24, 0, 1, 255, 255, 255, 16, 8, 0))
        except (OSError, struct.error, IndexError):
            self.s.close()
            raise ToolError("The display closed the connection: is Emularium still running?")

    def recv(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.s.recv(n - len(buf))
            if not chunk:
                raise OSError("closed")
            buf += chunk
        return buf

    def frame(self):
        """The display as RGB bytes, row after row."""
        self.s.sendall(struct.pack(">BBHHHH", 3, 0, 0, 0, self.w, self.h))
        _, _, rects = struct.unpack(">BBH", self.recv(4))
        rgb = bytearray(self.w * self.h * 3)
        for _ in range(rects):
            x, y, w, h, _ = struct.unpack(">HHHHi", self.recv(12))
            px = self.recv(w * h * 4)
            for row in range(h):
                line = px[row * w * 4:(row + 1) * w * 4]
                seg = bytearray(w * 3)
                seg[0::3], seg[1::3], seg[2::3] = line[2::4], line[1::4], line[0::4]
                at = ((y + row) * self.w + x) * 3
                rgb[at:at + w * 3] = seg
        return bytes(rgb)

    def key(self, keysym):
        for down in (1, 0):
            self.s.sendall(struct.pack(">BBHI", 4, down, 0, keysym))

    def close(self):
        self.s.close()


def png(w, h, rgb, scale=1):
    """RGB rows as a PNG, each pixel drawn scale by scale."""
    rows = []
    for y in range(h):
        row = rgb[y * w * 3:(y + 1) * w * 3]
        if scale > 1:
            big = bytearray(len(row) * scale)
            for i in range(scale):
                for c in range(3):
                    big[i * 3 + c::scale * 3] = row[c::3]
            row = bytes(big)
        rows.extend([b"\x00" + row] * scale)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", w * scale, h * scale, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"".join(rows), 6)) + chunk(b"IEND", b""))


def check_board(text):
    """What emularium --check says of a board, checked in /work beside the
    real one, so that the files it names are found."""
    name = path(".check.toml")
    with open(name, "w") as f:
        f.write(text)
    try:
        r = subprocess.run(["emularium", "--check", ".check.toml"], cwd=WORK, capture_output=True,
                           text=True, timeout=15)
        return r.returncode == 0, (r.stdout + r.stderr).strip().replace(".check.toml", "board.toml")
    except (OSError, subprocess.TimeoutExpired) as e:
        return False, f"couldn't check it: {e}"
    finally:
        os.remove(name)


def t_get_status():
    return describe_run(LOG_TAIL)


def t_get_board():
    return f"board.toml:\n{read('board.toml')}\nparts, and the file each takes:\n{json.dumps(parts(), indent=1)}"


def t_save_board(toml):
    global board_edits
    try:
        tomllib.loads(toml)
    except tomllib.TOMLDecodeError as e:
        raise ToolError(f"Not TOML: {e}. Nothing was saved.")
    ok, said = check_board(toml)
    with open(path("board.toml.tmp"), "w") as f:
        f.write(toml)
    os.replace(path("board.toml.tmp"), path("board.toml"))
    board_edits += 1
    prune_breakpoints()
    return f"Saved board.toml; the next run loads it.\nemularium --check {'passes' if ok else 'fails'}:\n{said}"


def t_get_firmware(part):
    p = tool_part(part)
    try:
        with open(path(p["file"]), "rb") as f:
            data = f.read()
    except OSError:
        raise ToolError(f"{p['file']}, {part}'s {p['param']}, isn't there yet: upload_firmware.")
    if p["mcu"]:
        return f"{p['file']} (Intel HEX):\n{data.decode('ascii', 'replace')}"
    return f"{p['file']}, {len(data)} bytes, base64:\n{base64.b64encode(data).decode()}"


def t_upload_firmware(part, hex=None, data_base64=None):
    p = tool_part(part)
    if p["mcu"]:
        if not hex:
            raise ToolError(f"{part} is an MCU: give its firmware as Intel HEX text in `hex`.")
        data = hex.strip().encode() + b"\n"
        err = valid_hex(data)
        if err:
            raise ToolError(f"Not an Intel HEX file: {err}. Nothing was written.")
    else:
        if data_base64 is None:
            raise ToolError(f"{part} ({p['model']}) takes {p['what']}: give it in `data_base64`.")
        try:
            data = base64.b64decode(data_base64, validate=True)
        except ValueError:
            raise ToolError("`data_base64` isn't valid base64.")
    if len(data) > MAX_UPLOAD:
        raise ToolError(f"Too large: at most {MAX_UPLOAD} bytes.")
    with open(path(p["file"] + ".tmp"), "wb") as f:
        f.write(data)
    os.replace(path(p["file"] + ".tmp"), path(p["file"]))
    _, before = run_state()
    request_run()
    return f"Wrote {p['file']} ({part}'s {p['param']}) and restarted the board.\n" + wait_for_run(before)


def t_run(paused=False):
    _, before = run_state()
    request_run(bool(paused))
    return wait_for_run(before)


def t_stop():
    open(path(".stop"), "w").close()
    end = time.monotonic() + 5
    while time.monotonic() < end and run_state()[0]:
        time.sleep(0.1)
    return describe_run(3)


def t_debug(command):
    line = command.strip()
    if not line or "\n" in line:
        raise ToolError("One command line, please.")
    answer = debug(line)
    if answer is None:
        raise ToolError("Emularium isn't running: run it first (paused=true stops it at the start).")
    return json.dumps(answer)


def t_screenshot(scale=None, wait_ms=0):
    time.sleep(min(max(int(wait_ms), 0), 10000) / 1000)
    v = Vnc()
    try:
        rgb = v.frame()
    except (OSError, struct.error):
        raise ToolError("The display closed the connection: is Emularium still running?")
    finally:
        v.close()
    k = max(1, min(8, int(scale) if scale else 256 // max(v.w, 1)))
    image = base64.b64encode(png(v.w, v.h, rgb, k)).decode()
    return [{"type": "image", "data": image, "mimeType": "image/png"},
            {"type": "text", "text": f"{v.w}x{v.h} display, shown at {k}x; {describe_run(0)}"}]


def t_press_keys(keys, interval_ms=150):
    syms = []
    for k in keys:
        if len(k) == 1 and 0x20 <= ord(k) <= 0x7e:
            syms.append(ord(k))
        elif k.lower() in KEYSYMS:
            syms.append(KEYSYMS[k.lower()])
        else:
            raise ToolError(f"No key {k!r}: a printable character, or one of {', '.join(sorted(KEYSYMS))}.")
    v = Vnc()
    try:
        for i, s in enumerate(syms):
            if i:
                time.sleep(min(max(int(interval_ms), 0), 5000) / 1000)
            v.key(s)
    except OSError:
        raise ToolError("The display closed the connection: is Emularium still running?")
    finally:
        v.close()
    return f"Pressed {len(syms)} key(s). Keys pressed while the board is paused wait until it goes on."


def t_use_template(name):
    if name not in TEMPLATES:
        raise ToolError(f"No template {name!r}: {', '.join(sorted(TEMPLATES))}.")
    _, before = run_state()
    change_template(name)
    return f"Started over from {name}: board, layout and firmware replaced.\n" + wait_for_run(before)


def schema(props=None, required=()):
    return {"type": "object", "properties": props or {}, "required": list(required),
            "additionalProperties": False}


PART = {"type": "string", "description": "the part's name in board.toml, e.g. U1"}
TOOLS = {  # name: (function, description, input schema, read-only?)
    "get_status": (t_get_status, "Whether the board runs, the debugger's status (state, each MCU's PC and "
                   "registers) and Emularium's output.", schema(), True),
    "get_board": (t_get_board, "The board file, board.toml (its parts, their parameters, and the nets "
                  "between their pins), and which parts take a file.", schema(), True),
    "save_board": (t_save_board, "Replaces board.toml with this text, and says what emularium --check makes "
                   "of it. The next run loads it.",
                   schema({"toml": {"type": "string", "description": "the whole board file"}}, ["toml"]), False),
    "get_firmware": (t_get_firmware, "The file a part takes: an MCU's firmware as Intel HEX, a memory's "
                     "image as base64.", schema({"part": PART}, ["part"]), True),
    "upload_firmware": (t_upload_firmware, "Replaces the file a part takes and restarts the board: an MCU's "
                        "firmware as Intel HEX in `hex`, a memory's image in `data_base64`.",
                        schema({"part": PART, "hex": {"type": "string", "description": "Intel HEX, for an MCU"},
                                "data_base64": {"type": "string", "description": "raw bytes, for a memory"}},
                               ["part"]), False),
    "run": (t_run, "Restarts the board with the saved board.toml and files; paused stops it at the first "
            "instruction, for the debugger.", schema({"paused": {"type": "boolean", "default": False}}), False),
    "stop": (t_stop, "Ends the board until the next run.", schema(), False),
    "debug": (t_debug, "One command for Emularium's debugger, answered in JSON: status, pause, continue, "
              "step [MCU] [N], break [MCU] ADDR, delete [MCU [ADDR]], regs [MCU], x [MCU] ADDR [N]. "
              "Breakpoints are kept for later runs.",
              schema({"command": {"type": "string", "description": "e.g. break U1 0x5a"}}, ["command"]), False),
    "screenshot": (t_screenshot, "The board's display as a PNG, now or after wait_ms.",
                   schema({"scale": {"type": "integer", "minimum": 1, "maximum": 8,
                                     "description": "pixels per display pixel; small displays are enlarged"},
                           "wait_ms": {"type": "integer", "minimum": 0, "maximum": 10000, "default": 0}}), True),
    "press_keys": (t_press_keys, "Presses keys on the board's keypad, one after another: printable "
                   "characters, or enter, backspace, tab, escape, left, up, right, down, space.",
                   schema({"keys": {"type": "array", "items": {"type": "string"}, "minItems": 1,
                                    "description": "e.g. [\"a\", \"a\", \"space\"]"},
                           "interval_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 150}},
                          ["keys"]), False),
    "use_template": (t_use_template, "Starts over from a template board, replacing the board, its layout "
                     "and firmware, and runs it.",
                     schema({"name": {"type": "string", "enum": sorted(TEMPLATES)}}, ["name"]), False),
}


def rpc_error(id, code, message):
    return {"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}


def mcp_call(msg):
    id, method, params = msg["id"], msg["method"], msg.get("params") or {}
    if method == "initialize":
        asked = params.get("protocolVersion")
        result = {"protocolVersion": asked if asked in MCP_VERSIONS else MCP_VERSIONS[0],
                  "capabilities": {"tools": {"listChanged": False}},
                  "serverInfo": {"name": "emularium-session", "version": "1"},
                  "instructions": MCP_INSTRUCTIONS}
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        result = {"tools": [{"name": n, "description": d, "inputSchema": s, "annotations": {"readOnlyHint": ro}}
                            for n, (_, d, s, ro) in TOOLS.items()]}
    elif method == "tools/call":
        name, args = params.get("name"), params.get("arguments") or {}
        if name not in TOOLS:
            return rpc_error(id, -32602, f"No tool {name!r}.")
        fn, _, s, _ = TOOLS[name]
        if not isinstance(args, dict):
            return rpc_error(id, -32602, f"{name}: arguments are an object.")
        unknown = set(args) - set(s["properties"])
        missing = set(s["required"]) - set(args)
        if unknown or missing:
            return rpc_error(id, -32602, f"{name}: unknown {sorted(unknown)}, missing {sorted(missing)}.")
        try:
            out = fn(**args)
        except (ToolError, OSError, ValueError) as e:
            return {"jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": str(e)}], "isError": True}}
        result = {"content": out if isinstance(out, list) else [{"type": "text", "text": out}], "isError": False}
    else:
        return rpc_error(id, -32601, f"No method {method!r}.")
    return {"jsonrpc": "2.0", "id": id, "result": result}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def reply(self, code, body, ctype="text/plain; charset=utf-8", extra=()):
        if isinstance(body, str):
            body = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        if n > MAX_UPLOAD:
            raise ValueError("too large")
        return self.rfile.read(n)

    def parse_request(self):
        global last_use
        ok = super().parse_request()
        if ok and urlparse(self.path).path != "/session/idle":
            last_use = time.monotonic()
        return ok

    def do_GET(self):
        url = urlparse(self.path)
        if url.path == "/session/idle":
            return self.reply(200, json.dumps({"idle": int(time.monotonic() - last_use)}), "application/json")
        if url.path in ("/session", "/session/"):
            with open(os.path.join(HERE, "page.html"), "rb") as f:
                return self.reply(200, f.read(), "text/html; charset=utf-8")
        if url.path == "/session/status":
            return self.reply(200, json.dumps(status()), "application/json")
        if url.path == "/session/parts":
            return self.reply(200, json.dumps(parts()), "application/json")
        if url.path == "/session/firmware":
            try:
                _, p = self.part_file(url)
                with open(path(p["file"]), "rb") as f:
                    return self.reply(200, f.read(), "application/octet-stream")
            except (OSError, ValueError) as e:
                return self.reply(404, str(e))
        if url.path == "/session/templates":
            return self.reply(200, json.dumps(sorted(TEMPLATES)), "application/json")
        if url.path == "/session/download":
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
                files = ["board.toml", "board.layout.toml", "board.svg"]
                files += sorted({p["file"] for p in parts().values() if p.get("file")})
                for name in files:
                    if os.path.isfile(path(name)):
                        z.write(path(name), "board/" + name)
            return self.reply(200, buf.getvalue(), "application/zip",
                              [("Content-Disposition", 'attachment; filename="board.zip"')])
        if url.path.startswith("/novnc/"):
            return self.static(url.path[len("/novnc/"):])
        if url.path == "/websockify":
            return self.websocket()
        if url.path == "/session/mcp":
            return self.reply(405, "POST MCP messages here; there is no event stream.", extra=[("Allow", "POST")])
        self.proxy()

    def do_POST(self):
        url = urlparse(self.path)
        if url.path == "/session/mcp":
            return self.mcp()
        try:
            if url.path == "/session/run":
                self.body()
                request_run(parse_qs(url.query).get("paused") == ["1"])
                return self.reply(200, "ok")
            if url.path == "/session/stop":
                self.body()
                open(path(".stop"), "w").close()
                return self.reply(200, "ok")
            if url.path == "/session/debug":
                line = self.body().decode("utf-8", "replace").strip()
                if not line or "\n" in line:
                    return self.reply(400, "One command line, please.")
                answer = debug(line)
                if answer is None:
                    return self.reply(409, "Emularium isn't running: press Run.")
                return self.reply(200, json.dumps(answer), "application/json")
            if url.path == "/session/firmware":
                name, p = self.part_file(url)
                data = self.body()
                if p["mcu"]:
                    err = valid_hex(data)
                    if err:
                        return self.reply(400, f"Not an Intel HEX file: {err}.")
                with open(path(p["file"] + ".tmp"), "wb") as f:
                    f.write(data)
                os.replace(path(p["file"] + ".tmp"), path(p["file"]))
                request_run()
                return self.reply(200, f"{p['file']} ({name}'s {p['param']})")
            if url.path == "/session/template":
                self.body()
                name = parse_qs(url.query).get("name", [""])[0]
                if name not in TEMPLATES:
                    return self.reply(400, f"No template {name!r}.")
                change_template(name)
                return self.reply(200, "ok")
        except (OSError, ValueError) as e:
            return self.reply(400, str(e))
        self.proxy()

    def mcp(self):
        """One JSON-RPC message of MCP's Streamable HTTP transport, answered
        with one JSON response (no event stream, no session ids)."""
        try:
            data = self.body()
        except ValueError:
            return self.reply(413, "Too large.")
        origin = self.headers.get("Origin")
        if origin and urlparse(origin).netloc != self.headers.get("Host"):
            return self.reply(403, "Origin doesn't match the session's address.")
        try:
            msg = json.loads(data)
        except ValueError:
            return self.reply(400, json.dumps(rpc_error(None, -32700, "Not JSON.")), "application/json")
        if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
            return self.reply(400, json.dumps(rpc_error(None, -32600, "One JSON-RPC 2.0 message, please.")),
                              "application/json")
        if "method" not in msg or "id" not in msg:      # a notification, or a response
            return self.reply(202, b"")
        self.reply(200, json.dumps(mcp_call(msg)), "application/json")

    def part_file(self, url):
        """The part ?part= names, and its entry in parts(), if it takes a
        file; else a ValueError saying what's missing."""
        name = parse_qs(url.query).get("part", [""])[0]
        p = parts().get(name)
        if p is None:
            raise ValueError(f"The saved board has no part {name!r}: Save it in the editor first.")
        if "param" not in p:
            raise ValueError(f"{name} ({p['model']}) takes no file.")
        if not p["file"]:
            raise ValueError(f"{name} names no {p['param']} file: double-click it in the editor, "
                             f"give it one (e.g. {name}.hex), and Save.")
        return name, p

    def static(self, rel):
        full = os.path.realpath(os.path.join(NOVNC, rel))
        if not full.startswith(os.path.realpath(NOVNC) + os.sep) or not os.path.isfile(full):
            return self.reply(404, "not found")
        types = {".html": "text/html", ".js": "text/javascript", ".css": "text/css",
                 ".svg": "image/svg+xml", ".png": "image/png", ".json": "application/json",
                 ".ico": "image/x-icon", ".mjs": "text/javascript"}
        with open(full, "rb") as f:
            self.reply(200, f.read(), types.get(os.path.splitext(full)[1], "application/octet-stream"))

    def proxy(self):
        """Passes the request to the editor and its answer back."""
        data = self.body() if self.command == "POST" else None
        conn = http.client.HTTPConnection(*EDITOR, timeout=60)
        try:
            headers = {k: v for k, v in self.headers.items()
                       if k.lower() in ("content-type", "accept")}
            conn.request(self.command, self.path, data, headers)
            r = conn.getresponse()
            body = r.read()
        except OSError as e:
            return self.reply(502, f"The schematic editor isn't answering: {e}")
        finally:
            conn.close()
        self.reply(r.status, body, r.getheader("Content-Type", "application/octet-stream"))

    def websocket(self):
        """Hands the connection to websockify: the request as it came, then
        bytes both ways until either side closes."""
        try:
            up = socket.create_connection(WEBSOCKIFY, timeout=10)
        except OSError as e:
            return self.reply(502, f"websockify isn't answering: {e}")
        up.settimeout(None)
        head = f"{self.command} {self.path} {self.request_version}\r\n"
        head += "".join(f"{k}: {v}\r\n" for k, v in self.headers.items()) + "\r\n"
        up.sendall(head.encode())

        def down():
            try:
                while chunk := up.recv(65536):
                    self.connection.sendall(chunk)
            except OSError:
                pass
            finally:
                try:
                    self.connection.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
        t = threading.Thread(target=down, daemon=True)
        t.start()
        try:
            while chunk := self.rfile.read1(65536):
                up.sendall(chunk)
        except OSError:
            pass
        finally:
            try:
                up.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            t.join(timeout=5)
            up.close()
        self.close_connection = True


class DualStackServer(ThreadingHTTPServer):
    """IPv6 and IPv4 on one socket: a browser given "localhost" may try ::1
    first, and podman forwards that as IPv6."""
    address_family = socket.AF_INET6

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        super().server_bind()


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--port", type=int, default=8080)
    ap.add_argument("--template", choices=sorted(TEMPLATES))
    a = ap.parse_args()
    if a.template and not os.path.exists(path("board.toml")):
        use_template(a.template)
    try:
        server = DualStackServer(("::", a.port), Handler)
    except OSError:                                  # no IPv6 here
        server = ThreadingHTTPServer(("0.0.0.0", a.port), Handler)
    server.daemon_threads = True
    print(f"Emularium session on port {a.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    sys.exit(main())
