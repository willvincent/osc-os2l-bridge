#!/usr/bin/env python3
"""Takes the manual's screenshots of the real UI in headless Chromium, against the Vite dev server
(src/dev-mock.js stands in for the Tauri backend; ?demo fills in a MIDI setup), and turns them into
the JPEGs in docs/manual/images/.

    python3 docs/manual/shots.py                  # every shot, then convert
    python3 docs/manual/shots.py --only=main,midi # just these shots

Nothing in the app is changed. Chromium gets a throwaway profile; Vite is started on port 5423
(must be free; the real dev server's 1420 is left alone) and stopped afterwards. Shots are light scheme, device scale 2, the window ~680 px wide.
Pins: for shots that name elements, their centres in percent of the picture are printed at the end,
for the chapters' <span class="pin" style="left:x%;top:y%">n</span>.
Needs node + `npm install`, ImageMagick (`magick`) and Chromium or Chrome (131+).
"""
import base64
import json
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
IMAGES = HERE / "images"
PORT = 5423
BASE = "http://localhost:%d" % PORT
BROWSERS = ["/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "chromium", "google-chrome", "chrome"]


def browser() -> str:
    for b in BROWSERS:
        if pathlib.Path(b).exists() or shutil.which(b):
            return b
    sys.exit("No Chromium / Chrome found (see BROWSERS in shots.py)")


def port_free() -> bool:
    return subprocess.run(["lsof", "-nP", "-iTCP:%d" % PORT, "-sTCP:LISTEN"], capture_output=True).returncode != 0


def start_vite(tmp: pathlib.Path) -> subprocess.Popen:
    vite = ROOT / "node_modules/.bin/vite"
    if not vite.exists():
        sys.exit("Run `npm install` first (no node_modules/.bin/vite)")
    if not port_free():
        sys.exit("Port %d is busy: stop the running dev server first" % PORT)
    log = open(tmp / "vite.log", "a")
    p = subprocess.Popen([str(vite), "--host", "127.0.0.1", "--port", str(PORT), "--strictPort"], cwd=str(ROOT), stdout=log, stderr=log, start_new_session=True)
    for _ in range(100):
        try:
            urllib.request.urlopen(BASE + "/", timeout=1)
            return p
        except Exception:
            time.sleep(0.2)
    stop(p)
    sys.exit("Vite didn't start: see %s" % (tmp / "vite.log"))


def stop(p: subprocess.Popen) -> None:
    try:
        os.killpg(p.pid, signal.SIGTERM)
        p.wait(5)
    except ProcessLookupError:
        pass
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)


