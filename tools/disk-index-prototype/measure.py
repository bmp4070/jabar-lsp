#!/usr/bin/env python3
"""Measure one fresh child; peak RSS units follow Python getrusage on the OS."""
import json
import resource
import subprocess
import sys
import time

started = time.monotonic()
child = subprocess.run(sys.argv[1:], text=True, capture_output=True)
wall = time.monotonic() - started
result = {"wall_seconds": wall,
          "child_peak_rss_raw": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
          "exit_code": child.returncode,
          "stdout": child.stdout.strip(), "stderr": child.stderr.strip()}
print(json.dumps(result))
sys.exit(child.returncode)
