"""Starts the widget on an X server (CI runs it under Xvfb) and checks that it comes up and
that only its icon bar takes the mouse: the window is as large as the bar plus the popups,
and set_region (main.rs) gives it a GTK input shape that leaves the rest to the desktop.

    python3 linux-smoke.py <path to the aiusage binary>

Needs python3-xlib. One CLI the widget knows (e.g. a fake `claude` on PATH) must be
installed, or the window is just the bar and there is nothing to check.
"""
import subprocess
import sys
import time

from Xlib import X, display
from Xlib.ext import shape

TITLE = "AI Usage"


def find_window(d):
    """The widget's mapped top-level window, if it is up."""
    for w in d.screen().root.query_tree().children:
        try:
            names = {w.get_wm_name(), w.get_full_text_property(d.intern_atom("_NET_WM_NAME"))}
            if TITLE in names and w.get_attributes().map_state == X.IsViewable:
                return w
        except Exception:
            pass  # gone meanwhile
    return None


def area(rects):
    """Pixels covered by the rectangles (they may overlap)."""
    cells = set()
    for r in rects:
        cells.update((x, y) for x in range(r.x, r.x + r.width) for y in range(r.y, r.y + r.height))
    return len(cells)


def main():
    app = subprocess.Popen([sys.argv[1]])
    d = display.Display()
    if not d.has_extension("SHAPE"):
        sys.exit("the X server has no SHAPE extension")
    try:
        deadline = time.time() + 60
        win = None
        while time.time() < deadline and app.poll() is None and not (win := find_window(d)):
            time.sleep(0.5)
        if app.poll() is not None:
            sys.exit(f"the widget exited with {app.returncode} before showing its window")
        if not win:
            sys.exit("the widget's window didn't appear within 60 s")

        # The window is sized and shaped in steps (set_stage, then the GTK main thread), and
        # it grows once the page has measured the popups: wait until the shape settles.
        last, stable_since, settle_by = None, time.time(), time.time() + 30
        while last is None or time.time() < settle_by:
            g = win.get_geometry()
            rects = win.shape_get_rectangles(shape.SK.Input).rectangles
            now = ((g.width, g.height), [(r.x, r.y, r.width, r.height) for r in rects])
            if now != last:
                last, stable_since = now, time.time()
            elif time.time() - stable_since > 3:
                break
            time.sleep(0.25)

        (w, h), shaped = last
        print(f"window {w}x{h}, input shape {shaped}")
        covered = area(rects)
        if not rects or covered == 0:
            sys.exit("the window takes no mouse input at all")
        if covered >= w * h:
            sys.exit("the whole window takes the mouse: the input shape wasn't applied")
        if app.poll() is not None:
            sys.exit(f"the widget exited with {app.returncode}")
        print(f"ok: {covered} of {w * h} px take the mouse")
    finally:
        app.terminate()
        try:
            app.wait(10)
        except subprocess.TimeoutExpired:
            app.kill()


if __name__ == "__main__":
    main()
