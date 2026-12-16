"""Win32 smoke test with an isolated profile and a real ConPTY child."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

import win32con
import win32gui
import win32process

from compare_pixels import stage_window, wait, window


def main():
    token = "PerchWindowSmoke-" + uuid.uuid4().hex[:8]
    with tempfile.TemporaryDirectory(prefix=token) as path:
        root = Path(path)
        (root / "Perch").mkdir()
        config = root / "config.toml"
        config.write_text("update_check=false\nnotify_flash=false\n")
        text = "Perch 中文 🙂"
        (root / "worker.py").write_text(
            "from pathlib import Path\n"
            "import os\n"
            "Path('ready').write_text('ready')\n"
            "value=input()\n"
            "Path('input.txt').write_text(value,encoding='utf-8')\n"
            "print('PERCH_SMOKE_ARCHIVE',flush=True)\n"
            "Path('size.txt').write_text(str(list(os.get_terminal_size())))\n",
            encoding="utf-8",
        )
        command = sys.executable + " -S worker.py & exit"
        store = root / "Perch/sessions.json"
        store.write_text(json.dumps({"sessions":[dict(shell="cmd", command=command,
                                                     cwd=str(root))], "recent_cwds":[]}))
        env = dict(os.environ, USERNAME=token, LOCALAPPDATA=path, APPDATA=path,
                   USERPROFILE=path, PERCH_CONFIG=str(config))
        exe = stage_window(root)
        proc = subprocess.Popen([str(exe)], env=env, cwd=root)
        hwnd = None
        try:
            hwnd = wait(lambda: window(
                lambda h: win32process.GetWindowThreadProcessId(h)[1] == proc.pid))
            wait(lambda: True if (root / "ready").exists() else None)
            win32gui.MoveWindow(hwnd, 30, 30, 1100, 610, True)
            time.sleep(.3)
            units = text.encode("utf-16-le")
            for i in range(0, len(units), 2):
                unit = int.from_bytes(units[i:i+2], "little")
                win32gui.PostMessage(hwnd, win32con.WM_CHAR, unit, 1)
            win32gui.PostMessage(hwnd, win32con.WM_KEYDOWN, win32con.VK_RETURN, 1)
            wait(lambda: True if (root / "size.txt").exists() else None)
            assert (root / "input.txt").read_text(encoding="utf-8") == text
            size = json.loads((root / "size.txt").read_text())
            assert size[0] > 20 and size[1] > 10 and size != [100, 30], size
            def archived():
                return True if any(
                    b"PERCH_SMOKE_ARCHIVE" in path.read_bytes()
                    for path in (root / "chat").rglob("output.log")
                ) else None
            wait(archived)
            print("Win32 window, Unicode input, ConPTY resize and child exit:", size)
        finally:
            if hwnd and win32gui.IsWindow(hwnd):
                win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
            try:
                assert proc.wait(timeout=8) == 0
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
        assert json.loads(store.read_text())["sessions"]
        print("Graceful close and session persistence: OK")


if __name__ == "__main__":
    main()

