"""Same on-screen color marker for WT and Perch. Run in an unlocked desktop."""
import ctypes as c
import ctypes.wintypes as w
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from threading import Thread
import uuid

import numpy as np
import psutil
import win32con
import win32gui
import win32process
import win32ui

ROOT = Path(__file__).resolve().parents[2]
clock = time.perf_counter
MARKER = r"""sys.stdout.write('\r\n\x1b[s\x1b[10;20H\x1b[48;2;%d;253;113m%s\x1b[0m\x1b[u' %
                         (64+i, ' '*40))"""
SOURCE = r"""sys.stdout.write('\r\nZPEND%04dQ\r\n'%i)"""

def stage_window(directory, before=False):
    release = ROOT / "target/release"
    exe = directory / "perch-window.exe"
    source = "perch-window-before-present.exe" if before else exe.name
    shutil.copy2(release / source, exe)
    backend = release / "conpty"
    if backend.is_dir():
        shutil.copytree(backend, directory / "conpty")
    return exe


def wait(check, seconds=10):
    stop = clock() + seconds
    while clock() < stop:
        value = check()
        if value is not None:
            return value
        time.sleep(.004)
    raise TimeoutError(check)


def window(predicate):
    found = []
    def visit(hwnd, _):
        if win32gui.IsWindowVisible(hwnd) and predicate(hwnd):
            found.append(hwnd)
    win32gui.EnumWindows(visit, None)
    return found[0] if found else None


def observe(hwnd, seen, stop, window_capture):
    _, _, width, height = win32gui.GetClientRect(hwnd)
    # Scan the left and right halves, sampling away from the marker's edges.
    hdc = win32gui.GetDC(0)
    screen = win32ui.CreateDCFromHandle(hdc)
    target = screen.CreateCompatibleDC()
    bitmap = win32ui.CreateBitmap()
    bitmap.CreateCompatibleBitmap(screen, width, height)
    target.SelectObject(bitmap)
    try:
        while not stop[0]:
            if win32gui.IsIconic(hwnd):
                time.sleep(.025)
                continue
            left, top = win32gui.ClientToScreen(hwnd, (0, 0))
            capture_start = clock()
            if window_capture:
                if not c.windll.user32.PrintWindow(hwnd, target.GetSafeHdc(), 3):
                    raise RuntimeError("PrintWindow failed")
            else:
                target.BitBlt((0, 0), (width, height), screen, (left, top), win32con.SRCCOPY)
            when = clock()
            a = np.frombuffer(bitmap.GetBitmapBits(True), dtype=np.uint8)
            if len(a) != width * height * 4:
                raise RuntimeError("32-bit screen surface required")
            pixels = a.reshape(height, width, 4)[::6, ::12, :]
            b, g, r = (pixels[:,:,i] for i in range(3))
            colors, counts = np.unique(r[(b == 113) & (g == 253) & (r >= 64)], return_counts=True)
            for color, count in zip(colors, counts):
                if count >= 9:
                    seen.setdefault(int(color)-64, (when, (when-capture_start)*1000))
            time.sleep(.002)
    except Exception as exc:
        stop.append(repr(exc))
    finally:
        target.DeleteDC()
        win32gui.DeleteObject(bitmap.GetHandle())
        win32gui.ReleaseDC(0, hdc)


