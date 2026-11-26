#!/usr/bin/env python3
"""Tests a session's MCP server (/session/mcp) from outside, as an AI's
client would use it: the protocol (initialize, tools/list, notifications,
errors, Origin), then each tool, checked by what the board does: the
display read back from screenshot's PNG, a key that starts a game, the
debugger pausing and stepping, firmware and board files written, refused
when wrong, and the page told to reload its editor.

Usage: mcp-test.py http://HOST:PORT EMULARIUM_DIR
  EMULARIUM_DIR, an Emularium checkout, for the Tetris and SPI RAM
  firmware. The session starts and ends on the Tetris template.
"""
import base64, json, os, struct, sys, time, urllib.error, urllib.request, zlib

B = sys.argv[1].rstrip("/")
EMULARIUM = sys.argv[2]
MCP = B + "/session/mcp"
failed = []
TITLE = 17152           # lit pixels of Tetris's title screen, as session-test.py counts them


def ok(c, m):
    print(("ok:   " if c else "FAIL: ") + m)
    if not c:
        failed.append(m)


def http(method, url, body=None, headers=None):
    r = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(r, timeout=60) as f:
            return f.status, f.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


ids = iter(range(1, 10 ** 6))


def rpc(method, params=None, headers=None):
    msg = {"jsonrpc": "2.0", "id": next(ids), "method": method}
    if params is not None:
        msg["params"] = params
    h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    h.update(headers or {})
    code, body = http("POST", MCP, json.dumps(msg).encode(), h)
    try:
        return code, json.loads(body)
    except ValueError:
        return code, body.decode(errors="replace")


def call(tool, **args):
    """A tool's result: (isError, its text, its image or None)."""
    _, r = rpc("tools/call", {"name": tool, "arguments": args})
    if "error" in r:
        return True, r["error"]["message"], None
    res = r["result"]
    text = "\n".join(c["text"] for c in res["content"] if c["type"] == "text")
    img = next((c for c in res["content"] if c["type"] == "image"), None)
    return res["isError"], text, img


def lit(img):
    """Pixels unlike the first, in screenshot's PNG (filter 0 rows), at 1x."""
    png = base64.b64decode(img["data"])
    assert png[:8] == b"\x89PNG\r\n\x1a\n"
    w, h = struct.unpack(">II", png[16:24])
    idat, at = b"", 8
    while at < len(png):
        n = struct.unpack(">I", png[at:at + 4])[0]
        if png[at + 4:at + 8] == b"IDAT":
            idat += png[at + 8:at + 8 + n]
        at += 12 + n
    raw = zlib.decompress(idat)
    px = b"".join(raw[y * (w * 3 + 1) + 1:(y + 1) * (w * 3 + 1)] for y in range(h))
    bg = px[:3]
    return w, h, sum(1 for i in range(0, len(px), 3) if px[i:i + 3] != bg)


def screen(wait_ms=0):
    """The display's lit pixels once they stop changing: the PIC takes a
    while to start drawing (blank until then), and to draw."""
    err, text, img = call("screenshot", scale=1, wait_ms=max(wait_ms, 1500))
    if err:
        return text
    s = lit(img)[2]
    for _ in range(20):
        _, _, img = call("screenshot", scale=1, wait_ms=500)
        t = lit(img)[2]
        if t == s:
            return s
        s = t
    return s


def edits():
    return json.loads(http("GET", B + "/session/status")[1])["boardEdits"]


tetris = open(os.path.join(EMULARIUM, "boards/tetris/tetris.hex")).read()
spiram = open(os.path.join(EMULARIUM, "boards/spiram/spiram_test.hex")).read()

# ---- the protocol
code, r = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                             "clientInfo": {"name": "mcp-test", "version": "1"}})
res = r["result"]
ok(code == 200 and res["protocolVersion"] == "2025-06-18" and "tools" in res["capabilities"]
   and "debug" in res["instructions"], f"initialize answers, in the client's version ({res['serverInfo']})")
ok(rpc("initialize", {"protocolVersion": "1999-01-01"})[1]["result"]["protocolVersion"] == "2025-11-25",
   "a version it doesn't know gets its latest")
code, body = http("POST", MCP, json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}).encode(),
                  {"Content-Type": "application/json"})
ok(code == 202 and not body, f"a notification is accepted, with no body ({code})")
ok(http("GET", MCP)[0] == 405, "GET (an event stream) is refused: 405")
ok(rpc("ping")[1].get("result") == {}, "ping")
ok(rpc("tools/list", headers={"Origin": "http://evil.example"})[0] == 403, "a foreign Origin is refused: 403")
ok(rpc("tools/list", headers={"Origin": B})[0] == 200, "the session's own Origin is let in")
ok(http("POST", MCP, b"{nope", {"Content-Type": "application/json"})[0] == 400, "not JSON: 400")
tools = {t["name"]: t for t in rpc("tools/list")[1]["result"]["tools"]}
ok(set(tools) == {"get_status", "get_board", "save_board", "get_firmware", "upload_firmware", "run", "stop",
                  "debug", "screenshot", "press_keys", "use_template"}
   and all(t["inputSchema"]["type"] == "object" for t in tools.values()), f"tools/list: {len(tools)} tools")
