#!/usr/bin/env python3
"""End-to-end check of the live shell: a local page reports what it received, a Rune
`--window-script` supplies the input, and the presenter's counters say how frames arrived.

    scripts/live-test.py [--software] [--shots DIR] [BINARY]

Needs a Wayland session and `omasium-cef` beside BINARY. The window's keyboard and pointer input
come from the script, so it doesn't need focus and can sit on another workspace.
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PAGE = """<!doctype html><title>Fixture</title><meta charset=utf-8>
<style>body{margin:0;height:20000px;font:16px sans-serif;background:#fff linear-gradient(#eef,#cde)}
body>*{position:absolute;left:40px;box-sizing:border-box}</style>
<input id=field style="top:40px;width:300px;height:40px">
<select id=pick style="top:100px;width:200px;height:36px"><option>One<option>Two<option>Three</select>
<a id=link href="/child" target=_blank style="top:160px;width:200px;height:30px">Open child</a>
<button id=button style="top:210px;width:120px;height:36px">Press</button>
<script>
const say = (what, value) => navigator.sendBeacon('/report', JSON.stringify([what, value, performance.now()]));
addEventListener('pageshow', () => say('show', [innerWidth, innerHeight, devicePixelRatio]));
field.oninput = () => say('input', field.value);
field.addEventListener('compositionupdate', e => say('composing', e.data));
pick.onchange = () => say('pick', pick.value);
button.onclick = e => say('click', [e.clientX, e.clientY, e.button]);
addEventListener('contextmenu', e => say('contextmenu', [e.clientX, e.clientY]));
document.addEventListener('copy', () => say('copy', String(getSelection()) || field.value));
let last = -1;
addEventListener('scroll', () => requestAnimationFrame(() => {
  if (scrollY !== last) say('scroll', last = scrollY);
}));
</script>"""

reports, requests, started = [], [], time.time()


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        requests.append((self.path, time.time() - started))
        body = PAGE if self.path == "/" else f"<title>Page {self.path}</title><h1>{self.path}</h1>"
        self.send_response(200)
        self.send_header("content-type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(body.encode())

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["content-length"]))
        reports.append((*json.loads(raw), time.time() - started))
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


def main():
    global started
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser()
    ap.add_argument("binary", nargs="?", default=f"{here}/../target/debug/omasium-rune")
    ap.add_argument("--software", action="store_true")
    ap.add_argument("--shots")
    ap.add_argument("--output", help="grim output name for --shots")
    args = ap.parse_args()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"127.0.0.1:{server.server_port}"

    # The page's top-left in window points: rail width, top bar height.
    at = lambda x, y: {"x": 236 + x, "y": 48 + y}
    finger = [{"t": 6.0, "type": "wheel", "dy": -80, "phase": "began", **at(500, 400)}]
    finger += [{"t": 6.0 + i / 60, "type": "wheel", "dy": -80, "phase": "moved"} for i in range(1, 12)]
    finger += [{"t": 6.2, "type": "wheel", "dy": 0, "phase": "ended"}]
    events = [
        {"t": 3.0, "type": "tap", **at(100, 60)},
        {"t": 3.3, "type": "type", "text": "Hi there!"},
        {"t": 4.0, "type": "ime", "preedit": "にほ", "cursor": [6, 6]},
        {"t": 4.3, "type": "ime", "commit": "日本"},
        {"t": 4.6, "type": "tap", **at(80, 228)},
        {"t": 5.0, "type": "wheel", "dy": -53, "precise": False, "notch": True, **at(500, 400)},
        *finger,
        {"t": 8.4, "type": "tap", **at(500, 600)},
        {"t": 8.6, "type": "key", "name": "Home"},
        {"t": 9.4, "type": "tap", **at(100, 118)},
        {"t": 10.2, "type": "key", "name": "Down"},
        {"t": 10.4, "type": "key", "name": "Enter"},
        # `target=_blank`: the helper makes the browser itself and the shell adopts it as a tab.
        {"t": 10.9, "type": "tap", **at(60, 170)},
        {"t": 12.0, "type": "key", "name": "Tab", "ctrl": True},
        {"t": 12.4, "type": "key", "name": "l", "ctrl": True},
        {"t": 13.2, "type": "type", "text": f"{url}/second", "every": 0.02},
        {"t": 14.2, "type": "key", "name": "Enter"},
        {"t": 15.0, "type": "key", "name": "Left", "alt": True},
        {"t": 15.8, "type": "key", "name": "b", "ctrl": True},
        {"t": 16.8, "type": "key", "name": "t", "ctrl": True},
        {"t": 17.8, "type": "key", "name": "Escape"},
        {"t": 18.2, "type": "key", "name": "w", "ctrl": True},
        {"t": 18.9, "type": "key", "name": "q", "ctrl": True},
        {"t": 19.6, "type": "mark", "name": "end"},
    ]
    tmp = tempfile.mkdtemp(prefix="rune-live-")
    script, trace = f"{tmp}/script.json", f"{tmp}/trace.jsonl"
    with open(script, "w") as f:
        json.dump({"events": events}, f)
    env = dict(os.environ, OMASIUM_RUNE_TRACE=trace, OMASIUM_EPHEMERAL_CEF="1")
    env["OMASIUM_RUNE_PROFILE"] = f"{tmp}/profile"
    if args.software:
        env["OMASIUM_RUNE_SOFTWARE"] = "1"
    started = time.time()
    shell = subprocess.Popen([args.binary, url, "--window-script", script], env=env, cwd=tmp,
                             stdout=open(f"{tmp}/log", "w"), stderr=subprocess.STDOUT)
    if args.shots:
        os.makedirs(args.shots, exist_ok=True)
        output = ["-o", args.output] if args.output else []
        for when, name in [(4.2, "typing"), (6.6, "scrolled"), (9.9, "select"), (11.8, "child"), (13.1, "address"),
                           (15.86, "folding"), (16.6, "folded"), (17.6, "newtab"), (18.7, "closed")]:
            time.sleep(max(0, started + when - time.time()))
            subprocess.run(["grim", *output, f"{args.shots}/{name}.png"])
    try:
        code = shell.wait(started + 32 - time.time())
    except subprocess.TimeoutExpired:
        shell.terminate()
        code = shell.wait(10)

    lines = [json.loads(line) for line in open(trace)]
    counters = [l for l in lines if l["event"] == "counters"][-1:] or [{}]
    counters = counters[0]
    log = open(f"{tmp}/log").read()
    of = lambda what: [r[1] for r in reports if r[0] == what]
    scrolls = [(r[1], r[3]) for r in reports if r[0] == "scroll"]
    notch = [y for y, t in scrolls if 5.0 < t < 6.0]
    swipe = [(y, t) for y, t in scrolls if t > 6.0]
    lifted = [y for y, t in swipe if t < 6.3]
    coasted = max([y for y, t in swipe], default=0)
    paths = [p for p, _ in requests]
    frames = "software_frames" if args.software else "dmabuf_frames"
    checks = {
        "page got a real viewport": bool(of("show")) and of("show")[0][0] > 200,
        "typed text": "Hi there!" in of("input"),
        "ime preedit shown": "にほ" in of("composing"),
        "ime commit once": bool(of("input")) and of("input")[-1] == "Hi there!日本",
        "click lands where it was": bool(of("click")) and abs(of("click")[0][0] - 80) <= 1
                                    and abs(of("click")[0][1] - 228) <= 1,
        "one notch is 120 px": bool(notch) and abs(max(notch) - 120) <= 1,
        "swipe scrolls": bool(lifted) and max(lifted) > 200,
        "swipe coasts after lift": bool(lifted) and coasted > max(lifted) + 60,
        "Home key scrolls back": bool(swipe) and swipe[-1][0] == 0,
        "select popup picks": of("pick") == ["Two"],
        "target=_blank opens": "/child" in paths,
        "address navigates": "/second" in paths,
        "back returns": len(of("show")) >= 2,
        f"frames came as {frames}": counters.get(frames, 0) > 20,
        "no page bytes through the CPU": args.software or counters.get("cpu_upload_bytes") == 0,
        "no import failures": counters.get("import_failures") == 0,
        "clean exit": code == 0,
        "no panic": "panicked" not in log,
    }
    for name, ok in checks.items():
        print("ok  " if ok else "FAIL", name)
    print(json.dumps(counters))
    print({l["event"]: round(l["unix_ms"] - started * 1e3) for l in lines if l["event"] != "counters"})
    if not all(checks.values()):
        print("reports:", [(r[0], r[1], round(r[3], 2)) for r in reports if r[0] != "scroll"])
        print("scroll:", [(round(y), round(t, 2)) for y, t in scrolls][:12], "…", scrolls[-3:])
        print("requests:", requests, "\nexit", code, "\nlog:", log[-3000:], "\nin", tmp)
        sys.exit(1)


main()
