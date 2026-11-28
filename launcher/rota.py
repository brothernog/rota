"""ROTA launcher: prepares the title (shaders, GPU pipelines) and starts it, saying what it does.

Run: pythonw -I launcher/rota.py          (or rota.cmd at the repository root)
Look: pythonw -I launcher/rota.py --demo <an old warm log>  (replays the log, starts nothing)
Check: python -I launcher/rota.py --selftest
"""
import argparse
import json
import math
import mmap
import os
import re
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, "tools", "rota-profiler"))  # -I leaves our folders off the path
sys.path.insert(0, HERE)
from panel import FIRST_TIME, Prep, Tail, hms, rgb, short_line  # noqa: E402

APPDATA = os.path.join(os.environ.get("LOCALAPPDATA") or os.path.expanduser("~"), "ROTA")
SETTINGS = os.path.join(APPDATA, "launcher.json")
BRIEF = os.path.join(HERE, "test-brief.md")
LOGS = os.path.join(ROOT, "local", "logs")
NO_WINDOW = 0x08000000  # CREATE_NO_WINDOW: no console flashing up for each command

# ROTA's colours: dark blue and the overlay's red
PALETTE = {"BG": (10, 14, 26), "CARD": (17, 24, 42), "CARD2": (22, 31, 53), "LINE": (27, 37, 60),
           "HOVER": (34, 46, 74), "WHITE": (240, 242, 246), "DIM": (150, 160, 182), "DIMMER": (96, 108, 134),
           "RED": (255, 98, 88), "RED_HI": (255, 124, 114), "BLUE": (110, 152, 255), "YELLOW": (250, 204, 70)}
BG, CARD, CARD2, LINE, HOVER, WHITE, DIM, DIMMER, RED, RED_HI, BLUE, YELLOW = (rgb(*v) for v in PALETTE.values())
W, H = 820, 480

DEFAULTS = {"console": "series-s", "display": "1920x1080", "overlay": True, "water": False,
            "dlss": False, "dlss_dir": os.path.join(APPDATA, "dlss"), "adapter": None, "title_exe": None}

STEPS = [("shaders", "Shaders"), ("ask", "Library check"), ("make", "Driver pipelines"),
         ("library", "Pipeline library"), ("run", "Start")]
SAY = {
    "idle": ("Ready", "Start prepares what the title needs on this PC, then opens it in its own window."),
    "shaders": ("Translating shaders",
                "Turning the title's console shaders into PC shaders and keeping them in the cache. "
                "Only the first time, or after the translator changes: a few minutes."),
    "ask": ("Checking the pipeline library",
            "Looking up which GPU pipelines earlier starts already saved, so only the missing ones get compiled."),
    "make": ("Compiling GPU pipelines in the graphics driver",
             "The driver turns each set of shaders into code for your card. The first time after an update "
             "takes longer; later starts reuse them."),
    "library": ("Saving pipelines to the library",
                "Keeping the new pipelines so the next start loads them instead of compiling again."),
    "run": ("The title is running",
            "It opens in its own window. Close that window to stop. The overlay shows the frame rate; F10 hides it."),
}


# ---------------------------------------------------------------- pure helpers (tested)

def find_victory(root=ROOT):
    """(path, build) of the newest kind of build there is, diagnostics first; (None, None) if none."""
    for build in ("diag", "release"):
        p = os.path.join(root, "target", build, "victory.exe")
        if os.path.isfile(p):
            return p, build
    return None, None


def parse_config(text):
    """`victory config` output -> {game_dir, cache_dir, adapter}; a path that does not exist is None."""
    out = {"game_dir": None, "cache_dir": None, "adapter": None}
    for line in text.splitlines():
        k, sep, v = line.partition(":")
        k, v = k.strip(), v.strip()
        if not sep:
            continue
        if k in ("game_dir", "cache_dir"):
            out[k] = None if v.startswith("(") or v.endswith("(does not exist)") else v
            if k == "cache_dir" and v.endswith("(does not exist)"):
                out[k] = v[:-len("(does not exist)")].strip()  # no cache yet is fine: it is made
        elif k == "gpu.adapter" and v.isdigit():
            out["adapter"] = int(v)
    return out


RE_ADAPTER = re.compile(r"^(\d+)\s+(.+?) \((hardware|software), (\d+) MiB dedicated, .* (supported|unavailable)\)")


def parse_adapters(text):
    """`victory adapters` output -> [{index, name, mib}], hardware D3D12 cards only."""
    out = []
    for line in text.splitlines():
        m = RE_ADAPTER.match(line.strip())
        if m and m[3] == "hardware" and m[5] == "supported":
            out.append({"index": int(m[1]), "name": m[2], "mib": int(m[4])})
    return out


def pick_title_exe(game_dir):
    """The largest .exe right in game_dir: the title's main executable in a dump."""
    # shortcut: picks by size; the Change... button covers a dump where that is wrong
    try:
        exes = [os.path.join(game_dir, f) for f in os.listdir(game_dir) if f.lower().endswith(".exe")]
    except OSError:
        return None
    return max(exes, key=os.path.getsize) if exes else None


