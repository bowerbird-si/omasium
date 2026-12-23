#!/usr/bin/env python3
"""Compare the GPUI and Rune shells in a private 120 Hz Sway session.

Both shells get the same helper, page, theme, window size and injected input, in a throwaway home
and D-Bus session. Nothing touches the desktop session or its profiles.

Usage: ab-bench.py --shell rune=PATH --shell gpui=/usr/bin/omasium [--runs 5] [--scroll-runs 2] [--scale 2] [--shots DIR]
"""
import argparse, json, os, re, shutil, signal, socket, statistics, struct, subprocess, sys, tempfile
import threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PAGE = """<!doctype html><title>Bench</title><link rel=icon href="data:,">
<style>html{background:#3366cc}body{margin:0;font:18px/1.6 sans-serif;color:#fff}p{max-width:46em;margin:1em auto}</style>
<body>%s<script>
const log=[];let on=false;
function tick(t){if(on)log.push([performance.timeOrigin+t,scrollY]);requestAnimationFrame(tick)}
requestAnimationFrame(()=>{fetch('/first');requestAnimationFrame(tick)});
new EventSource('/orders').onmessage=e=>{
 if(e.data=='start'){log.length=0;on=true}
 if(e.data=='stop'){on=false;fetch('/log',{method:'POST',body:JSON.stringify(log)})}};
</script>""" % "".join(
    f"<p>Paragraph {i}. The ferry crosses the river every ten minutes, and the bakery opens at seven.</p>"
    for i in range(1500)
)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.first, self.log, self.orders = None, None, []
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def order(self, text):
        for out in self.orders:
            try:
                out.write(f"data: {text}\n\n".encode())
                out.flush()
            except OSError:
                pass


class Handler(BaseHTTPRequestHandler):
    def reply(self, kind, body=b""):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/orders":
            self.reply("text/event-stream")
            self.server.orders.append(self.wfile)
            while True:
                time.sleep(60)
        if self.path == "/first":
            self.server.first = time.time()
        self.reply("text/html", PAGE.encode() if self.path == "/" else b"")

    def do_POST(self):
        self.server.log = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.reply("text/plain")

    def log_message(self, *_):
        pass


class Pointer:
    """Just enough of the Wayland wire protocol for zwlr_virtual_pointer_v1."""

    def __init__(self, path, size):
        self.sock, self.size = socket.socket(socket.AF_UNIX), size
        self.sock.connect(path)
        self.send(1, 1, struct.pack("=I", 2))  # wl_display.get_registry
        self.send(1, 0, struct.pack("=I", 3))  # wl_display.sync
        data, done = b"", False
        name = None
        while not done:
            data += self.sock.recv(65536)
            while len(data) >= 8:
                target, word = struct.unpack("=II", data[:8])
                length = word >> 16
                if len(data) < length:
                    break
                body, data = data[8:length], data[length:]
                if target == 2:
                    number, chars = struct.unpack("=II", body[:8])
                    if body[8 : 8 + chars - 1] == b"zwlr_virtual_pointer_manager_v1":
                        name = number
                done |= target == 3
        interface = b"zwlr_virtual_pointer_manager_v1\0"
        interface += b"\0" * (-len(interface) % 4)
        self.send(2, 0, struct.pack("=II", name, 32) + interface + struct.pack("=II", 1, 4))
        self.send(4, 0, struct.pack("=II", 0, 5))  # create_virtual_pointer(seat=null)
        self.start = time.monotonic()

    def send(self, target, opcode, body=b""):
        self.sock.sendall(struct.pack("=II", target, (8 + len(body)) << 16 | opcode) + body)

    def now(self):
        return int((time.monotonic() - self.start) * 1000) + 1000

    def move(self, x, y):
        self.send(5, 1, struct.pack("=IIIII", self.now(), x, y, *self.size))
        self.send(5, 4)

    def swipe(self, step, count, rate=120):
        """`count` finger axis frames of `step` units each, then the fingers lift."""
        begin = time.monotonic()
        for i in range(count):
            self.send(5, 5, struct.pack("=I", 1))  # axis_source finger
            self.send(5, 3, struct.pack("=IIi", self.now(), 0, int(step * 256)))
            self.send(5, 4)
            time.sleep(max(0, begin + (i + 1) / rate - time.monotonic()))
        self.send(5, 5, struct.pack("=I", 1))
        self.send(5, 6, struct.pack("=II", self.now(), 0))  # axis_stop
        self.send(5, 4)