def run(mode, batch, count, destination, window_capture=False):
    token = "PerchBench" + uuid.uuid4().hex[:10]
    directory = destination / token
    directory.mkdir()
    payload = Path(__file__).with_name("payload.py").read_text(encoding="utf-8")
    assert SOURCE in payload
    (directory / "payload.py").write_text(payload.replace(SOURCE, MARKER), encoding="utf-8")
    big = ["ascii", "ansi", "cjk", "redraw", "long"]
    plan = ["warm"] + ["pulse"]*(count*4)
    for i in range(count):
        plan += big[i%5:] + big[:i%5]
    plan += ["pulse"]*(count*4)
    (directory / "plan.json").write_text(json.dumps(plan))
    process = None
    hwnd = None
    thread = None
    stop = [False]
    rows = []
    def read(name):
        path = directory / (name + ".json")
        try:
            return json.loads(path.read_text())
        except (FileNotFoundError, PermissionError):
            return None
    try:
        if mode == "wt":
            subprocess.Popen(["wt.exe", "-w", "new", "--size", "100,30", "new-tab",
                              "--title", token, "--suppressApplicationTitle", "-d", str(directory),
                              sys.executable, "-S", "payload.py", "host", str(directory), "wt"])
            hwnd = wait(lambda: window(lambda h: token in win32gui.GetWindowText(h)))
        else:
            profile = directory / "profile"
            (profile / "Perch").mkdir(parents=True)
            config = profile / "config.toml"
            config.write_text("update_check=false\nnotify_flash=false\nnotify_waiting=false\nscrollback_lines=10000\n")
            spec = dict(shell="cmd", command=sys.executable+" -S payload.py worker & exit",
                        cwd=str(directory), chat_id=1)
            (profile / "Perch/sessions.json").write_text(json.dumps(dict(sessions=[spec],recent_cwds=[])))
            env = dict(os.environ, USERNAME=token, LOCALAPPDATA=str(profile), APPDATA=str(profile),
                       USERPROFILE=str(profile), PERCH_CONFIG=str(config))
            env.pop("PERCH_DISABLE_CHAT", None)
            process = subprocess.Popen([str(stage_window(directory, mode == "before"))],
                                       cwd=directory, env=env)
            hwnd = wait(lambda: window(lambda h: win32process.GetWindowThreadProcessId(h)[1] == process.pid))
            dpi = max(96, c.windll.user32.GetDpiForWindow(hwnd))
            client_size = (150*(9*dpi//96), 34*(19*dpi//96))
            size = w.RECT(0, 0, *client_size)
            c.windll.user32.AdjustWindowRectExForDpi(c.byref(size), win32con.WS_OVERLAPPEDWINDOW, 0, 0, dpi)
            win32gui.SetWindowPos(hwnd, win32con.HWND_TOP, 30, 30, size.right-size.left,
                                 size.bottom-size.top, win32con.SWP_SHOWWINDOW)
        if not window_capture:
            try:
                win32gui.SetForegroundWindow(hwnd)
            except win32gui.error:
                pass
            win32gui.SetWindowPos(hwnd, win32con.HWND_TOPMOST, 0, 0, 0, 0,
                                 win32con.SWP_NOMOVE | win32con.SWP_NOSIZE | win32con.SWP_NOACTIVATE)
        worker = wait(lambda: read("worker"))
        time.sleep(.6)
        seen = {}
        thread = Thread(target=observe, args=(hwnd, seen, stop, window_capture), daemon=True)
        thread.start()
        cpu_pid = win32process.GetWindowThreadProcessId(hwnd)[1]
        parent_pid = process.pid if process else wait(lambda: read("host"))["pid"]
        processes = {p.pid: p for p in [psutil.Process(cpu_pid), *psutil.Process(parent_pid).children(recursive=True)]}
        def cpu():
            values = {}
            for pid, p in processes.items():
                try:
                    t = p.cpu_times()
                    values[pid] = t.user+t.system
                except psutil.NoSuchProcess:
                    pass
            return values
        for i, kind in enumerate(plan):
            if win32gui.IsIconic(hwnd):
                win32gui.ShowWindow(hwnd, win32con.SW_RESTORE)
                time.sleep(.2)
            if mode != "wt" and win32gui.GetClientRect(hwnd)[2:] != client_size:
                if c.windll.user32.IsZoomed(hwnd):
                    win32gui.ShowWindow(hwnd, win32con.SW_RESTORE)
                z_order = win32con.HWND_TOP if window_capture else win32con.HWND_TOPMOST
                win32gui.SetWindowPos(hwnd, z_order, 30, 30,
                                     size.right-size.left, size.bottom-size.top,
                                     win32con.SWP_NOACTIVATE)
                time.sleep(.15)
            before = cpu()
            (directory / ("go%d" % i)).touch()
            row = wait(lambda: read("w%d" % i))
            if row["size"] != [100, 30]:
                print(mode, batch, "unexpected geometry", i, row["size"], flush=True)
            try:
                when, capture_ms = wait(lambda: seen.get(i), 1)
            except TimeoutError:
                if len(stop) > 1:
                    raise RuntimeError(stop[1]) from None
                print(mode, batch, "marker timeout", i, flush=True)
                when = None
                capture_ms = None
            after = cpu()
            row.update(visible_ms=(when-row["start"])*1000 if when is not None else None,
                       capture_ms=capture_ms,
                       write_ms=(row["end"]-row["start"])*1000,
                       cpu_seconds=sum(after[pid]-before[pid] for pid in after.keys() & before.keys()))
            rows.append(row)
            if kind not in ("pulse", "warm"):
                visible = row["visible_ms"]
                print(mode, batch, kind, round(row["write_ms"], 2),
                      round(visible, 2) if visible is not None else "timeout", flush=True)
            time.sleep(.025)
        return dict(mode=mode, batch=batch, worker=worker,
                    capture="window" if window_capture else "desktop", rows=rows)
    finally:
        (directory / "stop").touch()
        stop[0] = True
        if thread:
            thread.join(timeout=3)
        if len(stop) > 1:
            print(stop[1], flush=True)
        if process:
            # Let the synthetic workload exit and give the reader time to drain.
            time.sleep(.6)
        if hwnd and win32gui.IsWindow(hwnd):
            win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
        if process:
            process.wait(timeout=8)
        time.sleep(.35)


if __name__ == "__main__":
    c.windll.user32.SetProcessDpiAwarenessContext(c.c_void_p(-4))
    assert " " not in sys.executable
    destination = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(tempfile.mkdtemp())
    destination.mkdir(exist_ok=True, parents=True)
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 10
    batches = int(sys.argv[3]) if len(sys.argv) > 3 else 3
    window_capture = "--window-capture" in sys.argv[4:]
    with_before = "--with-before" in sys.argv[4:]
    for i in range(batches):
        if with_before:
            modes = ("wt", "before", "win32")
            order = modes[i % 3:] + modes[:i % 3]
        else:
            order = ("wt", "win32") if i % 2 == 0 else ("win32", "wt")
        for mode in order:
            result = run(mode, i+1, count, destination, window_capture)
            (destination / f"{mode}-{i+1}.json").write_text(json.dumps(result, indent=2))