def has_dlss(exe):
    """Whether this victory.exe was built with the DLSS module (it names its folder variable)."""
    try:
        with open(exe, "rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m:
            return m.find(b"VICTORY_DLSS_DIR") >= 0
    except (OSError, ValueError):
        return False


def used_adapter(settings, config, adapters):
    if not adapters:
        return None
    want = settings.get("adapter")
    if want is None:
        want = config.get("adapter")
    return next((a for a in adapters if a["index"] == want), adapters[0])


def dlss_block(build_has, adapter, folder):
    """Why DLSS cannot be picked, or None when it can."""
    if not build_has:
        return "This build has no DLSS."
    if not adapter or "nvidia" not in adapter["name"].lower():
        return "Needs an NVIDIA RTX card."
    if not os.path.isfile(os.path.join(folder, "nvngx_dlss.dll")):
        return "Needs nvngx_dlss.dll in %s (see README)." % folder
    return None


def run_env(settings, dlss_ok, base=None):
    """The environment every step gets: the same for shaders, warm and run, so the warm-up fits the run."""
    env = dict(os.environ if base is None else base)

    def put(k, v):
        if v is None:
            env.pop(k, None)
        else:
            env[k] = v

    put("VICTORY_OVERLAY", None if settings["overlay"] else "0")
    put("VICTORY_WATER_LIGHT", "1" if settings["water"] else None)
    put("VICTORY_DISPLAY_MODE", settings["display"] or None)
    a = settings.get("adapter")
    if a is not None:
        env["VICTORY_ADAPTER"] = str(a)
    if settings["dlss"] and dlss_ok:
        env.update(VICTORY_UPSCALER="7", VICTORY_DLSS="1", VICTORY_DLSS_DIR=settings["dlss_dir"])
    return env


RE_COMMENT = re.compile(r"<!--.*?-->", re.S)
RE_KEY = re.compile(r"^\**([A-Z][\w ]{0,23}?)\**:\**\s+(.*)$")


def parse_brief(text):
    """Markdown subset -> [(kind, a, b)]: ("h1", text), ("h2", text), ("key", key, value),
    ("item", text), ("text", text), ("gap",). Empty list when nothing is left after comments."""
    out = []
    for raw in RE_COMMENT.sub("", text).splitlines():
        line = raw.strip()
        if not line:
            if out and out[-1][0] != "gap":
                out.append(("gap",))
            continue
        line = line.replace("**", "").replace("`", "") if not line.startswith("#") else line
        if line.startswith("## "):
            out.append(("h2", line[3:].strip()))
        elif line.startswith("# "):
            out.append(("h1", line[2:].strip()))
        elif line[:2] in ("- ", "* "):
            out.append(("item", line[2:].strip()))
        elif RE_KEY.match(line):
            m = RE_KEY.match(line)
            out.append(("key", m[1].strip(), m[2].strip()))
        else:
            out.append(("text", line))
    while out and out[-1][0] == "gap":
        out.pop()
    return out


def load_settings():
    s = dict(DEFAULTS)
    try:
        with open(SETTINGS, encoding="utf-8") as f:
            s.update({k: v for k, v in json.load(f).items() if k in DEFAULTS})
    except (OSError, ValueError):
        pass  # first start or a broken file: the defaults
    return s


def save_settings(s):
    os.makedirs(APPDATA, exist_ok=True)
    tmp = SETTINGS + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(s, f, indent=1)
    os.replace(tmp, SETTINGS)


def chip_state(key, step, step_done, shaders_cached):
    """'done', 'now' or 'todo' for a step chip, given the current step."""
    order = [k for k, _ in STEPS]
    if step is None:
        return "done" if key == "shaders" and shaders_cached else "todo"
    if key == "shaders" and shaders_cached:
        return "done"
    i, j = order.index(key), order.index(step)
    return "done" if i < j or (i == j and step_done) else "now" if i == j else "todo"


def tup(hexcol):
    return tuple(int(hexcol[i:i + 2], 16) for i in (1, 3, 5))


def mix(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def capsules(w, h, layers, bg):
    """Rows of colours: capsules [(x0, x1, radius, colour)] centred on the middle row, drawn in order
    over bg with anti-aliased edges (Tk's own ovals have none)."""
    cy, half = h / 2, []
    for y in range((h + 1) // 2):  # the lower half mirrors the upper
        py, row = y + 0.5, []
        for x in range(w):
            px, col = x + 0.5, bg
            for x0, x1, r, c in layers:
                a, b = (x0 + r, x1 - r) if x1 - x0 >= 2 * r else ((x0 + x1) / 2,) * 2
                d = math.hypot(a - px if px < a else px - b if px > b else 0.0, py - cy)
                cov = r + 0.5 - d
                if cov > 0:
                    col = c if cov >= 1 else mix(col, c, cov)
            row.append(col)
        half.append(row)
    return half + half[::-1][h % 2:]


def photo_data(rows):
    return " ".join("{%s}" % " ".join("#%02x%02x%02x" % c for c in row) for row in rows)


def selftest():
    cfg = parse_config("config file : x\ngame_dir    : D:\\g\ncache_dir   : D:\\c  (does not exist)\n"
                       "data_dir    : D:\\d\ngpu.adapter : 1\n")
    assert cfg == {"game_dir": "D:\\g", "cache_dir": "D:\\c", "adapter": 1}, cfg
    assert parse_config("game_dir    : (not set)\ngpu.adapter : automatic\n")["game_dir"] is None
    ads = parse_adapters("0  NVIDIA GeForce RTX 3050 (hardware, 8024 MiB dedicated, D3D12 feature level 12_0 supported)\n"
                         "1  Microsoft Basic Render Driver (software, 0 MiB dedicated, D3D12 feature level 12_0 supported)\n")
    assert ads == [{"index": 0, "name": "NVIDIA GeForce RTX 3050", "mib": 8024}], ads
    s = dict(DEFAULTS, adapter=None)
    assert used_adapter(s, {"adapter": None}, ads)["index"] == 0
    assert used_adapter(s, {"adapter": None}, []) is None
    assert dlss_block(False, ads[0], ".") == "This build has no DLSS."
    assert dlss_block(True, {"name": "AMD Radeon", "index": 0}, ".").startswith("Needs an NVIDIA")
    assert "nvngx_dlss.dll" in dlss_block(True, ads[0], os.path.join(HERE, "no-such-folder"))
    env = run_env(dict(DEFAULTS, overlay=False, dlss=True, adapter=0), True, base={"VICTORY_WATER_LIGHT": "1"})
    assert env["VICTORY_OVERLAY"] == "0" and "VICTORY_WATER_LIGHT" not in env
    assert (env["VICTORY_UPSCALER"], env["VICTORY_DLSS"], env["VICTORY_ADAPTER"]) == ("7", "1", "0")
    assert env["VICTORY_DISPLAY_MODE"] == "1920x1080"
    env = run_env(dict(DEFAULTS, dlss=True, display=""), False, base={"VICTORY_DISPLAY_MODE": "1x1"})
    assert "VICTORY_UPSCALER" not in env and "VICTORY_DISPLAY_MODE" not in env and "VICTORY_OVERLAY" not in env
    b = parse_brief("<!-- how to\nfill -->\n\n# Card steps\n\nTesting: stage 2\n**Look at:** shadows\n- one\nplain\n\n")
    assert b == [("h1", "Card steps"), ("gap",), ("key", "Testing", "stage 2"), ("key", "Look at", "shadows"),
                 ("item", "one"), ("text", "plain")], b
    assert parse_brief("<!-- only a comment -->\n\n") == []
    assert chip_state("shaders", None, False, True) == "done"
    assert chip_state("ask", "make", False, True) == "done"
    assert chip_state("make", "make", False, True) == "now"
    assert chip_state("make", "make", True, True) == "done"
    assert chip_state("run", "make", False, True) == "todo"
    with open(os.path.join(HERE, "test-brief.example.md"), encoding="utf-8") as f:
        assert parse_brief(f.read())  # the template renders
    rows = capsules(20, 8, [(0, 20, 4, (255, 0, 0))], (0, 0, 0))
    assert len(rows) == 8 and rows[4][10] == (255, 0, 0) and rows[0][0] == (0, 0, 0)
    assert 0 < rows[4][0][0] < 255  # the rounded end is blended, not stepped
    print("launcher selftest ok")


# ---------------------------------------------------------------- what a step reads from

class Job:
    """One command whose output goes to a log file; the UI tails the file. The process does not
    hang on our pipe, so closing the launcher never stops the title."""

    def __init__(self, args, log, env):
        os.makedirs(os.path.dirname(log), exist_ok=True)
        self.log = log
        with open(log, "wb") as f:
            self.proc = subprocess.Popen(args, cwd=ROOT, env=env, stdout=f, stderr=subprocess.STDOUT,
                                         stdin=subprocess.DEVNULL, creationflags=NO_WINDOW)
        self.tail = Tail(log)

    def read(self):
        return self.tail.read()

    def poll(self):
        return self.proc.poll()

    def stop(self):
        # warm starts worker processes of its own: the whole tree goes
        subprocess.run(["taskkill", "/PID", str(self.proc.pid), "/T", "/F"], capture_output=True,
                       creationflags=NO_WINDOW)


class Demo:
    """Replays a log over `secs` seconds, for a look at the launcher without running anything."""

    def __init__(self, lines, secs):
        self.lines, self.t0, self.secs, self.i = lines, time.time(), secs, 0

    def read(self):
        n = len(self.lines) if self.secs <= 0 else int(len(self.lines) * min(1.0, (time.time() - self.t0) / self.secs))
        new, self.i = self.lines[self.i:n], max(self.i, n)
        return new

    def poll(self):
        return 0 if self.i >= len(self.lines) and time.time() - self.t0 >= self.secs else None

    def stop(self):
        self.lines = self.lines[:self.i]


# ---------------------------------------------------------------- the window

def run_ui(demo=None, tab="play"):
    import ctypes
    import tkinter as tk
    from tkinter import filedialog
    from tkinter import font as tkfont

    try:  # our own taskbar group and icon, not Python's
        ctypes.windll.shell32.SetCurrentProcessExplicitAppUserModelID("brothernog.rota.launcher")
    except (AttributeError, OSError):
        pass
    # shortcut: no DPI awareness, Windows scales the window up on high-DPI screens (soft but laid out right)
    root = tk.Tk()
    root.title("ROTA")
    root.configure(bg=BG)
    root.resizable(False, False)
    sw, sh = root.winfo_screenwidth(), root.winfo_screenheight()
    root.geometry("%dx%d+%d+%d" % (W, H, (sw - W) // 2, (sh - H) // 3))
    try:
        os.makedirs(APPDATA, exist_ok=True)
        ico = os.path.join(APPDATA, "rota-2.ico")  # bump the number when icon.py draws something else
        if not os.path.isfile(ico):
            import icon
            icon.write_ico(ico)
        root.iconbitmap(default=ico)
    except Exception as e:  # no icon is no reason not to start
        print("launcher: icon: %s" % e, file=sys.stderr)
    root.overrideredirect(True)

    user32 = ctypes.windll.user32

    def hwnd():
        return user32.GetParent(root.winfo_id())

    def to_taskbar():
        # a borderless window is a tool window to Windows: make it an app window again
        root.update_idletasks()  # mapped first: Tk builds the window's frame only then
        h = hwnd()
        style = user32.GetWindowLongW(h, -20)  # GWL_EXSTYLE
        user32.SetWindowLongW(h, -20, (style & ~0x80) | 0x40000)  # -TOOLWINDOW +APPWINDOW
        # hidden and shown again so the taskbar sees the new style; through Win32, as Tk's own
        # withdraw/deiconify rebuilds the window as a tool window again
        user32.ShowWindow(h, 0)
        user32.ShowWindow(h, 5)

    root.after(10, to_taskbar)

    fams = set(tkfont.families())

    def font(size, weight="normal", family="Segoe UI"):
        return tkfont.Font(family=family if family in fams else "Segoe UI", size=size, weight=weight)

    F = {"word": font(15, "bold", "Segoe UI Black"), "sub": font(9), "tab": font(10), "tabsel": font(10, "bold"),
         "head": font(17, "bold", "Segoe UI Semibold"), "body": font(10), "small": font(9), "chip": font(9),
         "pct": font(20, "bold", "Segoe UI Semibold"), "mono": font(8, family="Consolas"),
         "btn": font(11, "bold", "Segoe UI Semibold"), "opt": font(10, "bold", "Segoe UI Semibold"),
         "h1": font(15, "bold", "Segoe UI Semibold"), "h2": font(11, "bold", "Segoe UI Semibold")}
    settings = load_settings()
    st = {"phase": "idle", "job": None, "prep": Prep(), "t0": None, "result": None, "result_col": DIM,
          "cached": None, "info": None, "busy": False}

    # ---- title bar
    bar = tk.Frame(root, bg=BG, height=44)
    bar.pack(fill="x")
    bar.pack_propagate(False)
    import icon
    bgt = PALETTE["BG"]
    mark = [[mix(bgt, (p[i + 2], p[i + 1], p[i]), p[i + 3] / 255) for i in range(0, len(p), 4)]
            for p in icon.render(30, tile=bgt)]  # the taskbar icon's mark, its tile the bar's colour
    logo_img = tk.PhotoImage(width=30, height=30)
    logo_img.put(photo_data(mark))
    logo = tk.Label(bar, image=logo_img, bg=BG)
    logo.image = logo_img
    logo.pack(side="left", padx=(16, 6))
    word = tk.Label(bar, text="ROTA", bg=BG, fg=WHITE, font=F["word"])
    word.pack(side="left")
    sub = tk.Label(bar, text="Redemption of Them All", bg=BG, fg=DIMMER, font=F["sub"])
    sub.pack(side="left", padx=(10, 0), pady=(4, 0))

    def bar_button(text, cmd, hover):
        b = tk.Label(bar, text=text, bg=BG, fg=DIM, font=font(11), width=5)
        b.pack(side="right", fill="y")
        b.bind("<Enter>", lambda e: b.configure(bg=hover, fg=WHITE))
        b.bind("<Leave>", lambda e: b.configure(bg=BG, fg=DIM))
        b.bind("<ButtonRelease-1>", lambda e: cmd())
        return b

    def close():
        if st["phase"] in ("shaders", "warm") and st["job"]:
            st["job"].stop()  # preparing stops with us; a running title does not
        root.destroy()

    bar_button("✕", close, rgb(196, 43, 28))
    bar_button("—", lambda: user32.ShowWindow(hwnd(), 6), HOVER)  # SW_MINIMIZE
    drag = {}
    for w in (bar, logo, word, sub):
        w.bind("<ButtonPress-1>", lambda e: drag.update(x=e.x_root - root.winfo_x(), y=e.y_root - root.winfo_y()))
        w.bind("<B1-Motion>", lambda e: root.geometry("+%d+%d" % (e.x_root - drag["x"], e.y_root - drag["y"])))
    tk.Frame(root, bg=LINE, height=1).pack(fill="x")

    # ---- tabs
    tabs_row = tk.Frame(root, bg=BG)
    tabs_row.pack(fill="x", padx=28, pady=(10, 0))
    tk.Frame(root, bg=LINE, height=1).pack(fill="x")
    body = tk.Frame(root, bg=BG)
    body.pack(fill="both", expand=True, padx=28, pady=(14, 18))
    pages, tab_labels = {}, {}

    def show(name):
        for k, (lab, line) in tab_labels.items():
            on = k == name
            lab.configure(fg=WHITE if on else DIM, font=F["tabsel"] if on else F["tab"])
            line.configure(bg=RED if on else BG)
        for k, p in pages.items():
            p.place_forget() if k != name else p.place(x=0, y=0, relwidth=1, relheight=1)

    def add_tab(name, text):
        f = tk.Frame(tabs_row, bg=BG)
        f.pack(side="left", padx=(0, 22))
        lab = tk.Label(f, text=text, bg=BG, fg=DIM, font=F["tab"], cursor="hand2")
        lab.pack()
        line = tk.Frame(f, bg=BG, height=2)
        line.pack(fill="x", pady=(4, 0))
        lab.bind("<ButtonRelease-1>", lambda e: show(name))
        tab_labels[name] = (lab, line)
        pages[name] = tk.Frame(body, bg=BG)
        return pages[name]

    play = add_tab("play", "Play")
    opts = add_tab("options", "Options")
    try:
        with open(BRIEF, encoding="utf-8") as f:
            brief = parse_brief(f.read())
    except OSError:
        brief = []
    brief_page = add_tab("brief", "What this build tests") if brief else None

    # ---- play page: a canvas, laid out by hand
    PW = W - 56
    c = tk.Canvas(play, bg=BG, highlightthickness=0, width=PW, height=H - 140)
    c.pack(fill="both", expand=True)
    head = c.create_text(0, 0, text="", anchor="nw", fill=WHITE, font=F["head"])
    pct = c.create_text(PW, 2, text="", anchor="ne", fill=WHITE, font=F["pct"])
    say = c.create_text(0, 38, text="", anchor="nw", fill=DIM, font=F["body"], width=PW - 120)
    dots = {}

    def dot_img(col):
        if col not in dots:
            dots[col] = tk.PhotoImage(width=10, height=10)
            dots[col].put(photo_data(capsules(10, 10, [(0, 10, 4.5, tup(col))], bgt)))
        return dots[col]

    chips, x = {}, 0
    for key, label in STEPS:
        dot = c.create_image(x, 104, image=dot_img(DIMMER), anchor="w")
        t = c.create_text(x + 16, 103.5, text=label, anchor="w", fill=DIMMER, font=F["chip"])
        chips[key] = (dot, t)
        x = c.bbox(t)[2] + 24
    by, bh = 126, 8
    bar_img = tk.PhotoImage(width=PW, height=bh)
    c.create_image(0, by, image=bar_img, anchor="nw")
    drawn = {"key": None}

    def draw_bar(x0, x1, col):
        """The track, and a fill from x0 to x1 (none when x1 <= x0); redrawn only on a change."""
        key = (int(x0), int(x1), col)
        if key == drawn["key"]:
            return
        drawn["key"] = key
        layers = [(0, PW, bh / 2, PALETTE["CARD"])]
        if x1 > x0:
            layers.append((x0, max(x1, x0 + bh), bh / 2, tup(col)))
        bar_img.put(photo_data(capsules(PW, bh, layers, bgt)))

    info = c.create_text(0, by + 22, text="", anchor="nw", fill=DIM, font=F["small"])
    note = c.create_text(0, by + 44, text="", anchor="nw", fill=YELLOW, font=F["small"], width=PW)
    c.create_rectangle(0, 196, PW, 262, fill=CARD, width=0)
    logt = c.create_text(12, 203, text="", anchor="nw", fill=DIMMER, font=F["mono"])
    exe_t = c.create_text(0, 290, text="", anchor="w", fill=DIMMER, font=F["small"])
    title_t = c.create_text(0, 310, text="", anchor="w", fill=DIMMER, font=F["small"])
    change = c.create_text(0, 310, text="Change…", anchor="w", fill=BLUE, font=F["small"])
    logs_t = c.create_text(0, 290, text="Logs", anchor="w", fill=BLUE, font=F["small"])
    for item in (change, logs_t):
        c.tag_bind(item, "<Enter>", lambda e: c.configure(cursor="hand2"))
        c.tag_bind(item, "<Leave>", lambda e: c.configure(cursor=""))

    def pick_exe(_e=None):
        game = (st["info"] or {}).get("config", {}).get("game_dir") or ROOT
        p = filedialog.askopenfilename(parent=root, title="The title's executable", initialdir=game,
                                       filetypes=[("Executable", "*.exe")])
        if p:
            settings["title_exe"] = os.path.normpath(p)
            save_settings(settings)

    def open_logs(_e=None):
        os.makedirs(LOGS, exist_ok=True)
        os.startfile(LOGS)

    c.tag_bind(change, "<ButtonRelease-1>", pick_exe)
    c.tag_bind(logs_t, "<ButtonRelease-1>", open_logs)
    btn = tk.Label(play, text="Start", bg=RED, fg=WHITE, font=F["btn"], width=12, pady=8, cursor="hand2")
    btn.place(relx=1, rely=1, anchor="se")

    # ---- what is known about this PC, read once in the background
    def gather():
        exe, build = find_victory()
        out = {"exe": exe, "build": build, "config": {}, "adapters": [], "dlss_build": False, "error": None}
        if exe:
            try:
                kw = dict(cwd=ROOT, capture_output=True, text=True, timeout=60, creationflags=NO_WINDOW)
                cfg = subprocess.run([exe, "config"], **kw)
                out["config"] = parse_config(cfg.stdout)
                if cfg.returncode:
                    out["error"] = (cfg.stderr.strip().splitlines() or ["victory config failed"])[-1]
                out["adapters"] = parse_adapters(subprocess.run([exe, "adapters"], **kw).stdout)
            except (OSError, subprocess.SubprocessError) as e:
                out["error"] = str(e)
            out["dlss_build"] = has_dlss(exe)
        cache = out["config"].get("cache_dir")
        shaders = os.path.join(cache, "shaders") if cache else None
        out["cached"] = bool(shaders and os.path.isdir(shaders) and any(os.scandir(shaders)))
        st["info"] = out

    if demo:
        st["info"] = {"exe": os.path.join(ROOT, "target", "diag", "victory.exe"), "build": "diag",
                      "config": {"game_dir": ROOT}, "adapters": [{"index": 0, "name": "NVIDIA GeForce RTX 3050",
                                                                  "mib": 8024}],
                      "dlss_build": False, "cached": True, "error": None}
    else:
        threading.Thread(target=gather, daemon=True).start()

    picked = {}

    def title_exe():
        p = settings.get("title_exe")
        game = (st["info"] or {}).get("config", {}).get("game_dir")
        key = (p, game)
        if key not in picked:  # asked each tick: the folder is listed once per setting
            picked.clear()
            picked[key] = p if p and os.path.isfile(p) else pick_title_exe(game) if game else None
        return picked[key]

    def blocker():
        """What keeps Start from working, in words, or None."""
        i = st["info"]
        if i is None:
            return "Looking at this PC…"
        if not i["exe"]:
            return "No victory.exe yet. Build it first (see README, Build and run)."
        if i["error"]:
            return "victory config: " + i["error"]
        if not i["config"].get("game_dir"):
            return "No game_dir. Copy victory.example.toml to victory.toml and point it at your copy."
        if not demo and not title_exe():
            return "No executable found in game_dir. Use Change… to pick it."
        return None

    def dlss_reason():
        i = st["info"] or {}
        return dlss_block(i.get("dlss_build"), used_adapter(settings, i.get("config", {}), i.get("adapters", [])),
                          settings["dlss_dir"])

    def stamp():
        return time.strftime("%Y%m%d-%H%M%S")

    def start_step(phase):
        i = st["info"]
        st["phase"], st["prep"], st["t0"] = phase, Prep(), time.time()
        env = run_env(settings, dlss_reason() is None)
        exe, build = i["exe"], i["build"]
        if demo:
            if phase == "warm":
                with open(demo, encoding="utf-8", errors="replace") as f:
                    st["job"] = Demo(f.read().splitlines(), 45)
            else:
                st["job"] = Demo(["(demo: nothing is started)"], 8)
            return
        if phase == "shaders":
            st["job"] = Job([exe, "shaders"], os.path.join(LOGS, "shaders-%s-%s.log" % (build, stamp())), env)
        elif phase == "warm":
            st["job"] = Job([exe, "warm", "--used"], os.path.join(LOGS, "warm-%s-%s.log" % (build, stamp())), env)
        else:
            log = os.path.join(LOGS, "run-%s-%s-%s.log" % (settings["console"], build, stamp()))
            env["VICTORY_OVERLAY_CSV"] = os.path.splitext(log)[0] + ".csv"  # panel.py follows it
            st["job"] = Job([exe, "run", title_exe(), "--console", settings["console"], "--execute"], log, env)

    def title_running():
        r = subprocess.run(["tasklist", "/FI", "IMAGENAME eq victory.exe", "/NH"], capture_output=True, text=True,
                           creationflags=NO_WINDOW)
        return "victory.exe" in r.stdout.lower()

    def on_button(_e=None):
        if st["phase"] in ("shaders", "warm"):
            st["job"].stop()
            st["phase"], st["result"], st["result_col"] = "idle", "Stopped. Start goes on where it stopped.", YELLOW
            return
        if st["phase"] == "run" or blocker():
            return
        if not demo and title_running():
            st["result"], st["result_col"] = "The title is already running. Close it first.", YELLOW
            return
        st["result"], st["first"] = None, False
        start_step("warm" if st["info"]["cached"] else "shaders")

    btn.bind("<ButtonRelease-1>", on_button)

    def step_key():
        if st["phase"] == "run":
            return "run"
        if st["phase"] == "shaders":
            return "shaders"
        if st["phase"] == "warm":
            return st["prep"].step or "ask"
        return None

    def tick_play(now):
        job, p = st["job"], st["prep"]
        if st["phase"] in ("shaders", "warm", "run") and job:
            for l in job.read():
                p.feed(l)
            code = job.poll()
            if code is not None:
                for l in job.read():
                    p.feed(l)
                if code and not demo:
                    if st["phase"] == "run":  # how a title's own exit ends is not known: no alarm
                        st["result_col"] = DIM
                        st["result"] = "The title closed after %s (exit code %d; the log is in Logs)." % (
                            hms(now - st["t0"]), code)
                    else:
                        what = {"shaders": "Translating shaders", "warm": "Preparing"}[st["phase"]]
                        st["result_col"] = RED
                        st["result"] = "%s stopped with code %d. The log says why (Logs)." % (what, code)
                    st["phase"] = "idle"
                elif st["phase"] == "shaders":
                    st["info"]["cached"] = True
                    start_step("warm")
                elif st["phase"] == "warm":
                    st["first"] = p.first_time
                    start_step("run")
                else:
                    st["phase"], st["result_col"] = "idle", DIM
                    st["result"] = "The title closed after %s." % hms(now - st["t0"])
        key = step_key()
        block = blocker()
        title, text = SAY[key or "idle"]
        if key is None:
            text = block or st["result"] or text
        c.itemconfigure(head, text=title if key or not block else "Not ready")
        c.itemconfigure(say, text=text, fill=(YELLOW if block and key is None else
                                               st["result_col"] if key is None and st["result"] else DIM))
        cached = bool((st["info"] or {}).get("cached"))
        for k, (dot, t) in chips.items():
            s = chip_state(k, key, p.step_done if key in ("ask", "make", "library", "shaders") else False, cached)
            col = {"done": BLUE, "now": RED, "todo": DIMMER}[s]
            c.itemconfigure(dot, image=dot_img(col))
            c.itemconfigure(t, fill=WHITE if s != "todo" else DIMMER)
        if key in ("shaders", "ask", "make", "library"):
            ok = p.step_done
            frac = 1.0 if ok else (p.done / p.total if p.total else 0.0)
            if not ok and not p.total:  # no total known (shaders, or before the first count): a sliding block
                x0 = int(now * 160) % (PW + 140) - 140
                draw_bar(max(0, x0), min(PW, x0 + 140), RED)
                c.itemconfigure(pct, text="")
            else:
                draw_bar(0, PW * frac, RED)
                c.itemconfigure(pct, text="%d%%" % int(frac * 100))
            eta = p.eta(now)
            elapsed = p.secs if ok else p.secs + (now - p.stamp if p.step else 0)
            count = ("%s of %s" % (format(p.done, ","), format(p.total, ","))) if p.total else format(p.done, ",")
            c.itemconfigure(info, text="%s      elapsed %s      about %s left" % (
                count, hms(elapsed), hms(eta) if eta is not None else "--:--") if p.step else "starting…")
        elif key == "run":
            draw_bar(0, PW, BLUE)
            c.itemconfigure(pct, text="")
            c.itemconfigure(info, text="running for %s" % hms(now - st["t0"]))
        else:
            draw_bar(0, 0, RED)
            c.itemconfigure(pct, text="")
            c.itemconfigure(info, text="")
        c.itemconfigure(note, text=FIRST_TIME if (p.first_time or (key == "run" and st.get("first"))) else "")
        lines = p.lines[-4:] if key else []
        c.itemconfigure(logt, text="\n".join(short_line(l)[:118] for l in lines) if lines else
                        "The steps' output shows here; the full logs are in local\\logs.")
        i = st["info"] or {}
        if i.get("exe"):
            rel = os.path.relpath(i["exe"], ROOT)
            c.itemconfigure(exe_t, text="Layer  %s  (%s build)" % (rel, "diagnostics" if i["build"] == "diag" else "release"))
        else:
            c.itemconfigure(exe_t, text="Layer  not built yet")
        te = title_exe() or ("title.exe" if demo else None)
        c.itemconfigure(title_t, text="Title  " + (os.path.basename(te) if te else "not found"))
        c.coords(change, c.bbox(title_t)[2] + 12, 310)
        c.coords(logs_t, c.bbox(exe_t)[2] + 12, 290)
        busy = st["phase"] in ("shaders", "warm")
        if busy:
            btn.configure(text="Stop", bg=CARD2, fg=RED, cursor="hand2")
        elif st["phase"] == "run":
            btn.configure(text="Running", bg=CARD2, fg=DIM, cursor="")
        elif block:
            btn.configure(text="Start", bg=CARD2, fg=DIMMER, cursor="")
        else:
            btn.configure(text="Start", bg=RED, fg=WHITE, cursor="hand2")

    # ---- options page
    rows = {}

    def opt_row(key, title, text):
        f = tk.Frame(opts, bg=BG)
        f.pack(fill="x")
        left = tk.Frame(f, bg=BG)
        left.pack(side="left", fill="x", expand=True, pady=5)
        tk.Label(left, text=title, bg=BG, fg=WHITE, font=F["opt"], anchor="w").pack(fill="x")
        desc = tk.Label(left, text=text, bg=BG, fg=DIM, font=F["small"], anchor="w", justify="left", wraplength=500)
        desc.pack(fill="x")
        right = tk.Frame(f, bg=BG)
        right.pack(side="right")
        tk.Frame(opts, bg=LINE, height=1).pack(fill="x")
        rows[key] = (right, desc, text)
        return right

    def segmented(parent, key, choices):
        f = tk.Frame(parent, bg=CARD)
        f.pack(side="right")
        labs = []

        def paint():
            for (v, _), lab in zip(choices, labs):
                on = settings[key] == v
                lab.configure(bg=HOVER if on else CARD, fg=WHITE if on else DIM)

        def pick(v):
            settings[key] = v
            save_settings(settings)
            paint()

        for v, text in choices:
            lab = tk.Label(f, text=text, bg=CARD, fg=DIM, font=F["small"], padx=12, pady=5, cursor="hand2")
            lab.pack(side="left", padx=2, pady=2)
            lab.bind("<ButtonRelease-1>", lambda e, v=v: pick(v))
            labs.append(lab)
        paint()
        return f, paint

    switches = {}

    def switch_img(state):
        """The toggle's look: 'on', 'off' or 'locked' (cannot be picked)."""
        if state not in switches:
            track, knob, kx = {"on": ("RED", "WHITE", 20), "off": ("HOVER", "DIM", 2),
                               "locked": ("CARD", "HOVER", 2)}[state]
            switches[state] = tk.PhotoImage(width=40, height=22)
            switches[state].put(photo_data(capsules(40, 22, [(0, 40, 11, PALETTE[track]),
                                                             (kx + 1, kx + 19, 8, PALETTE[knob])], bgt)))
        return switches[state]

    def toggle(parent, key, enabled=lambda: True):
        cv = tk.Label(parent, image=switch_img("off"), bg=BG, cursor="hand2", borderwidth=0)
        cv.pack(side="right")

        def paint():
            ok = enabled()
            state = ("on" if settings[key] else "off") if ok else "locked"
            if getattr(cv, "state", None) != state:  # called each tick for DLSS: only on a change
                cv.state = state
                cv.configure(image=switch_img(state), cursor="hand2" if ok else "")

        def flip(_e):
            if enabled():
                settings[key] = not settings[key]
                save_settings(settings)
                paint()

        cv.bind("<ButtonRelease-1>", flip)
        paint()
        return paint

    r = opt_row("console", "Console profile",
                "The console the title believes it runs on. Series S plans for less memory: best on 8 GB cards.")
    segmented(r, "console", [("series-s", "Series S"), ("series-x", "Series X")])
    r = opt_row("display", "Display mode",
                "The screen size the title is told about. The measured numbers use 1080p.")
    segmented(r, "display", [("1920x1080", "1080p"), ("2560x1440", "1440p"), ("", "4K")])
    r = opt_row("overlay", "Performance overlay",
                "Frame rate and where each frame's time goes, in a small window over the title. F10 hides it.")
    toggle(r, "overlay")
    r = opt_row("water", "Water light",
                "Runs the water's tiled light, left out on NVIDIA cards where it breaks the open sea. For testing.")
    toggle(r, "water")
    r = opt_row("dlss", "DLSS", "NVIDIA's upscaler in place of the title's own. Experimental.")
    folder = tk.Label(r, text="Folder…", bg=BG, fg=BLUE, font=F["small"], cursor="hand2")
    folder.pack(side="right", padx=(0, 14))
    paint_dlss = toggle(r, "dlss", lambda: dlss_reason() is None)

    def pick_dlss(_e):
        d = filedialog.askdirectory(parent=root, title="Folder with nvngx_dlss.dll", initialdir=settings["dlss_dir"])
        if d:
            settings["dlss_dir"] = os.path.normpath(d)
            save_settings(settings)

    folder.bind("<ButtonRelease-1>", pick_dlss)
    gpu_row = opt_row("adapter", "Graphics card",
                      "Which card runs the title. After a change, the next start compiles that card's pipelines.")
    gpu = {"seg": None, "n": -1}
    tk.Label(opts, text="Changes apply on the next start; preparing uses the same settings as the title.",
             bg=BG, fg=DIMMER, font=F["small"], anchor="w").pack(fill="x", pady=(10, 0))

    def tick_options():
        i = st["info"] or {}
        ads = i.get("adapters", [])
        if gpu["n"] != len(ads):  # the list arrives from the background read
            gpu["n"] = len(ads)
            if gpu["seg"]:
                gpu["seg"].destroy()
            gpu["seg"] = segmented(gpu_row, "adapter", [(None, "Automatic")] + [
                (a["index"], "%d · %s" % (a["index"], a["name"].replace("NVIDIA ", "").replace("GeForce ", "")[:22]))
                for a in ads])[0]
        why = dlss_reason() if i else "Looking at this PC…"
        _, desc, text = rows["dlss"]
        desc.configure(text=text + ("  " + why if why else ""), fg=DIM)
        paint_dlss()

    # ---- brief page
    if brief_page:
        tx = tk.Text(brief_page, bg=BG, fg=WHITE, font=F["body"], wrap="word", borderwidth=0, highlightthickness=0,
                     tabs=(130,), spacing1=2, spacing3=2, cursor="arrow")
        tx.pack(fill="both", expand=True)
        tx.tag_configure("h1", font=F["h1"], foreground=WHITE, spacing3=8)
        tx.tag_configure("h2", font=F["h2"], foreground=WHITE, spacing1=8, spacing3=2)
        tx.tag_configure("key", font=F["opt"], foreground=BLUE)
        tx.tag_configure("val", foreground=WHITE, lmargin2=130)
        tx.tag_configure("item", foreground=WHITE, lmargin1=8, lmargin2=24)
        tx.tag_configure("text", foreground=DIM)
        tx.tag_configure("gap", font=font(4))
        for kind, *a in brief:
            if kind == "key":
                tx.insert("end", a[0], "key")
                tx.insert("end", "\t" + a[1] + "\n", "val")
            elif kind == "item":
                tx.insert("end", "•  " + a[0] + "\n", "item")
            elif kind == "gap":
                tx.insert("end", "\n", "gap")
            else:
                tx.insert("end", a[0] + "\n", kind)
        tx.configure(state="disabled")
        tk.Label(brief_page, text="From launcher/test-brief.md", bg=BG, fg=DIMMER, font=F["small"]).place(
            relx=1, rely=1, anchor="se")

    def tick():
        try:
            now = time.time()
            tick_play(now)
            tick_options()
        except Exception as e:  # keep the window alive on a file in flux
            print("launcher: %s" % e, file=sys.stderr)
        # 20 a second while preparing (the bar moves), else 2: light beside a running title
        root.after(50 if st["phase"] in ("shaders", "warm") else 500, tick)

    show(tab if tab in pages else "play")
    if demo:
        root.after(800, on_button)
    tick()
    root.mainloop()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--demo", metavar="LOG", help="replay a warm log; starts nothing")
    ap.add_argument("--tab", default="play", choices=["play", "options", "brief"])
    a = ap.parse_args()
    if a.selftest:
        selftest()
    else:
        run_ui(a.demo, a.tab)


if __name__ == "__main__":
    main()