ok(rpc("tools/call", {"name": "nope"})[1]["error"]["code"] == -32602, "an unknown tool is an error")
r = rpc("tools/call", {"name": "debug", "arguments": {}})[1]
ok(r.get("error", {}).get("code") == -32602, f"a missing argument is an error ({r.get('error', {}).get('message')})")
ok(rpc("nope/nope")[1]["error"]["code"] == -32601, "an unknown method is an error")

# ---- the board and its display
err, text, _ = call("use_template", name="tetris")
ok(not err and "running" in text, "use_template tetris runs it")
err, text, img = call("screenshot")
w, h, _ = lit(img)
ok(not err and img["mimeType"] == "image/png" and (w, h) == (256, 512) and "256x512" in text,
   f"screenshot: a {w}x{h} PNG ({text.splitlines()[0]})")
s = screen()
ok(s == TITLE, f"the title screen, read from the PNG ({s} lit pixels)")
err, text, img = call("screenshot", scale=2)
ok(lit(img)[:2] == (512, 1024), "scale=2 doubles it")
err, text, _ = call("press_keys", keys=["space"])
s = screen(1500)
ok(not err and s != TITLE, f"press_keys space starts a game ({s})")
ok(call("press_keys", keys=["F13"])[0], "an unknown key is refused")
err, text, _ = call("get_status")
ok(not err and "running" in text and '"devices"' in text, "get_status: running, with the debugger's status")
err, text, _ = call("get_board")
ok(not err and "[parts]" in text and '"U1"' in text and "PIC16F876" in text, "get_board: board.toml and its parts")

# ---- the debugger
err, text, _ = call("debug", command="pause")
d = json.loads(text)
ok(not err and d["state"] == "stopped", f"debug pause stops the board ({d['state']}, {d.get('reason')})")
t0 = d["time_ns"]
d = json.loads(call("debug", command="step")[1])
ok(d["time_ns"] > t0 and d["state"] == "stopped", f"debug step runs an instruction ({t0} -> {d['time_ns']} ns)")
ok("Unknown command" in call("debug", command="bogus")[1], "a bad command is Emularium's error")
call("debug", command="continue")
err, text, _ = call("run", paused=True)
ok(not err and '"reason": "start"' in text.replace('":"', '": "'), "run paused=true stops at the first instruction")
call("debug", command="continue")

# ---- firmware
err, text, _ = call("get_firmware", part="U1")
ok(not err and text.split("\n", 1)[1].split() == tetris.split(), "get_firmware U1 is the Tetris HEX")
ok(call("get_firmware", part="J1")[0], "J1, the LCD, takes no file")
err, text, _ = call("upload_firmware", part="U1", hex=":00000001FE\n")
ok(err and "checksum" in text, f"a HEX with a bad checksum is refused ({text})")
ok(call("upload_firmware", part="U1", data_base64="AAAA")[0], "an MCU's firmware must be HEX")
err, text, _ = call("upload_firmware", part="U1", hex=spiram)
s = screen()
ok(not err and "restarted" in text and s != TITLE, f"other firmware runs instead ({s})")
call("upload_firmware", part="U1", hex=tetris)
s = screen()
ok(s == TITLE, f"Tetris again, its title back ({s})")

# ---- the board file
board = call("get_board")[1].split("\n", 1)[1].split("\nparts, and the file each takes:")[0]
e0 = edits()
err, text, _ = call("save_board", toml=board + "\n# saved through MCP\n")
ok(not err and "passes" in text and edits() == e0 + 1,
   f"save_board saves, checks it, and tells the page ({text.splitlines()[-1][:70]})")
ok("# saved through MCP" in call("get_board")[1], "and it reads back")
err, text, _ = call("save_board", toml="[parts\n")
ok(err and "Nothing was saved" in text and edits() == e0 + 1, "TOML that doesn't parse isn't saved")
broken = board.replace('model = "74C922"', 'model = "NOPE123"', 1)
err, text, _ = call("save_board", toml=broken)
ok(not err and "fails" in text and "NOPE123" in text, f"an unknown model is saved, with check's objection")
err, text, _ = call("run")
ok("stopped" in text.splitlines()[0] and "NOPE123" in text, f"and Emularium refuses it ({text.splitlines()[0]})")
err, text, _ = call("screenshot")
ok(err and "isn't running" in text, "no display while it's stopped")
ok(call("debug", command="status")[0], "nor a debugger")

# ---- stop, and back
err, text, _ = call("use_template", name="spiram")
ok(not err and "running" in text, "use_template spiram")
err, text, _ = call("stop")
ok(not err and text.startswith("state: stopped"), f"stop ends the board ({text.splitlines()[0]})")
err, text, _ = call("use_template", name="tetris")
ok(not err and screen() == TITLE, "and back to Tetris, its title screen")
sys.exit(1 if failed else 0)
