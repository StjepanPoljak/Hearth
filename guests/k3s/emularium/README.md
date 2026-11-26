# Emularium in k3s

[Emularium](https://github.com/StjepanPoljak/Emularium) emulates whole
boards: a PIC16F876 with its firmware, LCDs, keypads, SPI memories. This
directory serves it from the k3s node in Hearth, in two ways:

- **Fixed boards** (`Dockerfile`, `emularium.yaml`): three Tetris boards,
  one per pod, each on its own NodePort for a VNC viewer.
- **Sessions** (`session/`, `hub/`): each user gets their own board in
  the browser, in a podman pod that the hub starts on one of its hosts
  (or, one by hand, in k3s with `session/session.yaml`). They draw its schematic in Emularium's editor, upload
  firmware for its PIC, run it and play it, then download what they made.

Neither has accounts or passwords: anyone who reaches the hosts can use
them. They are for a trusted network, such as Hearth's host-only tap.

## Sessions

```
 browser ── :30999 ──► hub (hub/hub.py)                a plain process
    │                   creates and ends session pods with podman, on this
    │                   machine or over podman's ssh connections
    │
    └──── :31xxx ─────► session pod on one host (as session/session.yaml)
                         front.py      the pod's only port: the page, uploads,
                                       Run and Stop, the debugger, templates,
                                       download, an MCP server for an AI;
                                       passes the rest through to the
                                       editor and websockify
                         schematic.py  Emularium's editor, on 127.0.0.1:8001
                         emulator-loop Emularium on /work/board.toml, VNC on
                                       127.0.0.1:5900, its debugger on
                                       127.0.0.1:3333; restarted by Run,
                                       ended by Stop
                         websockify    127.0.0.1:6080, VNC over a WebSocket
                                       for noVNC in the page
                         /work         a tmpfs volume they share: the
                                       board, its layout, its parts' files
                                       (firmware.hex) and breakpoints
```

Emularium and its editor listen on 127.0.0.1 only, as they have no
password, so a session pod has one server on its address, the front, and
the others behind it, reached over the pod's shared network namespace. The
editor's page uses absolute paths (`/`, `/api/save`), so the editor is at
the root and the session's own pages are under `/session/`.

A user's day with it:

1. `http://HUB:30999/`, "New session" from a template (Tetris,
   or the SPI RAM test). The session is ready in seconds, and the hub
   opens it.
2. The session's page: the schematic editor on the left; the board's
   display (noVNC's client, in the page), the debugger and Emularium's
   output on the right. Keys typed in the display go to the board's keypad.
3. Change the board in the editor and Save (Ctrl+S). To upload firmware,
   select its part in the editor: "Upload U1's rom…" replaces the file
   that part's `rom` names (an MCU's is checked as Intel HEX first; a
   25LC1024's `image` is taken as it is), and restarts the board. With
   nothing selected, or a part that takes no file, the upload is off and
   says why. Run restarts the board with the saved board and files, Stop
   ends it. A board Emularium can't load stops, with its error in the
   output.
4. Pause (F8) stops the whole board, and Continue lets it go on. Step
   (F10) runs one instruction of the debugger's MCU, and the rest of the
   board along with it. The debugger shows that MCU's PC, W and STATUS,
   and its firmware disassembled around the PC. Clicking a line sets a
   breakpoint there, or removes it, and "Break" takes an address. A
   breakpoint belongs to one MCU but stops the whole board. The front
   keeps the breakpoints for the next Run, and "start paused" makes Run
   stop at the first instruction. It's Emularium's own debugger
   (`--debug`, see its README), reached through the front's
   `/session/debug`.
5. Download takes the board file, its layout and its parts' files as a
   zip. Ending the session, from the hub, deletes it all.

The hub ends sessions no page has used for 30 minutes (`IDLE_MINUTES`), or
older than 8 hours (`MAX_HOURS`), and runs at most 4 on each host
(`MAX_SESSIONS`): each takes about 0.35 of a core for its emulated PIC. A
new session goes to the host with the fewest, on the first free port of
31000-31099 there (`PORTS`). The hub keeps no state of its own: a
session's port and start time are labels on its pod, so a restarted hub
finds its sessions again. It ends only pods labelled as its sessions.

## An AI in a session

A session is also a Model Context Protocol server, at `/session/mcp`
(Streamable HTTP; plain JSON answers, no event stream or session ids). An
AI can do what the page does: read and save the board file, read and
upload a part's firmware, Run and Stop, use the debugger, see the display
and press the keypad's keys. For Claude Code:

```sh
claude mcp add --transport http emularium http://HOST:31000/session/mcp
```

| Tool | Does |
|---|---|
| `get_status` | whether the board runs, the debugger's status, Emularium's output |
| `get_board` / `save_board` | board.toml, and which parts take a file; save says what `emularium --check` makes of it |
| `get_firmware` / `upload_firmware` | a part's file: an MCU's Intel HEX, a memory's image in base64; upload restarts the board |
| `run` / `stop` | as the page's buttons; `paused` stops at the first instruction |
| `debug` | one command for Emularium's debugger, e.g. `break U1 0x5a`, `step`, `regs` |
| `screenshot` | the display as a PNG, small displays enlarged, optionally after `wait_ms` |
| `press_keys` | keys on the keypad, one after another |
| `use_template` | start over from Tetris or the SPI RAM test |

The run, upload and template tools wait for the new run to load, or fail,
and answer with its state and output. The display and keys go over VNC to
Emularium beside the page's viewer, so a person can watch the AI work.
When the AI changes the board, the page reloads its editor, which would
otherwise save its own copy over the change; unsaved edits in it are lost.
Like the page, the server trusts whoever reaches it. It refuses requests
whose `Origin` isn't the session's own address, so that a web page
elsewhere can't drive it through a browser.

## Building

Both images build Emularium from its committed sources (the session
image needs the debugger, `--debug`, and the editor telling its page what
is selected). From the
repository root, with an Emularium checkout in `~/Projects/Emularium`:

```sh
rm -rf build/emularium-session && mkdir -p build/emularium-session/src
git -C ~/Projects/Emularium archive HEAD | tar -x -C build/emularium-session/src
cp -r guests/k3s/emularium/session build/emularium-session/
docker build -t emularium-session:1 -f guests/k3s/emularium/session/Dockerfile build/emularium-session
```

(`DOCKER_BUILDKIT=0` without buildx; `emularium:1`, for the fixed boards,
as `Dockerfile` here says; `podman build` works the same.) There is no
registry to pull from, so for the hub the session image goes into podman
on each host:

```sh
docker save emularium-session:1 | podman load                  # this machine
docker save emularium-session:1 | ssh pi@pi1 podman load       # another
```

For k3s, the images go into the k3s image with nginx, which
`guests/k3s/Dockerfile` then builds as usual:

```sh
docker save nginx:1.30.6-alpine emularium:1 emularium-session:1 \
    -o guests/k3s/rootfs/var/lib/rancher/k3s/agent/images/workloads.tar
```

To update an image in a running node instead, put its `docker save` tar
into the guest's `/var/lib/rancher/k3s/agent/images/`: k3s imports what
appears there while it runs (Alpine's k3s has no `k3s ctr`).

## Running

The hub needs python3 and podman, rootless is fine. On this machine alone:

```sh
python3 guests/k3s/emularium/hub/hub.py
```

and `http://localhost:30999/` in a browser. With other hosts, each with
podman's socket on (`systemctl --user enable --now podman.socket`, or
`podman system service` under OpenRC) and ssh from the hub's user:

```sh
podman system connection add pi1 ssh://pi@pi1/run/user/1000/podman/podman.sock
HOSTS="local pi1" python3 guests/k3s/emularium/hub/hub.py
```

`MAX_SESSIONS`, `IDLE_MINUTES`, `MAX_HOURS`, `PORTS`, `PORT` (the hub's,
30999) and `SESSION_IMAGE` are taken from the environment.

The fixed boards, or one session by hand, run in k3s. With the k3s image
built as above, e.g. into `build/k3s-emularium.img`:

```sh
target/release/hearth --kernel build/linux/vmlinux --disk build/k3s-emularium.img,overlay \
    --cpus 2 --memory 2G --tap tap0 --balloon
```

then, in the guest, `kubectl apply -f -` with `session/session.yaml` for
one session on port 31000, or `emularium.yaml` for the fixed boards.

## Tests

`test/session-test.py URL EMULARIUM_DIR` tests one session from outside,
the way its page uses it: firmware goes only to a part that takes a
file, and a file that isn't Intel HEX, or has a bad checksum, is refused;
other firmware, uploaded to U1, runs instead of Tetris; Stop ends the
board and Run starts it again; the debugger pauses the whole board (its
time stands still), steps one instruction, stops at a breakpoint, keeps
it for the next run, and starts a run paused; a schematic saved through
the editor runs after Run (without the keypad's data-available net, a
key no longer starts the game); a board Emularium can't load is reported
stopped, with its error; templates and download work. It reads the
board's display and presses its keys over noVNC's WebSocket
(`test/wsvnc.py`).

`test/mcp-test.py URL EMULARIUM_DIR` tests a session's MCP server, as an
AI's client would use it: initialize (in the client's protocol version,
or the server's latest), notifications, ping, tools/list, and errors for
an unknown method or tool, missing arguments, JSON that isn't, and a
foreign `Origin`; then each tool, checked by what the board does: the
title screen read back from screenshot's PNG (the same 17152 lit pixels
session-test.py counts over VNC), a key that starts a game, pause and
step in the debugger, a run started paused, firmware read back, refused
when it isn't HEX or has a bad checksum, and other firmware run instead;
a board saved and read back, the page told to reload its editor, TOML
that doesn't parse refused, and a board Emularium can't load saved with
`--check`'s objection and refused by Run; Stop, and the templates. It
passed, and session-test.py again beside it, on 2026-11-24 on a podman
session, over IPv4 and IPv6.

`test/hub-test.py http://HUB:30999 EMULARIUM_DIR` tests the hub, with one
host, and runs `session-test.py` on a session it creates: sessions become
ready, a fifth is refused, a key pressed in one session changes only that
one, deleting anything but a session is refused, and ending them leaves
none. Both passed with the hub in k3s on 2026-11-22 (sessions ready in
about 3 s), and with the podman hub on 2026-11-24, rootless podman 5.7 on
an i5-7200U with its storage on a hard disk, at the lowest CPU priority
(sessions ready in 6 to 10 s: podman starts a pod's containers one after
another, about a second each). With the hub
in k3s, idle sessions were ended by the hub after `IDLE_MINUTES` (set to 1 for
the test) while a polled one stayed; that isn't in the scripts, as it
takes minutes. The page itself was checked in headless Firefox, driven
over WebDriver: the display has no noVNC toolbar; upload is off until an
MCU is selected in the editor; Pause, Step, a breakpoint set by clicking
a listing line, Continue to it, Stop and Run.

## Not done

- Accounts: a session belongs to whoever has its address.
- A PIC assembler: Alpine has no `gputils`, so firmware is assembled
  elsewhere and uploaded as HEX, by a person or an AI.
- A board's UART on TCP and VCD traces aren't reachable from the page or
  the MCP server;
  a UART without `tcp` prints to the output.
- Sessions are lost when their pod goes; Download is the way to keep one.
- Sessions don't move: a host that goes takes its sessions with it. The
  hub leaves out a host it can't reach, and places new sessions on the
  others, until it is back.
