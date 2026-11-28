"""ROTA's window look, shared by the launcher and the profiler panel: the colours, a borderless
window with our own title bar (logo, name, minimize, close, drag to move) that keeps its place on
the taskbar with our icon, and anti-aliased round shapes (Tk's own ovals have none)."""
import math
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
APPDATA = os.path.join(os.environ.get("LOCALAPPDATA") or os.path.expanduser("~"), "ROTA")

# ROTA's colours: dark blue and the overlay's red
PALETTE = {"BG": (10, 14, 26), "CARD": (17, 24, 42), "CARD2": (22, 31, 53), "LINE": (27, 37, 60),
           "HOVER": (34, 46, 74), "WHITE": (240, 242, 246), "DIM": (150, 160, 182), "DIMMER": (96, 108, 134),
           "RED": (255, 98, 88), "RED_HI": (255, 124, 114), "BLUE": (110, 152, 255), "YELLOW": (250, 204, 70)}


def hexcol(c):
    return "#%02x%02x%02x" % c


BG, CARD, CARD2, LINE, HOVER, WHITE, DIM, DIMMER, RED, RED_HI, BLUE, YELLOW = (hexcol(v) for v in PALETTE.values())


def tup(c):
    return tuple(int(c[i:i + 2], 16) for i in (1, 3, 5))


def mix(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def capsules(w, h, layers, bg):
    """Rows of colours: capsules [(x0, x1, radius, colour)] centred on the middle row, drawn in order
    over bg with anti-aliased edges."""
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


def app_id(name):
    """Our own taskbar group and icon, not Python's. Call before the window is made."""
    try:
        import ctypes
        ctypes.windll.shell32.SetCurrentProcessExplicitAppUserModelID("brothernog.rota." + name)
    except (AttributeError, OSError):
        pass


def dress(root, subtitle, on_close, word_font, sub_font, resizable=False):
    """Makes `root` borderless with our title bar on top; returns (bar, subtitle label).
    Pack the window's content after this call. `root.title()` stays the window's text
    (the taskbar's tooltip, and what scripts find the window by)."""
    import ctypes
    import tkinter as tk
    from tkinter import font as tkfont

    root.configure(bg=BG)
    try:
        os.makedirs(APPDATA, exist_ok=True)
        ico = os.path.join(APPDATA, "rota-2.ico")  # bump the number when icon.py draws something else
        if not os.path.isfile(ico):
            sys.path.insert(0, HERE)
            import icon
            icon.write_ico(ico)
        root.iconbitmap(default=ico)
    except Exception as e:  # no icon is no reason not to start
        print("rota: icon: %s" % e, file=sys.stderr)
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

    bar = tk.Frame(root, bg=BG, height=44)
    bar.pack(fill="x")
    bar.pack_propagate(False)
    sys.path.insert(0, HERE)
    import icon
    bgt = PALETTE["BG"]
    mark = [[mix(bgt, (p[i + 2], p[i + 1], p[i]), p[i + 3] / 255) for i in range(0, len(p), 4)]
            for p in icon.render(30, tile=bgt)]  # the taskbar icon's mark, its tile the bar's colour
    logo_img = tk.PhotoImage(width=30, height=30)
    logo_img.put(photo_data(mark))
    logo = tk.Label(bar, image=logo_img, bg=BG)
    logo.image = logo_img
    logo.pack(side="left", padx=(16, 6))
    word = tk.Label(bar, text="ROTA", bg=BG, fg=WHITE, font=word_font)
    word.pack(side="left")
    sub = tk.Label(bar, text=subtitle, bg=BG, fg=DIMMER, font=sub_font, anchor="w")
    sub.pack(side="left", padx=(10, 0), pady=(4, 0))

    def button(text, cmd, hover):
        b = tk.Label(bar, text=text, bg=BG, fg=DIM, font=tkfont.Font(family="Segoe UI", size=11), width=5)
        b.pack(side="right", fill="y")
        b.bind("<Enter>", lambda e: b.configure(bg=hover, fg=WHITE))
        b.bind("<Leave>", lambda e: b.configure(bg=BG, fg=DIM))
        b.bind("<ButtonRelease-1>", lambda e: cmd())

    button("✕", on_close, "#c42b1c")
    button("—", lambda: user32.ShowWindow(hwnd(), 6), HOVER)  # SW_MINIMIZE
    drag = {}
    for w in (bar, logo, word, sub):
        w.bind("<ButtonPress-1>", lambda e: drag.update(x=e.x_root - root.winfo_x(), y=e.y_root - root.winfo_y()))
        w.bind("<B1-Motion>", lambda e: root.geometry("+%d+%d" % (e.x_root - drag["x"], e.y_root - drag["y"])))
    tk.Frame(root, bg=LINE, height=1).pack(fill="x")
    if resizable:  # no frame, no edges to pull: a grip in the corner
        grip = tk.Label(root, text="◢", bg=BG, fg=DIMMER, font=tkfont.Font(family="Segoe UI", size=9),
                        cursor="size_nw_se")
        grip.place(relx=1, rely=1, anchor="se")
        grip.bind("<B1-Motion>", lambda e: root.geometry("%dx%d" % (
            max(480, e.x_root - root.winfo_x()), max(300, e.y_root - root.winfo_y()))))
        root.after(100, grip.lift)  # above what the window packs after this call
    return bar, sub