# ---- Chromium over the DevTools pipe (fd 3 in, fd 4 out; NUL-terminated JSON) -------------------
class Chrome:
    def __init__(self, tmp: pathlib.Path):
        r_in, self.w = os.pipe()     # we write, Chromium reads on fd 3
        self.r, w_out = os.pipe()    # Chromium writes on fd 4, we read

        def fds():
            os.dup2(os.dup(r_in), 3)
            os.dup2(os.dup(w_out), 4)
        self.p = subprocess.Popen([browser(), "--headless=new", "--remote-debugging-pipe", "--no-first-run",
                                   "--no-default-browser-check", "--user-data-dir=%s" % (tmp / "profile"),
                                   "--disable-extensions", "--mute-audio", "about:blank"],
                                  preexec_fn=fds, pass_fds=(3, 4), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        os.close(r_in)
        os.close(w_out)
        self.buf, self.n, self.session = b"", 0, None
        target = self.call("Target.createTarget", {"url": "about:blank"}, root=True)["targetId"]
        self.session = self.call("Target.attachToTarget", {"targetId": target, "flatten": True}, root=True)["sessionId"]
        for d in ("Page.enable", "Runtime.enable"):
            self.call(d)

    def call(self, method: str, params: dict | None = None, root: bool = False) -> dict:
        self.n += 1
        msg = {"id": self.n, "method": method, "params": params or {}}
        if self.session and not root:
            msg["sessionId"] = self.session
        os.write(self.w, json.dumps(msg).encode() + b"\0")
        while True:
            while b"\0" not in self.buf:
                chunk = os.read(self.r, 1 << 20)
                if not chunk:
                    sys.exit("Chromium closed the pipe")
                self.buf += chunk
            raw, self.buf = self.buf.split(b"\0", 1)
            m = json.loads(raw)
            if m.get("id") == self.n:
                if "error" in m:
                    raise RuntimeError("%s: %s" % (method, m["error"]))
                return m.get("result", {})

    def js(self, expr: str):
        r = self.call("Runtime.evaluate", {"expression": expr, "awaitPromise": True, "returnByValue": True, "userGesture": True})
        if "exceptionDetails" in r:
            raise RuntimeError("js failed: %s\n%s" % (expr[:200], r["exceptionDetails"].get("exception", {}).get("description")))
        return r.get("result", {}).get("value")

    def wait(self, expr: str, timeout: float = 8) -> None:
        end = time.time() + timeout
        while time.time() < end:
            if self.js("!!(%s)" % expr):
                return
            time.sleep(0.1)
        raise RuntimeError("timed out waiting for: " + expr)

    def size(self, w: int, h: int) -> None:
        self.call("Emulation.setDeviceMetricsOverride", {"width": w, "height": h, "deviceScaleFactor": 2, "mobile": False})
        self.call("Emulation.setEmulatedMedia", {"features": [{"name": "prefers-color-scheme", "value": "light"},
                                                              {"name": "prefers-reduced-motion", "value": "reduce"}]})

    def go(self, url: str) -> None:
        self.call("Page.navigate", {"url": url})
        time.sleep(0.5)
        self.wait("document.readyState === 'complete'")

    def shot(self, path: pathlib.Path, clip: dict) -> None:
        p = {"format": "png", "captureBeyondViewport": False, "clip": dict(clip, scale=1)}
        path.write_bytes(base64.b64decode(self.call("Page.captureScreenshot", p)["data"]))

    def close(self) -> None:
        try:
            self.call("Browser.close", root=True)
        except Exception:
            pass
        try:
            self.p.wait(5)
        except subprocess.TimeoutExpired:
            self.p.kill()


def click(c: Chrome, expr: str, pause: float = 0.4) -> None:
    if not c.js("(() => { const e = %s; if (!e) return false; e.click(); return true; })()" % expr):
        raise RuntimeError("nothing to click: " + expr)
    time.sleep(pause)


def by_text(sel: str, text: str) -> str:
    return "[...document.querySelectorAll(%s)].find((e) => e.textContent.includes(%s))" % (json.dumps(sel), json.dumps(text))


# ---- the shots ---------------------------------------------------------------------------------
# name: (url query, steps before the picture, selector of the content to crop to, pins)
# Pins are JS expressions for the element each pin marks (its centre).
def open_tab(label: str):
    def steps(c: Chrome) -> None:
        click(c, "document.querySelector('[aria-label=\"Settings\"]')")
        click(c, by_text("[role=tab]", label))
    return steps


def sections_steps(c: Chrome) -> None:
    open_tab("Sections")(c)


SHOTS = {
    "main": ("?state=connected&demo", lambda c: time.sleep(1.5), "main",
             [by_text("span.driving", "Driving"), by_text("button.lighting", "MIDI lighting"), "document.querySelector('.deck .row.small span:last-child')", "document.querySelector('.deck.mixer')"]),
    "settings-connection": ("?demo", open_tab("Connection"), ".panel",
                            [by_text("label.check", "MIDI only"), "document.querySelector('[name=target]')", "document.getElementById('port')"]),
    "settings-midi": ("?demo", open_tab("MIDI"), ".panel",
                      [by_text("label.check", "Send MIDI on section change"), "document.getElementById('midi-out')", by_text("label.check", "Send MIDI Clock"),
                       "document.getElementById('ease')", "document.getElementById('pause-in')", by_text("button", "Export SoundSwitch")],
                      {"bottom": by_text("h2", "Test / learn")}),
    "settings-test": ("?demo", open_tab("MIDI"), ".panel", [by_text("button.tst", "Group 1"), "document.querySelector('.slots .tst')"],
                      {"top": by_text("h2", "Test / learn"), "bottom": by_text("h4", "Bank 2")}),
    "settings-sections": ("?demo", open_tab("Sections"), ".panel",
                          ["document.getElementById('tbl')", by_text("button.small", "Add BPM"), "document.querySelector('select[aria-label=\"Chorus autoloop bank\"]')", by_text("button.disclose", "Choose loops")]),
    "settings-advanced": ("?demo", open_tab("Advanced"), ".panel", ["document.getElementById('offset')"]),
}


# The README's pictures (docs/screenshots/*.png): same shots, lossless but optimised.
README_SHOTS = {"main": "status", "settings-connection": "settings-connection", "settings-midi": "settings-midi",
                "settings-test": "settings-test", "settings-sections": "settings-sections"}


def take(c: Chrome, name: str, tmp: pathlib.Path, pins_out: dict) -> None:
    query, steps, root, pins, *extra = SHOTS[name]
    crop = extra[0] if extra else {}
    c.size(700, 2600)
    c.go(BASE + "/" + query)
    c.wait("document.querySelector('main')")
    time.sleep(0.5)
    steps(c)
    time.sleep(0.5)
    # Crop to the content, not the tall viewport: the tab body's last card sets the bottom edge.
    rect = c.js("""(() => {
      const main = document.querySelector('main').getBoundingClientRect();
      const body = document.querySelector('.tabpanel:not([hidden]) .body');
      const bottom = body ? body.getBoundingClientRect().bottom + 12 : main.bottom;
      const x = Math.max(0, main.left - 14), y = 0;
      return {x, y, width: Math.min(innerWidth, main.right + 14) - x, height: Math.min(bottom + 8, innerHeight) - y};
    })()""")
    if "top" in crop:
        top = c.js("%s.getBoundingClientRect().top - 8" % crop["top"])
        rect["y"], rect["height"] = top, rect["height"] - top
    if "bottom" in crop:
        rect["height"] = c.js("%s.getBoundingClientRect().top - 12" % crop["bottom"]) - rect["y"]
    png = tmp / (name + ".png")
    c.shot(png, rect)
    marks = []
    for expr in pins:
        r = c.js("(() => { const e = %s; if (!e) return null; const r = e.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; })()" % expr)
        if r:
            marks.append((round((r[0] - rect["x"]) / rect["width"] * 100, 1), round((r[1] - rect["y"]) / rect["height"] * 100, 1)))
        else:
            marks.append(None)
    pins_out[name] = marks
    IMAGES.mkdir(exist_ok=True)
    if name in README_SHOTS:
        out = ROOT / "docs" / "screenshots" / (README_SHOTS[name] + ".png")
        subprocess.run(["magick", str(png), "-strip", "-colors", "128", "-define", "png:compression-level=9", str(out)], check=True)
    subprocess.run(["magick", str(png), "-background", "white", "-alpha", "remove", "-quality", "86", str(IMAGES / (name + ".jpg"))], check=True)


def main() -> None:
    only = next((a.split("=")[1].split(",") for a in sys.argv if a.startswith("--only=")), list(SHOTS))
    if not shutil.which("magick"):
        sys.exit("ImageMagick (magick) is needed to write the JPEGs")
    tmp = pathlib.Path(tempfile.mkdtemp(prefix="manual-shots-"))
    vite, chrome, pins = None, None, {}
    try:
        vite = start_vite(tmp)
        chrome = Chrome(tmp)
        for name in only:
            take(chrome, name, tmp, pins)
            print("shot", name)
    finally:
        if chrome:
            chrome.close()
        if vite:
            stop(vite)
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps(pins, indent=1))


if __name__ == "__main__":
    main()
