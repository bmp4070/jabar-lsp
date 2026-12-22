#!/usr/bin/env python3
"""Five fresh-process warm measurements of a cross-shard lookup."""
import json
from pathlib import Path
import statistics
import subprocess
import sys

if len(sys.argv) not in (5, 7):
    sys.exit("usage: compare_rust.py DATA_DIR SNAPSHOT_BIN SQLITE_BIN LMDB_BIN [FJALL_BIN SURREAL_BIN]")
root, baseline, sqlite, lmdb = Path(sys.argv[1]), *sys.argv[2:5]
here = Path(__file__).resolve().parent
queries, expected = root / "cross.jsonl", root / "cross.expected"
commands = {
    "snapshot": [baseline, "baseline", str(root / "queries.jsonl.snapshot"), str(queries)],
    "sqlite": [sqlite, "run", str(root / "sqlite-published/index.sqlite"), str(queries), str(expected)],
    "lmdb": [lmdb, "run", str(root / "lmdb-published/db"), str(queries), str(expected)],
}
if len(sys.argv) == 7:
    commands["fjall"] = [sys.argv[5], "run", str(root / "fjall-published/db"), str(queries), str(expected)]
    commands["surreal"] = [sys.argv[6], "run", str(root / "surreal-published/db"), str(queries), str(expected)]
results = {k: [] for k in commands}
for _ in range(5):
    for name, cmd in commands.items():
        output = subprocess.run([sys.executable, str(here / "measure.py"), *cmd], check=True, capture_output=True, text=True)
        sample = json.loads(output.stdout)
        sample["result"] = json.loads(sample.pop("stdout"))
        results[name].append(sample)
summary = {name: {"wall_median_seconds": statistics.median(s["wall_seconds"] for s in samples),
                  "wall_range_seconds": [min(s["wall_seconds"] for s in samples), max(s["wall_seconds"] for s in samples)],
                  "peak_rss_median_raw": statistics.median(s["child_peak_rss_raw"] for s in samples),
                  "samples": samples} for name, samples in results.items()}
print(json.dumps(summary, indent=2))
