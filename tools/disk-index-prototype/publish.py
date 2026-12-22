#!/usr/bin/env python3
"""Benchmark-only immutable generation publisher for four storage engines.

Inputs are frozen exported JSONL, not a source/build provenance proof. All four
backends use the same build/validate/hash/sync/rename protocol. A failed build
leaves its uniquely named staging directory for inspection.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(4 * 1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def data_files(data):
    if data.is_file():
        return [data]
    return sorted(p for p in data.rglob("*") if p.is_file() and p.name not in ("lock", "LOCK", "lock.mdb"))


def publish(engine, binary, rows, queries, expected, target):
    if engine not in ("lmdb", "sqlite", "fjall", "surreal"):
        raise ValueError("engine must be lmdb, sqlite, fjall, or surreal")
    with Path(queries).open("rb") as f:
        count = sum(1 for line in f if line.strip())
    with Path(expected).open("rb") as f:
        answers = sum(1 for line in f if line.strip())
    if count == 0 or count != answers:
        raise ValueError("validation requires nonempty paired queries and expected answers")
    target = Path(target).absolute()
    if target.exists():
        raise FileExistsError(target)
    target.parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix=f".{target.name}.staging-", dir=target.parent))
    data = stage / ("index.sqlite" if engine == "sqlite" else "db")
    start = time.monotonic()
    inputs = {str(Path(p).resolve()): digest(Path(p)) for p in (rows, queries, expected)}
    t_inputs = time.monotonic()
    build = subprocess.run([binary, "build", rows, str(data)], check=True, capture_output=True, text=True,
                           env=os.environ | {"JABAR_DURABLE_BATCH": "1"})
    t_build = time.monotonic()
    validation = subprocess.run([binary, "run", str(data), queries, expected], check=True, capture_output=True, text=True)
    report = json.loads(validation.stdout)
    if any(type(report.get(k)) is not int or report[k] != count for k in ("queries", "matched")) or report.get("mismatches"):
        raise ValueError("validation did not match every query")
    t_validation = time.monotonic()
    files = [{"path": str(p.relative_to(stage)), "bytes": p.stat().st_size, "sha256": digest(p)} for p in data_files(data)]
    t_digest = time.monotonic()
    for entry in files:
        with (stage / entry["path"]).open("rb") as f:
            os.fsync(f.fileno())
    manifest = {"version": 1, "engine": engine, "inputs_sha256": inputs,
                "data_root": str(data.relative_to(stage)), "files": files,
                "data_bytes": sum(entry["bytes"] for entry in files), "build": json.loads(build.stdout),
                "validation": report}
    if len(files) == 1:
        manifest["data_file"] = files[0]["path"]
    manifest_path = stage / "manifest.json"
    with manifest_path.open("x") as f:
        json.dump(manifest, f, sort_keys=True)
        f.write("\n")
        f.flush()
        os.fsync(f.fileno())
    if data.is_dir():
        for directory in sorted((p for p in data.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True):
            sync_dir(directory)
        sync_dir(data)
    sync_dir(stage)
    if target.exists():
        raise FileExistsError(target)
    os.rename(stage, target)
    sync_dir(target.parent)
    done = time.monotonic()
    print(json.dumps({"engine": engine, "target": str(target), "input_hash_seconds": t_inputs-start,
                      "build_seconds": t_build-t_inputs, "validation_seconds": t_validation-t_build,
                      "data_hash_seconds": t_digest-t_validation, "sync_publish_seconds": done-t_digest,
                      "total_seconds": done-start, "data_bytes": manifest["data_bytes"],
                      "matched": manifest["validation"]["matched"],
                      "queries": manifest["validation"]["queries"]}))


def verify(target):
    target = Path(target)
    manifest = json.loads((target / "manifest.json").read_text())
    if "files" not in manifest:
        data = target / manifest["data_file"]
        if data.stat().st_size != manifest["data_bytes"] or digest(data) != manifest["data_sha256"]:
            raise ValueError("generation checksum mismatch")
        print(json.dumps({"engine": manifest["engine"], "verified": True, "bytes": manifest["data_bytes"]}))
        return
    data = target / manifest["data_root"]
    actual = {str(p.relative_to(target)) for p in data_files(data)}
    if actual != {entry["path"] for entry in manifest["files"]}:
        raise ValueError("generation file set mismatch")
    for entry in manifest["files"]:
        path = target / entry["path"]
        if path.stat().st_size != entry["bytes"] or digest(path) != entry["sha256"]:
            raise ValueError("generation checksum mismatch")
    print(json.dumps({"engine": manifest["engine"], "verified": True, "bytes": manifest["data_bytes"]}))


if __name__ == "__main__":
    if len(sys.argv) == 8 and sys.argv[1] == "publish":
        publish(*sys.argv[2:])
    elif len(sys.argv) == 3 and sys.argv[1] == "verify":
        verify(sys.argv[2])
    else:
        sys.exit("usage: publish.py publish ENGINE BIN ROWS QUERIES EXPECTED TARGET | verify TARGET")
