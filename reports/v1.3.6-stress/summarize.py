"""Summarize equal-size observations and keep measurement failures visible."""
import json
import math
from pathlib import Path
from statistics import median
import sys

root = Path(sys.argv[1])
out = {}
for mode in ("wt", "before", "win32"):
    batches = [json.loads(p.read_text()) for p in sorted(root.glob(f"{mode}-*.json"))]
    if mode == "before" and not batches:
        continue
    rows = [row for batch in batches for row in batch["rows"]]
    assert rows, mode
    valid = [r for r in rows if r["size"] == [100, 30]]
    out[mode] = {"batches": len(batches), "total": len(rows),
                 "wrong_size": len(rows) - len(valid),
                 "timeouts_at_correct_size": sum(r["visible_ms"] is None for r in valid),
                 "cases": {}}
    for case in ("pulse", "ascii", "ansi", "cjk", "redraw", "long"):
        selected = [r for r in valid if r["kind"] == case]
        values = sorted(r["visible_ms"] for r in selected if r["visible_ms"] is not None)
        if values:
            out[mode]["cases"][case] = dict(
                n=len(values), p50=round(median(values), 3),
                p95=round(values[math.ceil(len(values)*.95)-1], 3),
                write_p50=round(median(r["write_ms"] for r in selected), 3))
            captures = [r["capture_ms"] for r in selected if r.get("capture_ms") is not None]
            if captures:
                out[mode]["cases"][case]["capture_p50"] = round(median(captures), 3)
print(json.dumps(out, indent=2))
