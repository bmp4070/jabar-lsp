import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import benchmark
import publish
from unittest import mock


class LookupTests(unittest.TestCase):
    def test_reject_empty_partial_or_interrupted_validation(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            rows, queries, expected, target = [root / n for n in ("rows", "queries", "expected", "published")]
            rows.write_text('["a.java",[0,0,0,1],"A",true,"utf16"]\n')
            queries.touch()
            expected.touch()
            with self.assertRaises(ValueError):
                publish.publish("sqlite", "unused", rows, queries, expected, target)
            queries.write_text('["a.java",0,1]\n')
            expected.write_text("null\n")
            for result in (mock.Mock(stdout='{"queries":0,"matched":0}'), InterruptedError()):
                with mock.patch("publish.subprocess.run", side_effect=[mock.Mock(stdout="{}"), result]):
                    with self.assertRaises((ValueError, InterruptedError)):
                        publish.publish("sqlite", "unused", rows, queries, expected, target)
                self.assertFalse(target.exists())


    @unittest.skipUnless(os.environ.get("JABAR_LMDB_PROTO") and os.environ.get("JABAR_SQLITE_PROTO"), "set both prototype binaries")
    def test_publication_parity_and_corruption_rejection(self):
        rows = [["a.java", [1, 0, 1, 10], "wide", False, "utf16"],
                ["a.java", [1, 2, 1, 5], "narrow", False, "utf16"],
                ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"],
                ["c.java", [3, 0, 3, 6], "narrow", True, "utf8"],
                ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"]]
        rows.append(["東京.java", [2, 5, 4, 1], "Ä東京", True, "utf16"])
        queries = [["a.java", 1, 3], ["a.java", 1, 5], ["a.java", 1, 10], ["missing.java", 1, 0]]
        expected = [["narrow", [["b.java", 0, 0, 0, 6, "utf16"], ["c.java", 3, 0, 3, 6, "utf8"]]], ["wide", []], None, None]
        queries.extend([["東京.java", 3, 20], ["東京.java", 4, 1]])
        expected.extend([["Ä東京", [["東京.java", 2, 5, 4, 1, "utf16"]]], None])
        script = str(Path(__file__).with_name("publish.py"))
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            for name, values in (("rows", rows), ("queries", queries), ("expected", expected)):
                (root / name).write_text("".join(json.dumps(v) + "\n" for v in values))
            engines = [("lmdb", "JABAR_LMDB_PROTO"), ("sqlite", "JABAR_SQLITE_PROTO")]
            engines += [(engine, variable) for engine, variable in (("fjall", "JABAR_FJALL_PROTO"), ("surreal", "JABAR_SURREAL_PROTO")) if os.environ.get(variable)]
            for engine, variable in engines:
                target = root / engine
                cmd = [sys.executable, script, "publish", engine, os.environ[variable],
                       str(root / "rows"), str(root / "queries"), str(root / "expected"), str(target)]
                subprocess.run(cmd, check=True, capture_output=True)
                subprocess.run([sys.executable, script, "verify", str(target)], check=True, capture_output=True)
                self.assertNotEqual(subprocess.run(cmd, capture_output=True).returncode, 0)
                empty = root / "empty"
                empty.touch()
                data = target / ("index.sqlite" if engine == "sqlite" else "db")
                self.assertNotEqual(subprocess.run([os.environ[variable], "run", data, empty, empty],
                                                   capture_output=True).returncode, 0)
                manifest = json.loads((target / "manifest.json").read_text())
                with (target / manifest["files"][0]["path"]).open("r+b") as f:
                    b = f.read(1)
                    f.seek(0)
                    f.write(bytes([b[0] ^ 1]))
                self.assertNotEqual(subprocess.run([sys.executable, script, "verify", str(target)], capture_output=True).returncode, 0)

                invalid = root / (engine + "-invalid")
                bad_expected = root / "bad-expected"
                bad_expected.write_text("null\n" * len(queries))
                bad_cmd = [sys.executable, script, "publish", engine, os.environ[variable],
                           str(root / "rows"), str(root / "queries"), str(bad_expected), str(invalid)]
                self.assertNotEqual(subprocess.run(bad_cmd, capture_output=True).returncode, 0)
                self.assertFalse(invalid.exists())

    def test_narrowest_half_open_and_multiple_definition_sites(self):
        rows = [
            ["a.java", [1, 0, 1, 10], "wide", False, "utf16"],
            ["a.java", [1, 2, 1, 5], "narrow", False, "utf16"],
            ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"],
            ["c.java", [3, 0, 3, 6], "narrow", True, "utf8"],
            ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"],
        ]
        with tempfile.TemporaryDirectory() as d:
            source, dbfile = Path(d) / "rows", Path(d) / "index.sqlite"
            source.write_text("".join(json.dumps(r) + "\n" for r in rows))
            with contextlib.redirect_stdout(io.StringIO()):
                benchmark.build(source, dbfile)
            db = benchmark.connect(dbfile)
            self.assertEqual(benchmark.lookup(db, ["a.java", 1, 3]),
                ["narrow", [["b.java", 0, 0, 0, 6, "utf16"], ["c.java", 3, 0, 3, 6, "utf8"]]])
            self.assertEqual(benchmark.lookup(db, ["a.java", 1, 5]), ["wide", []])
            self.assertIsNone(benchmark.lookup(db, ["a.java", 1, 10]))
            self.assertIsNone(benchmark.lookup(db, ["missing.java", 1, 0]))
            db.close()

    @unittest.skipUnless(os.environ.get("JABAR_LMDB_PROTO"), "set JABAR_LMDB_PROTO to test LMDB")
    def test_lmdb_narrowest_half_open_and_multiple_sites(self):
        rows = [
            ["a.java", [1, 0, 1, 10], "wide", False, "utf16"],
            ["a.java", [1, 2, 1, 5], "narrow", False, "utf16"],
            ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"],
            ["c.java", [3, 0, 3, 6], "narrow", True, "utf8"],
            ["b.java", [0, 0, 0, 6], "narrow", True, "utf16"],
        ]
        queries = [["a.java", 1, 3], ["a.java", 1, 5], ["a.java", 1, 10], ["missing.java", 1, 0]]
        expected = [["narrow", [["b.java", 0, 0, 0, 6, "utf16"], ["c.java", 3, 0, 3, 6, "utf8"]]], ["wide", []], None, None]
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            for name, values in (("rows", rows), ("queries", queries), ("expected", expected)):
                (root / name).write_text("".join(json.dumps(v) + "\n" for v in values))
            binary = os.environ["JABAR_LMDB_PROTO"]
            subprocess.run([binary, "build", str(root / "rows"), str(root / "db")], check=True, capture_output=True)
            subprocess.run([binary, "run", str(root / "db"), str(root / "queries"), str(root / "expected")], check=True, capture_output=True)


if __name__ == "__main__":
    unittest.main()
