"""Check ordered workloads and color markers in the isolated OpenConsole archives."""
import json
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
signatures = [b"2026-12-16 12:00:00 INFO build=perch ", b"build process", b" end", b"Progress "]
totals = []
for case in sorted(root.glob("PerchBench*")):
    archives = sorted(case.glob("chat/Session_*/session*/output.log"))
    if not archives:
        continue
    data = b"".join(p.read_bytes() for p in archives)
    plan = json.loads((case / "plan.json").read_text())
    expected = [200+plan.count("ascii")*20_000, plan.count("ansi")*20_000,
                plan.count("cjk")*20_000, plan.count("redraw")*30_000]
    counts = [data.count(signature) for signature in signatures]
    assert counts == expected, (case.name, counts, expected)
    markers = [int(value) for value in re.findall(rb"\x1b\[48;2;(\d+);253;113m {40}", data)]
    assert markers == [64 + i for i in range(len(plan))], (case.name, markers)
    assert data.count(b"1234567890" * 20_000) == plan.count("long"), case.name
    totals.append(dict(batch=case.name, archive_bytes=len(data), counts=counts, markers=len(markers)))
assert totals, root
print(json.dumps(totals, indent=2))
