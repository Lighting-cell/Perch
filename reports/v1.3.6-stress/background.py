"""Measure perch-window.exe CPU while eight unselected ConPTY sessions emit output."""
import ctypes as c
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import uuid

import psutil
import win32con
import win32gui
import win32process

from compare_pixels import stage_window, wait, window

BACKGROUND_SESSIONS = 8
BURSTS = 70
LINES_PER_BURST = 100
PULSE_SECONDS = .1

WORKER = """
import json
import os
from pathlib import Path
import sys
import time

number = int(sys.argv[1])
plan = json.loads(Path('background-plan.json').read_text())
Path(f'ready-{number}').touch()
while not Path('go').exists() and not Path('stop').exists():
    time.sleep(.005)
if number == 0:
    while not Path('stop').exists():
        time.sleep(.01)
else:
    start = time.perf_counter()
    for i in range(plan["bursts"]):
        if Path('stop').exists():
            break
        time.sleep(max(0.0, start + i*plan["interval"] - time.perf_counter()))
        sys.stdout.write('BG-%02d %04d payload is written to the session archive\\n' % (number,i) * plan["lines"])
        sys.stdout.flush()
    Path(f'done-{number}').touch()
    while not Path('stop').exists():
        time.sleep(.01)
"""


def run(root, mode, batch):
    folder = root / (mode + "-" + str(batch))
    folder.mkdir(parents=True)
    exe = stage_window(folder, mode == "before")
    profile = folder / "profile"
    (profile / "Perch").mkdir(parents=True)
    cfg = profile / "config.toml"
    cfg.write_text("update_check=false\nnotify_flash=false\nnotify_waiting=false\nscrollback_lines=10000\n")
    (folder / "worker.py").write_text(WORKER)
    (folder / "background-plan.json").write_text(json.dumps(
        dict(bursts=BURSTS, lines=LINES_PER_BURST, interval=PULSE_SECONDS)))
    # The last restored session is selected, and remains idle for this measurement.
    order = list(range(1, BACKGROUND_SESSIONS + 1)) + [0]
    specs = [dict(shell="cmd", command=f"{sys.executable} -S worker.py {n} & exit",
                  cwd=str(folder), chat_id=n+1) for n in order]
    (profile / "Perch/sessions.json").write_text(json.dumps(dict(sessions=specs, recent_cwds=[])))
    env = dict(os.environ, USERNAME="PerchBg-"+uuid.uuid4().hex[:10],
               LOCALAPPDATA=str(profile), APPDATA=str(profile), USERPROFILE=str(profile),
               PERCH_CONFIG=str(cfg))
    env.pop("PERCH_SYSTEM_CONPTY", None)
    env.pop("PERCH_DISABLE_CHAT", None)
    proc = subprocess.Popen([str(exe)], cwd=folder, env=env)
    hwnd = None
    try:
        hwnd = wait(lambda: window(lambda h: win32process.GetWindowThreadProcessId(h)[1] == proc.pid))
        wait(lambda: True if all((folder / f"ready-{n}").exists() for n in order) else None)
        time.sleep(.4)
        app = psutil.Process(proc.pid)
        before = app.cpu_times()
        start = time.perf_counter()
        (folder / "go").touch()
        wait(lambda: True if all((folder / f"done-{n}").exists() for n in order[:-1]) else None)
        # Include the tail of PTY drain and archive writes.
        until = start + BURSTS * PULSE_SECONDS + .25
        time.sleep(max(0.0, until-time.perf_counter()))
        after = app.cpu_times()
        elapsed = time.perf_counter()-start
    finally:
        (folder / "stop").touch()
        time.sleep(.6)
        if hwnd and win32gui.IsWindow(hwnd):
            win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
        if proc.wait(timeout=8) != 0:
            raise RuntimeError("Perch did not close cleanly")
    counts = [
        sum(p.read_bytes().count(f"BG-{n:02d} ".encode()) for p in (folder/"chat").glob(f"Session_{n+1}/session*/output.log"))
        for n in order[:-1]
    ]
    assert counts == [BURSTS*LINES_PER_BURST]*BACKGROUND_SESSIONS, counts
    return dict(
        mode=mode, batch=batch, seconds=round(elapsed, 3),
        perch_cpu_seconds=round(after.user+after.system-before.user-before.system, 3),
        lines=sum(counts),
    )


if __name__ == "__main__":
    c.windll.user32.SetProcessDpiAwarenessContext(c.c_void_p(-4))
    dest = Path(sys.argv[1]).resolve()
    if "--rapid" in sys.argv[2:]:
        BURSTS, LINES_PER_BURST, PULSE_SECONDS = 120, 30, .025
    dest.mkdir(parents=True, exist_ok=True)
    results = []
    for n in range(1, 4):
        modes = ("before", "win32") if n % 2 else ("win32", "before")
        for mode in modes:
            result = run(dest, mode, n)
            results.append(result)
            print(result, flush=True)
    (dest / "background.json").write_text(json.dumps(results, indent=2))

