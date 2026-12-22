#!/usr/bin/env python3
"""Repeated warm, fresh-process timings for identical cross-shard input."""
import json
import statistics
import subprocess
import sys
from pathlib import Path

if len(sys.argv) not in (4, 5, 6):
    sys.exit("usage: compare.py DATA_DIR EXPORTER_BIN FJALL_BIN [SURREAL_BIN [LMDB_BIN]]")
data, exporter, fjall = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
here = Path(__file__).resolve().parent
commands = {
    "snapshot": [exporter, "baseline", str(data / "queries.jsonl.snapshot"), str(data / "cross.jsonl")],
    "sqlite": [sys.executable, str(here / "benchmark.py"), "run", str(data / "index.sqlite"), str(data / "cross.jsonl"), str(data / "cross.expected")],
    "fjall": [fjall, "run", str(data / "fjall-flushed"), str(data / "cross.jsonl"), str(data / "cross.expected")],
}
if len(sys.argv) >= 5:
    commands["surreal"] = [sys.argv[4], "run", str(data / "surreal"), str(data / "cross.jsonl"), str(data / "cross.expected")]
if len(sys.argv) == 6:
    commands["lmdb"] = [sys.argv[5], "run", str(data / "lmdb"), str(data / "cross.jsonl"), str(data / "cross.expected")]
results = {key: [] for key in commands}
for _ in range(5):
    for name, cmd in commands.items():
        p = subprocess.run([sys.executable, str(here / "measure.py"), *cmd],
                           capture_output=True, text=True, check=True)
        sample = json.loads(p.stdout)
        sample["result"] = json.loads(sample.pop("stdout"))
        results[name].append(sample)
summary = {}
for name, samples in results.items():
    summary[name] = {
        "wall_median_seconds": statistics.median(s["wall_seconds"] for s in samples),
        "wall_range_seconds": [min(s["wall_seconds"] for s in samples), max(s["wall_seconds"] for s in samples)],
        "peak_rss_median_raw": statistics.median(s["child_peak_rss_raw"] for s in samples),
        "samples": samples,
    }
print(json.dumps(summary, indent=2))