def tree(pid):
    found = [pid]
    try:
        for task in os.listdir(f"/proc/{pid}/task"):
            for child in open(f"/proc/{pid}/task/{task}/children").read().split():
                found += tree(int(child))
    except OSError:
        pass
    return found


def memory(pid, key):
    try:
        text = open(f"/proc/{pid}/smaps_rollup").read()
        return int(re.search(rf"^{key}:\s+(\d+)", text, re.M)[1]) / 1024
    except (OSError, TypeError):
        return 0


def ticks(pid):
    return sum(map(int, open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[11:13]))


def spread(times):
    """Frame intervals in ms, over the time frames were being made."""
    gaps = sorted((b - a) * 1000 for a, b in zip(times, times[1:]))
    if len(gaps) < 10:
        return {"frames": len(times)}
    at = lambda q: round(gaps[min(len(gaps) - 1, int(q * len(gaps)))], 1)
    return {"frames": len(times), "p50_ms": at(0.5), "p95_ms": at(0.95), "p99_ms": at(0.99),
            "over_12.5ms": sum(g > 12.5 for g in gaps)}


class Session:
    def __init__(self, scale, size=(2880, 1800)):
        self.home = tempfile.mkdtemp(prefix="rune-ab-")
        self.scale = scale
        self.logical = (round(size[0] / scale), round(size[1] / scale))
        h = self.home
        for name in ("config", "data", "state", "cache"):
            os.mkdir(f"{h}/{name}")
        self.theme("#1d2021", "#d4be98", "#7daea3")
        keep = {k: os.environ[k] for k in ("PATH", "LANG", "USER") if k in os.environ}
        self.env = dict(keep, HOME=h, XDG_RUNTIME_DIR=h, XDG_CONFIG_HOME=f"{h}/config",
                        XDG_DATA_HOME=f"{h}/data", XDG_STATE_HOME=f"{h}/state",
                        XDG_CACHE_HOME=f"{h}/cache", XDG_SESSION_TYPE="wayland", TMPDIR=h)
        with open(f"{h}/sway", "w") as f:
            f.write(f"output HEADLESS-1 mode --custom {size[0]}x{size[1]}@120Hz scale {scale}\n"
                    "output * bg #000000 solid_color\ndefault_border none\nfocus_on_window_activation focus\n")
        extra = dict(WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1",
                     WLR_RENDER_DRM_DEVICE="/dev/dri/renderD128")
        self.bus = subprocess.Popen(["dbus-daemon", "--session", "--nofork", "--print-address"],
                                    env=self.env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.env["DBUS_SESSION_BUS_ADDRESS"] = self.bus.stdout.readline().strip()
        self.sway = subprocess.Popen(["sway", "-c", f"{h}/sway"],
                                     env=dict(self.env, **extra), start_new_session=True,
                                     stdout=open(f"{h}/sway.log", "w"), stderr=subprocess.STDOUT)
        for _ in range(100):
            names = [n for n in os.listdir(h) if re.fullmatch(r"wayland-\d+", n)]
            if names and any(n.startswith("sway-ipc") for n in os.listdir(h)):
                break
            time.sleep(0.05)
        self.env["WAYLAND_DISPLAY"] = names[0]
        ipc = next(n for n in os.listdir(h) if n.startswith("sway-ipc"))
        self.env["SWAYSOCK"] = f"{h}/{ipc}"
        time.sleep(0.4)
        # Without a keyboard no window is ever focused, and GPUI draws unfocused windows at 30 fps.
        self.keyboard = subprocess.Popen(["wtype", "-k", "Shift_L", "-s", "3600000"], env=self.env)
        self.pointer = Pointer(f"{h}/{names[0]}", self.logical)

    def theme(self, background, foreground, accent):
        path = f"{self.home}/state/omarchy/current/theme"
        os.makedirs(path, exist_ok=True)
        with open(f"{path}/colors.toml.new", "w") as f:
            f.write(f'background="{background}"\nforeground="{foreground}"\naccent="{accent}"\n')
        os.rename(f"{path}/colors.toml.new", f"{path}/colors.toml")

    def grim(self, *args):
        return subprocess.run(["grim", *args], env=self.env, capture_output=True, timeout=8).stdout

    def close(self):
        self.keyboard.kill()
        os.killpg(self.sway.pid, signal.SIGTERM)
        try:
            self.sway.wait(5)
        except subprocess.TimeoutExpired:
            os.killpg(self.sway.pid, signal.SIGKILL)
        self.bus.terminate()
        time.sleep(0.2)
        shutil.rmtree(self.home, ignore_errors=True)


def launch(session, name, binary, args, run, url, trace):
    env = dict(session.env)
    data = f"{session.home}/data-{name}-{run}"
    env.update(XDG_DATA_HOME=data, OMASIUM_RUNE_DIRS="1")
    if trace:
        env["WAYLAND_DEBUG"] = "client"
    log = f"{data}.log"
    began = time.time()
    app = subprocess.Popen([binary, *args, url], env=env, cwd=session.home, start_new_session=True,
                           stdout=open(log, "w"), stderr=subprocess.STDOUT)
    return app, began, log


def stop(session, app):
    subprocess.run(["swaymsg", "[pid=%d] kill" % app.pid], env=session.env, capture_output=True)
    try:
        clean = app.wait(8) == 0
    except subprocess.TimeoutExpired:
        clean = False
        os.killpg(app.pid, signal.SIGKILL)
        app.wait()
    return clean


def startup(session, server, name, binary, args, run):
    """Cold process to pixels on the output, seen from outside the app."""
    server.first = None
    app, began, log = launch(session, name, binary, args, run, f"http://127.0.0.1:{server.server_port}/", False)
    x, y = session.logical[0] - 120, session.logical[1] - 60
    window = page = None
    while time.time() < began + 15 and page is None:
        pixels = session.grim("-t", "ppm", "-s", "1", "-g", f"{x},{y} 4x4", "-")[-3:]
        now = time.time()
        if window is None and pixels and pixels != b"\0\0\0":
            window = now
        if pixels == b"\x33\x66\xcc":
            page = now
    out = {"window_ms": round((window - began) * 1e3) if window else None,
           "page_painted_ms": round((server.first - began) * 1e3) if server.first else None,
           "page_on_screen_ms": round((page - began) * 1e3) if page else None}
    return app, log, out


def idle(app):
    time.sleep(3)
    pids = tree(app.pid)
    before, start = [ticks(p) for p in pids], time.monotonic()
    time.sleep(3)
    took = (time.monotonic() - start) * os.sysconf("SC_CLK_TCK")
    after = [ticks(p) for p in pids]
    # Not PSS: another running Omasium would share the installed binary's pages and lower it.
    private = lambda p: memory(p, "Private_Dirty") + memory(p, "Private_Clean")
    return {"shell_rss_mib": round(memory(app.pid, "Rss")),
            "shell_private_dirty_mib": round(memory(app.pid, "Private_Dirty")),
            "shell_anonymous_mib": round(memory(app.pid, "Anonymous")),
            "tree_private_mib": round(sum(map(private, pids))),
            "shell_idle_cpu_pct": round(100 * (after[0] - before[0]) / took, 2),
            "tree_idle_cpu_pct": round(100 * (sum(after) - sum(before)) / took, 2)}


REQUEST = re.compile(r"^\[(\d+):(\d+):([\d.]+)\].*-> wl_surface[@#](\d+)\.(attach|commit)\(")


def commits(log, since, until):
    """When the window handed over a new buffer, from libwayland's trace (stamped in UTC)."""
    found, attached = {}, set()
    midnight = since - since % 86400
    for line in open(log, errors="replace"):
        m = REQUEST.match(line)
        if not m:
            continue
        surface = m[4]
        if m[5] == "attach":
            attached.add(surface)
        elif surface in attached:
            attached.remove(surface)
            found.setdefault(surface, []).append(midnight + int(m[1]) * 3600 + int(m[2]) * 60 + float(m[3]))
    return [t for t in max(found.values(), key=len, default=[]) if since <= t <= until]


def nodes(node):
    yield node
    for child in node["nodes"] + node["floating_nodes"]:
        yield from nodes(child)


def scroll(session, server, app, log):
    session.pointer.move(session.logical[0] // 2 + 100, session.logical[1] // 2)
    seat = json.loads(subprocess.check_output(["swaymsg", "-r", "-t", "get_tree"], env=session.env))
    assert any(n["focused"] and n.get("pid") == app.pid for n in nodes(seat)), "window has no focus"
    time.sleep(0.4)
    server.log = None
    server.order("start")
    time.sleep(0.2)
    cpu = ticks(app.pid)
    start = time.time()
    session.pointer.swipe(12, 72)
    lifted = time.time()
    time.sleep(2.2)
    end = time.time()
    cpu = (ticks(app.pid) - cpu) / os.sysconf("SC_CLK_TCK") / (end - start) * 100
    server.order("stop")
    for _ in range(100):
        if server.log is not None:
            break
        time.sleep(0.05)
    frames = [(t / 1e3, y) for t, y in server.log or []]
    moving = [t for (t, y), (_, before) in zip(frames[1:], frames) if y != before]
    at_lift = [y for t, y in frames if t <= lifted][-1:] or [0]
    span = (moving[0], moving[-1]) if moving else (start, start)
    return {"page_px_dragged": round(at_lift[0]), "page_px_coasted": round(frames[-1][1] - at_lift[0]) if frames else 0,
            "coast_ms": round((span[1] - lifted) * 1e3), "page_frames": spread(moving),
            "window_commits": spread(commits(log, *span)), "shell_cpu_pct": round(cpu, 1)}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--shell", action="append", required=True, metavar="NAME=PATH")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--scroll-runs", type=int, default=2)
    parser.add_argument("--scale", type=float, default=2)
    parser.add_argument("--software", action="store_true", help="CPU-painted pages, the fallback path")
    parser.add_argument("--no-power-saver", action="store_true",
                        help="hide the system bus, as GPUI caps itself at 30 fps in power-saver mode")
    parser.add_argument("--shots")
    parser.add_argument("--only", choices=["startup", "scroll"])
    options = parser.parse_args()
    shells = [s.split("=", 1) for s in options.shell]
    server, session = Server(), Session(options.scale)
    if options.software:
        session.env.update(OMASIUM_RENDER_MODE="software")
    if options.no_power_saver:
        session.env.update(DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent")
    try:
        runs = {name: [] for name, _ in shells}
        for run in range(options.runs if options.only != "scroll" else 0):
            for name, binary in shells:  # Interleaved, so drift hits both alike.
                app, log, result = startup(session, server, name, binary, [], run)
                if run == options.runs - 1:
                    result.update(idle(app))
                    if options.shots:
                        os.makedirs(options.shots, exist_ok=True)
                        session.grim(f"{options.shots}/{name}-{options.scale:g}x.png")
                result["clean_exit"] = stop(session, app)
                runs[name].append(result)
        for name, results in runs.items():
            if results:
                total = {k: statistics.median(r[k] for r in results if r[k] is not None)
                         for k in ("window_ms", "page_painted_ms", "page_on_screen_ms")
                         if any(r[k] is not None for r in results)}
                print(json.dumps({"shell": name, "median": total, "runs": results}), flush=True)
        for run in range(0 if options.only == "startup" else options.scroll_runs):
            for name, binary in shells:
                app, _, log = launch(session, name, binary, [], f"scroll{run}",
                                     f"http://127.0.0.1:{server.server_port}/", True)
                time.sleep(3)
                print(json.dumps({"shell": name, "scroll": scroll(session, server, app, log),
                                  "clean_exit": stop(session, app)}), flush=True)
                server.orders.clear()
    finally:
        session.close()


main()
